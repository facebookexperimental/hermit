/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! OCI image rootfs materialization for `hermit run --image`.
//!
//! This is the *filesystem half* of hermit-as-container-runtime. Hermit already
//! owns the *namespace half* (PID/mount/user namespaces via reverie-process);
//! this module bolts on deterministic FILE INPUTS by materializing a rootfs from
//! a pinned OCI image (ideally by digest) and letting `run` chroot into it.
//!
//! Podman is the image manager: images are fetched into the local
//! containers/storage store by `podman pull` (or `hermit oci pull`), and this
//! module materializes a rootfs by copying the merged overlay layers out of
//! that store (see [`crate::app::podman_store`]). Hermit never pulls on the run
//! path; a reference the store does not hold is refused with the remedy.

use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::process::Stdio;

use detcore::Digest;
use hermit::Context;
use hermit::Error;

/// Pseudo-filesystem mount points the guest expects to exist inside the root but
/// that an image layer often omits (busybox, distroless, and `scratch`-derived
/// images ship no `/proc` or `/sys`). We create them so reverie can mount the
/// deterministic `/proc` into the chrooted root.
///
/// `dev/pts` is here rather than in [`DEV_BIND_TARGETS`] because it receives a
/// whole filesystem (a fresh `devpts` instance), not a single bind.
const REQUIRED_DIRS: &[&str] = &["proc", "sys", "dev", "dev/pts", "tmp"];

/// Character devices the guest gets as bind mounts of the host node, relative to
/// the image root. See `container::image_container` for the mounts themselves and
/// for why each is safe to expose; this list only has to guarantee the mount
/// *targets* exist, because the image root is remounted read-only before the
/// binds are applied and a bind mount cannot create its own target.
///
/// An unprivileged user namespace cannot `mknod` a character device, so binding
/// the host node is the only way to give the guest one. That is also what
/// rootless podman and runc do.
pub(super) const DEV_BIND_TARGETS: &[&str] = &["null", "zero", "full", "random", "urandom"];

/// Extra device placeholder created in every rootfs but bound only for the
/// KVM backend (whose VMM process opens `/dev/kvm` after chroot). For other
/// backends it remains an empty regular file.
pub(super) const KVM_DEV_TARGETS: &[&str] = &["kvm"];

/// Conventional `/dev` symlinks, as `(link, target)`. These need no privilege and
/// no mount: they resolve through `/proc`, which Hermit already replaces with its
/// deterministic instance inside the image root.
///
/// `ptmx` completes the fresh `devpts` instance mounted at `/dev/pts`; the
/// kernel's devpts documentation names exactly this symlink (or a bind) as the
/// supported way to expose a per-instance `ptmx`. `fd`, `stdin`, `stdout` and
/// `stderr` are what bash process substitution (`<(...)`) and countless build
/// scripts open.
const DEV_SYMLINKS: &[(&str, &str)] = &[
    ("ptmx", "pts/ptmx"),
    ("fd", "/proc/self/fd"),
    ("stdin", "/proc/self/fd/0"),
    ("stdout", "/proc/self/fd/1"),
    ("stderr", "/proc/self/fd/2"),
];

/// Version of the materialized-rootfs *layout* (which mount targets and symlinks
/// the tree must contain), mixed into the cache key.
///
/// A cached tree is reused whenever its readiness marker exists, so a tree
/// materialized by an older Hermit would silently lack the `/dev` targets added
/// here and the binds would fail at mount time. Versioning the key
/// re-materializes instead. The key is used rather than the marker because an
/// image root is often mode `0555` and can carry entries owned by unmapped
/// sub-UIDs, so hermit cannot reliably rewrite or delete a tree it already
/// produced -- but it can always create a new one beside it. Superseded trees are
/// left on disk; clearing `~/.cache/hermit/oci-rootfs-store` (store images)
/// and `~/.cache/hermit/oci-rootfs-local` (local images) reclaims them.
const ROOTFS_LAYOUT_VERSION: &str = "rootfs-layout-v4-dev";

/// The podman-store overlay merge a store tree was built by, mixed into
/// store cache keys only. Trees built before this field existed kept
/// files the image deleted, because the merge didn't honour overlay
/// whiteouts, and their readiness markers would have Hermit reuse them
/// forever. Local images read tar layers and always honoured
/// whiteouts, so their keys don't move. The trees share
/// [`STORE_ROOTFS_DIR`] with the Hermits that keyed them the old way,
/// though, so each version's prune sees the other's trees as
/// unreferenced and alternating versions rebuild each other's trees.
/// That's a cache that thrashes, never a wrong tree, and it ends when
/// the older Hermits retire.
const STORE_OVERLAY_MERGE: &str = "overlay-whiteouts-v1";

/// Which tree of an image a run gets.
///
/// `hermit run --audit` keeps whatever the guest writes under `/outbox`, so
/// its image root must hold an empty `/outbox` directory to mount a fresh
/// tmpfs on. The root is read-only and created once per image, so that
/// directory is made when the tree is materialized, never at run time: a
/// mountpoint created at run time in the shared tree would stay there for
/// every later run of the image
/// (<https://github.com/facebookexperimental/hermit/issues/505>). An
/// ordinary run must see exactly the image, so the audited tree is a second,
/// separately keyed copy: the plain tree, its cache key and every ordinary
/// run are unchanged, and only `--audit` pays for the extra copy.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum RootfsVariant {
    /// The image's tree, as every run without `--audit` gets it.
    Plain,
    /// The same tree plus an empty `/outbox` directory where the image has
    /// no entry of that name, for `hermit run --audit`.
    Audited,
}

/// The extra cache-key field of the audited tree. The plain tree's key has
/// no such field, so it stays byte-identical to the key before audited
/// trees existed.
const AUDITED_ROOTFS_LAYOUT: &str = "audited-outbox-v1";

/// The directory, relative to the image root, that an audited tree gains
/// and that `hermit run --audit` mounts a fresh tmpfs on.
pub(crate) const OUTBOX_DIR: &str = "outbox";

/// Basename of the captured `Config.Env` file (one `KEY=VALUE` per line).
const ENV_BASENAME: &str = ".hermit-oci-env";
/// Basename of the captured `Config.WorkingDir` file (single line).
const WORKDIR_BASENAME: &str = ".hermit-oci-workdir";
const CMD_BASENAME: &str = ".hermit-oci-cmd";
const ENTRYPOINT_BASENAME: &str = ".hermit-oci-entrypoint";

/// Reduce an image reference to the identity the rootfs cache is keyed by.
///
/// A tag is a mutable pointer: keying the cache by the raw reference string
/// lets a moved tag silently alias an older rootfs. When a local podman store
/// is available the reference is therefore resolved to the store's canonical
/// image ID first (a local-only lookup that never contacts a registry), so
/// `podman pull` moving a tag produces a fresh cache entry. References that
/// are already an image ID, and references the store cannot resolve (the
/// store cannot resolve it), fall back to the reference itself.
pub(crate) fn canonical_image_ref(image_ref: &str) -> String {
    // Local image inputs (oci-dir:/docker-archive: with a rooted path) and
    // bare-relative prefixed values are never store references: they key the
    // cache by their verified content identity in `cache_dir_for`, and the
    // podman probe below must never run for them.
    if !matches!(
        crate::app::image_source::parse_image_source(image_ref),
        crate::app::image_source::ImageSourceRef::StoreReference
    ) {
        return image_ref.to_string();
    }
    let candidate = image_ref
        .trim()
        .strip_prefix("sha256:")
        .unwrap_or(image_ref.trim());
    if candidate.len() == 64 && candidate.chars().all(|c| c.is_ascii_hexdigit()) {
        return candidate.to_ascii_lowercase();
    }
    if let Ok(Some(store)) = crate::app::podman_store::PodmanStore::probe()
        && let Ok(resolved) = store.resolve(image_ref)
    {
        return resolved.id;
    }
    image_ref.to_string()
}

/// A SHA-256 digest explicitly pinned in a store reference, without the
/// algorithm prefix. Accepts `name@sha256:<hex>`, `sha256:<hex>` and a bare
/// 64-hex image ID.
fn pinned_sha256(image_ref: &str) -> Option<String> {
    let candidate = image_ref.trim().rsplit_once("@sha256:").map_or_else(
        || {
            image_ref
                .trim()
                .strip_prefix("sha256:")
                .unwrap_or(image_ref.trim())
        },
        |(_, digest)| digest,
    );
    (candidate.len() == 64 && candidate.chars().all(|c| c.is_ascii_hexdigit()))
        .then(|| candidate.to_ascii_lowercase())
}

/// Convert a store resolution into the identity a manifest records,
/// refusing a pinned reference that does not name the resolved content.
/// A `name@sha256:` pin is accepted when it equals the selected image ID,
/// the selected platform-manifest digest, or one of the store's recorded
/// repo digests (the multi-arch index case). A bare ID/`sha256:<id>` pin
/// must equal the selected image ID.
fn image_from_resolved(
    image_ref: &str,
    resolved: &crate::app::podman_store::ResolvedImage,
) -> Result<crate::app::manifest::Image, Error> {
    use crate::app::manifest::Image;
    use crate::app::manifest::ImageSource;

    if let Some(pinned) = pinned_sha256(image_ref) {
        let selected_manifest = resolved
            .digest
            .as_deref()
            .and_then(|digest| digest.strip_prefix("sha256:"));
        let repo_matches = resolved.repo_digests.iter().any(|repo_digest| {
            repo_digest
                .rsplit_once("@sha256:")
                .is_some_and(|(_, digest)| digest.eq_ignore_ascii_case(&pinned))
        });
        let pinned_is_manifest_reference = image_ref.contains("@sha256:");
        let matches = if pinned_is_manifest_reference {
            pinned == resolved.id
                || selected_manifest.is_some_and(|digest| digest.eq_ignore_ascii_case(&pinned))
                || repo_matches
        } else {
            pinned == resolved.id
        };
        if !matches {
            return Err(Error::msg(format!(
                "image {image_ref:?} pins sha256:{pinned}, but the local store selected                  image id {} with manifest digest {}; refusing to record an                  unverified image identity in the run manifest",
                resolved.id,
                resolved.digest.as_deref().unwrap_or("<none>")
            )));
        }
    }
    Ok(Image {
        source: ImageSource::PodmanStore,
        reference: Some(resolved.reference.clone()),
        identity: resolved.id.clone(),
        manifest_digest: resolved.digest.clone(),
        image_id: Some(resolved.id.clone()),
    })
}

/// Convert a loaded local image's verified namespaced identity into the
/// manifest representation.
fn image_from_local_identity(
    kind: crate::app::image_source::LocalImageKind,
    identity: &str,
) -> Result<crate::app::manifest::Image, Error> {
    use crate::app::image_source::LocalImageKind;
    use crate::app::manifest::Image;
    use crate::app::manifest::ImageSource;

    let digest = identity
        .rsplit_once("sha256:")
        .map(|(_, digest)| digest.to_owned())
        .filter(|digest| {
            digest.len() == 64
                && digest
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        })
        .ok_or_else(|| {
            Error::msg(format!(
                "local image identity {identity:?} does not carry a lowercase sha256 digest"
            ))
        })?;
    Ok(match kind {
        LocalImageKind::OciDir => Image {
            source: ImageSource::OciDir,
            reference: None,
            identity: digest.clone(),
            manifest_digest: Some(format!("sha256:{digest}")),
            image_id: None,
        },
        LocalImageKind::DockerArchive => Image {
            source: ImageSource::DockerArchive,
            reference: None,
            identity: digest.clone(),
            manifest_digest: None,
            image_id: Some(digest),
        },
    })
}

/// Resolve an `--image` value to the content identity a run manifest
/// records. Store references must resolve successfully in the local store;
/// a digest spelled in the reference is only a cross-check, never a
/// substitute for resolution against actual local content.
pub(crate) fn resolved_image_identity(
    image_ref: &str,
) -> Result<crate::app::manifest::Image, Error> {
    use crate::app::image_source::ImageSourceRef;

    match crate::app::image_source::parse_image_source(image_ref) {
        ImageSourceRef::Local { kind, path } => {
            let identity = crate::app::image_source::local_identity(kind, &path)?;
            image_from_local_identity(kind, &identity)
        }
        ImageSourceRef::BareRelative { kind, remainder } => Err(
            crate::app::image_source::bare_relative_error(kind, &remainder),
        ),
        ImageSourceRef::StoreReference => {
            let store = crate::app::podman_store::PodmanStore::probe()?
                .ok_or_else(|| {
                    Error::msg(format!(
                        "cannot resolve image {image_ref:?} for the run manifest:                          no local podman store is available"
                    ))
                })?;
            let resolved = store.resolve(image_ref)?;
            image_from_resolved(image_ref, &resolved)
        }
    }
}

/// The content identity of the image at `image_ref` and the run config of
/// that same content, read once. `check` sees the identity before the config
/// is read or parsed, so a refusal by identity is never pre-empted by a
/// config that does not load. A local image's config is the one its identity
/// names ([`crate::app::image_source::bind_local_image`]); a store image's is
/// the store's config for the image ID resolved here, never for the
/// reference resolved again.
pub(crate) fn bind_image(
    image_ref: &str,
    check: impl FnOnce(&crate::app::manifest::Image) -> Result<(), Error>,
) -> Result<
    (
        crate::app::manifest::Image,
        crate::app::podman_store::ImageRunConfig,
    ),
    Error,
> {
    use crate::app::image_source::ImageSourceRef;

    match crate::app::image_source::parse_image_source(image_ref) {
        ImageSourceRef::Local { kind, path } => {
            let (identity, config) =
                crate::app::image_source::bind_local_image(kind, &path, |identity| {
                    check(&image_from_local_identity(kind, identity)?)
                })?;
            Ok((image_from_local_identity(kind, &identity)?, config))
        }
        ImageSourceRef::BareRelative { kind, remainder } => Err(
            crate::app::image_source::bare_relative_error(kind, &remainder),
        ),
        ImageSourceRef::StoreReference => {
            let store = crate::app::podman_store::PodmanStore::probe()?.ok_or_else(|| {
                Error::msg(format!(
                    "cannot resolve image {image_ref:?}: no local podman store is available"
                ))
            })?;
            let resolved = store.resolve(image_ref)?;
            let image = image_from_resolved(image_ref, &resolved)?;
            check(&image)?;
            let config = store.config(&resolved)?;
            Ok((image, config))
        }
    }
}

/// Compute the cache directory that holds materialized rootfs trees. Keyed by
/// the SHA-256 of the complete image reference so distinct references cannot
/// alias after filesystem sanitization.
fn rootfs_cache_dir(image_ref: &str) -> Result<PathBuf, Error> {
    rootfs_cache_dir_for(image_ref, RootfsVariant::Plain)
}

/// [`rootfs_cache_dir`] for one [`RootfsVariant`]. A store tree's key
/// names the overlay merge that built it ([`STORE_OVERLAY_MERGE`]), and
/// the audited tree's key adds a further NUL-separated field, so the two
/// never alias.
fn rootfs_cache_dir_for(image_ref: &str, variant: RootfsVariant) -> Result<PathBuf, Error> {
    Ok(hermit_cache_root()
        .join(STORE_ROOTFS_DIR)
        .join(rootfs_cache_key(
            image_ref,
            variant,
            Some(STORE_OVERLAY_MERGE),
        )))
}

/// The directory of store images' trees. Earlier Hermits kept every tree,
/// store and local, in `oci-rootfs`; this Hermit never reads, writes or
/// prunes that directory. The earlier Hermits' own prune keeps managing their
/// trees there, so nothing this Hermit does can delete a tree an earlier
/// Hermit uses, and the directory empties as those Hermits retire.
const STORE_ROOTFS_DIR: &str = "oci-rootfs-store";

/// The directory Hermit keeps its rootfs caches in: `hermit` under
/// `$XDG_CACHE_HOME`, else under `$HOME/.cache`, else under the temp dir.
/// A test may hold its own root in place of all three.
fn hermit_cache_root() -> PathBuf {
    #[cfg(test)]
    if let Some(root) = crate::app::image_source::test_seam::cache_root() {
        return root;
    }
    let base = if let Ok(xdg) = std::env::var("XDG_CACHE_HOME") {
        PathBuf::from(xdg)
    } else if let Ok(home) = std::env::var("HOME") {
        PathBuf::from(home).join(".cache")
    } else {
        std::env::temp_dir()
    };
    base.join("hermit")
}

/// The cache key of `image_ref`'s tree of `variant` (the basename of its
/// cache entry), with `merge` naming how its layers were merged where
/// that has ever changed: store trees pass [`STORE_OVERLAY_MERGE`], and
/// local trees pass nothing, which keeps their keys exactly as they were.
fn rootfs_cache_key(image_ref: &str, variant: RootfsVariant, merge: Option<&str>) -> String {
    // NUL-separate the fields so no image reference can collide with a
    // different (reference, layout) pair by concatenation.
    let mut keyed = Vec::from(image_ref.as_bytes());
    keyed.push(0);
    keyed.extend_from_slice(ROOTFS_LAYOUT_VERSION.as_bytes());
    if let Some(merge) = merge {
        keyed.push(0);
        keyed.extend_from_slice(merge.as_bytes());
    }
    if variant == RootfsVariant::Audited {
        keyed.push(0);
        keyed.extend_from_slice(AUDITED_ROOTFS_LAYOUT.as_bytes());
    }
    Digest::new(&keyed).to_string()
}

/// The directory of local images' trees, beside [`STORE_ROOTFS_DIR`].
/// Earlier Hermits kept every tree in `oci-rootfs`, and their `hermit image
/// prune` walks it without a lock. No earlier Hermit walks this directory, so
/// none can reach a tree this Hermit publishes; and this Hermit never looks
/// in `oci-rootfs`, so it never reuses a tree built before the verified layer
/// copies existed. This Hermit prunes its two directories under their locks
/// ([`prune_cache_dirs`]).
const LOCAL_ROOTFS_DIR: &str = "oci-rootfs-local";

/// The cache directory for a verified local-image identity
/// (`oci-dir@sha256:...` / `docker-archive@sha256:...`). The key input is
/// domain-separated with a NUL-delimited prefix: a command-line store
/// reference cannot contain a NUL byte, so no raw store reference string
/// (for example the literal `oci-dir@sha256:...`) can ever alias a local
/// key. The entry lives in [`LOCAL_ROOTFS_DIR`].
fn local_rootfs_cache_dir(identity: &str, variant: RootfsVariant) -> Result<PathBuf, Error> {
    Ok(hermit_cache_root()
        .join(LOCAL_ROOTFS_DIR)
        .join(rootfs_cache_key(
            &format!("\0hermit-local-image\0{identity}"),
            variant,
            None,
        )))
}

/// The cache directory for any `--image` value. Store references keep the
/// canonical-ref keying above; local image inputs key by their verified,
/// domain-separated content identity (see [`local_rootfs_cache_dir`]) so
/// two paths holding the same image share a tree and a changed image can
/// never alias an older one.
fn cache_dir_for(image_ref: &str, variant: RootfsVariant) -> Result<PathBuf, Error> {
    use crate::app::image_source::ImageSourceRef;
    match crate::app::image_source::parse_image_source(image_ref) {
        ImageSourceRef::StoreReference => {
            rootfs_cache_dir_for(&canonical_image_ref(image_ref), variant)
        }
        ImageSourceRef::Local { kind, path } => local_rootfs_cache_dir(
            &crate::app::image_source::local_identity(kind, &path)?,
            variant,
        ),
        ImageSourceRef::BareRelative { kind, remainder } => Err(
            crate::app::image_source::bare_relative_error(kind, &remainder),
        ),
    }
}

/// Basenames under `base` whose readiness marker records a local-image
/// identity ([`local_marker`]). Local materializations are identified by that
/// marker content and treated as live by prune, since no store listing can
/// name them. An entry whose marker exists but cannot be read is kept as
/// well: prune fails closed ([`LocalMarker::Unreadable`]). `names` are the
/// entries of `base`, read by the caller's one scan.
fn local_live_keys(
    base: &Path,
    names: &[std::ffi::OsString],
) -> std::collections::BTreeSet<String> {
    let mut keys = std::collections::BTreeSet::new();
    for name in names {
        match local_marker(&base.join(name)) {
            LocalMarker::Local(_) | LocalMarker::Unreadable(_) => {
                keys.insert(name.to_string_lossy().into_owned());
            }
            LocalMarker::NotLocal => {}
        }
    }
    keys
}

/// [`local_live_keys`] of every entry of `base`, for tests.
#[cfg(test)]
fn local_live_keys_in(base: &Path) -> std::collections::BTreeSet<String> {
    let names: Vec<std::ffi::OsString> = std::fs::read_dir(base)
        .map(|entries| entries.flatten().map(|entry| entry.file_name()).collect())
        .unwrap_or_default();
    local_live_keys(base, &names)
}

/// What a cache entry's readiness marker says, read once.
enum LocalMarker {
    /// A local image's identity (`oci-dir@sha256:...` or
    /// `docker-archive@sha256:...`), the marker every local materialization
    /// writes.
    Local(String),
    /// No marker (or no entry), or a marker that is not a local identity (a
    /// store image's).
    NotLocal,
    /// A marker that exists but cannot be read. Every step that deletes keeps
    /// such an entry: a publish refuses to replace it, and prune counts it
    /// live.
    Unreadable(std::io::Error),
}

/// Reads the readiness marker of the cache entry `cache`. A local marker is
/// recognized as before: its trimmed text begins with a local identity.
fn local_marker(cache: &Path) -> LocalMarker {
    match std::fs::read(ready_marker(cache)) {
        Ok(bytes) => std::str::from_utf8(&bytes)
            .ok()
            .map(str::trim)
            .filter(|identity| {
                identity.starts_with("oci-dir@sha256:")
                    || identity.starts_with("docker-archive@sha256:")
            })
            .map_or(LocalMarker::NotLocal, |identity| {
                LocalMarker::Local(identity.to_string())
            }),
        // No marker, or an entry that is not a directory, so it can hold none.
        Err(err)
            if err.kind() == std::io::ErrorKind::NotFound
                || err.raw_os_error() == Some(libc::ENOTDIR) =>
        {
            LocalMarker::NotLocal
        }
        Err(err) => LocalMarker::Unreadable(err),
    }
}

/// Whether `cache` holds a ready tree of the local image `identity`: its
/// marker is exactly that identity. Another identity's marker, or no marker,
/// is not ready, so the tree is materialized again and the old entry is
/// replaced when the new one is published. A marker that cannot be read is
/// not ready either; the publish, which would delete the entry, keeps it and
/// refuses instead ([`LocalMarker::Unreadable`]). Only this Hermit writes
/// into [`LOCAL_ROOTFS_DIR`], and only trees built from verified layer
/// copies ([`crate::app::image_source::PendingLocalImage::verify`]), so no
/// tree built before those copies existed can be found there.
fn local_tree_ready(cache: &Path, identity: &str) -> bool {
    matches!(local_marker(cache), LocalMarker::Local(found) if found == identity)
}

/// Basenames of the store cache entries still referenced by `live_refs`, for
/// GC. Local entries are live by their markers instead ([`local_live_keys`]):
/// prune has no store listing that could name them.
fn store_live_keys(live_refs: &[String]) -> Result<std::collections::BTreeSet<String>, Error> {
    let mut keys = std::collections::BTreeSet::new();
    for r in live_refs {
        // A live image keeps both of its trees: the plain one and, where an
        // audited run made one, the audited one.
        for variant in [RootfsVariant::Plain, RootfsVariant::Audited] {
            let dir = rootfs_cache_dir_for(&canonical_image_ref(r), variant)?;
            if let Some(name) = dir.file_name().and_then(|n| n.to_str()) {
                keys.insert(name.to_string());
            }
        }
    }
    Ok(keys)
}

/// The local images' cache directory ([`LOCAL_ROOTFS_DIR`]), when it exists.
pub(crate) fn local_cache_base() -> Option<PathBuf> {
    Some(hermit_cache_root().join(LOCAL_ROOTFS_DIR)).filter(|p| p.is_dir())
}

/// The store images' cache directory ([`STORE_ROOTFS_DIR`]), when it exists.
pub(crate) fn cache_base() -> Result<Option<PathBuf>, Error> {
    // Any ref works: only the parent of the keyed dir is wanted.
    let probe = rootfs_cache_dir("probe")?;
    Ok(probe
        .parent()
        .map(|p| p.to_path_buf())
        .filter(|p| p.is_dir()))
}

/// [`prune_cache_dirs`] of the one directory `base`, for tests.
#[cfg(test)]
pub(crate) fn prune_cache_dir(
    base: &Path,
    live_refs: &[String],
    remove: impl FnMut(&Path) -> Result<(), Error>,
) -> Result<(usize, usize), Error> {
    prune_cache_dirs(&[(base, live_refs)], remove)
}

/// Prunes the rootfs cache directories `dirs`, each with the store
/// references that keep its entries live: every entry that is not live (a
/// store key of its references, or a local entry by its marker,
/// [`local_live_keys`]) is handed to `remove`, except an in-progress local
/// materialization staging directory, which is not an unreferenced cache (its
/// owner cleans it up). Returns how many entries were handed to `remove` and
/// how many keys were live.
///
/// It plans, then deletes. Every directory is locked ([`CacheDirLock`]), then
/// read in one complete scan, and every entry is judged from that scan,
/// before anything is removed: any error reading any directory aborts the
/// whole prune with nothing removed. The locks are held through the last
/// removal. A ready local tree reaches the final location only through a
/// publish under its directory's lock, so no entry judged unreferenced here
/// can become a ready tree before it is removed.
pub(crate) fn prune_cache_dirs(
    dirs: &[(&Path, &[String])],
    mut remove: impl FnMut(&Path) -> Result<(), Error>,
) -> Result<(usize, usize), Error> {
    let mut _pruning = Vec::with_capacity(dirs.len());
    for (base, _) in dirs {
        _pruning.push(lock_cache_dir(base)?);
    }
    let mut doomed = Vec::new();
    let mut live = 0usize;
    for (base, live_refs) in dirs {
        let mut names = Vec::new();
        let scan = |err: std::io::Error| {
            Error::from(err).context(format!(
                "Failed to read rootfs cache dir {}; nothing was pruned",
                base.display()
            ))
        };
        for entry in read_cache_dir(base).map_err(scan)? {
            names.push(entry.map_err(scan)?.file_name());
        }
        let mut keys = store_live_keys(live_refs)?;
        keys.extend(local_live_keys(base, &names));
        live += keys.len();
        for name in names {
            let text = name.to_string_lossy();
            if !keys.contains(text.as_ref()) && !text.contains(".staging-") {
                doomed.push(base.join(&name));
            }
        }
    }
    let mut removed = 0usize;
    for path in &doomed {
        #[cfg(test)]
        crate::app::image_source::test_seam::before_clear(path);
        remove(path)?;
        removed += 1;
    }
    Ok((removed, live))
}

/// Reads the rootfs cache directory `base` (a test can make the read fail).
fn read_cache_dir(base: &Path) -> std::io::Result<std::fs::ReadDir> {
    #[cfg(test)]
    if crate::app::image_source::test_seam::scan_fails() {
        return Err(std::io::Error::other(
            "injected cache directory scan failure",
        ));
    }
    std::fs::read_dir(base)
}

/// A rootfs is considered already materialized if the marker file is present.
/// The marker is written last, so its presence means the copy finished.
///
/// The marker lives in the cache directory *beside* `rootfs`, not inside it: an
/// image root is frequently mode `0555` (read-only) and can contain entries
/// owned by unmapped sub-UIDs, so hermit (running as the plain invoking user,
/// outside any user namespace) cannot reliably write into the rootfs after
/// materialization. The cache directory itself is created and owned by hermit,
/// so the marker is always writable there.
fn ready_marker(cache: &Path) -> PathBuf {
    cache.join(".hermit-oci-ready")
}

/// Cache file holding the image's declared `WorkingDir` (a single line).
fn workdir_file(cache: &Path) -> PathBuf {
    cache.join(WORKDIR_BASENAME)
}

/// Cache file holding the image's declared `Env` (one `KEY=VALUE` per line).
fn env_file(cache: &Path) -> PathBuf {
    cache.join(ENV_BASENAME)
}

/// The subset of an image's OCI runtime config that image mode applies so the
/// guest sees the deterministic, digest-pinned environment the image declares.
#[derive(Default)]
pub(crate) struct ImageConfig {
    /// `Config.Env` entries, split into `(key, value)` pairs.
    pub env: Vec<(String, String)>,
    /// `Config.WorkingDir`, if the image set a non-empty one.
    pub workdir: Option<String>,
    /// `Config.Cmd` (one argument per persisted line).
    pub cmd: Vec<String>,
    /// `Config.Entrypoint` (one argument per persisted line).
    pub entrypoint: Vec<String>,
}

fn read_image_config_files(
    env_path: &Path,
    workdir_path: &Path,
) -> Result<Option<ImageConfig>, Error> {
    let env_exists = env_path.try_exists().with_context(|| {
        format!(
            "Failed to inspect OCI environment file {}",
            env_path.display()
        )
    })?;
    let workdir_exists = workdir_path.try_exists().with_context(|| {
        format!(
            "Failed to inspect OCI working-directory file {}",
            workdir_path.display()
        )
    })?;
    if !env_exists && !workdir_exists {
        return Ok(None);
    }

    let env = if env_exists {
        parse_env(&std::fs::read_to_string(env_path).with_context(|| {
            format!("Failed to read OCI environment file {}", env_path.display())
        })?)
    } else {
        Vec::new()
    };
    let workdir = if workdir_exists {
        parse_workdir(&std::fs::read_to_string(workdir_path).with_context(|| {
            format!(
                "Failed to read OCI working-directory file {}",
                workdir_path.display()
            )
        })?)
    } else {
        None
    };
    Ok(Some(ImageConfig {
        env,
        workdir,
        ..Default::default()
    }))
}

fn read_argv_file(path: &Path) -> Vec<String> {
    std::fs::read_to_string(path)
        .map(|text| {
            text.lines()
                .filter(|line| !line.is_empty())
                .map(|line| line.to_string())
                .collect()
        })
        .unwrap_or_default()
}

/// Read the persisted OCI config (Env + WorkingDir) captured at materialization
/// time. Missing files yield empty/None so images that declare neither still
/// run. File *presence*, rather than a non-empty Env, selects the location: an
/// image may legitimately declare a WorkingDir and no Env.
///
/// This is read from two candidate locations, in order, and the first that
/// yields a non-empty `Env` wins:
///
/// 1. The host cache dir beside the rootfs — valid when `guest_command` runs
///    *before* the chroot (e.g. program validation).
/// 2. The absolute in-root path (`/.hermit-oci-env`) — valid when
///    `guest_command` runs *inside* the container, after `chroot(rootfs)`, where
///    the host cache path (an absolute host path) no longer resolves. The
///    materializer writes a copy of the config here for exactly this case.
///
/// The two-location read is what makes the image-declared environment reach the
/// guest: the environment that actually runs the program is built in the forked,
/// chrooted child, so it can only see files that live inside the rootfs.
pub(crate) fn read_image_config(image_ref: &str) -> Result<ImageConfig, Error> {
    // A local image's cache dir derives from its source files; inside the
    // chroot those host paths no longer resolve, so a lookup failure here
    // falls through to the in-root copy instead of failing the run. A
    // malformed local source is still refused by name at materialization.
    //
    // Both trees of an image hold the same config files, written by the same
    // `finish_materialized_rootfs`; an audited run may have materialized
    // only the audited one, so it is read when the plain one is absent.
    for variant in [RootfsVariant::Plain, RootfsVariant::Audited] {
        if let Ok(cache) = cache_dir_for(image_ref, variant)
            && let Some(mut host) =
                read_image_config_files(&env_file(&cache), &workdir_file(&cache))?
        {
            host.cmd = read_argv_file(&cache.join(CMD_BASENAME));
            host.entrypoint = read_argv_file(&cache.join(ENTRYPOINT_BASENAME));
            return Ok(host);
        }
    }
    // Fall back to the in-root copy (post-chroot view).
    if let Some(mut in_root) = read_image_config_files(
        &Path::new("/").join(ENV_BASENAME),
        &Path::new("/").join(WORKDIR_BASENAME),
    )? {
        in_root.cmd = read_argv_file(&Path::new("/").join(CMD_BASENAME));
        in_root.entrypoint = read_argv_file(&Path::new("/").join(ENTRYPOINT_BASENAME));
        return Ok(in_root);
    }
    Ok(ImageConfig::default())
}

/// The text of a materialized tree's Env file for `config`.
fn env_text(config: &crate::app::podman_store::ImageRunConfig) -> String {
    config
        .env
        .iter()
        .map(|(k, v)| format!("{k}={v}\n"))
        .collect()
}

/// The text of a materialized tree's WorkingDir file for `config`.
fn workdir_text(config: &crate::app::podman_store::ImageRunConfig) -> String {
    config
        .workdir
        .as_deref()
        .map(|w| format!("{w}\n"))
        .unwrap_or_default()
}

/// `config`'s Env and WorkingDir as a run reads them back from a
/// materialized tree's config files ([`read_image_config`]), so that a run
/// holding the config it bound sees exactly what a run reading those files
/// sees. Cmd and Entrypoint are carried as they are.
pub(crate) fn persisted_view(config: &crate::app::podman_store::ImageRunConfig) -> ImageConfig {
    ImageConfig {
        env: parse_env(&env_text(config)),
        workdir: parse_workdir(&workdir_text(config)),
        cmd: config.cmd.clone(),
        entrypoint: config.entrypoint.clone(),
    }
}

fn parse_env(contents: &str) -> Vec<(String, String)> {
    contents
        .lines()
        .filter_map(|line| {
            let line = line.trim_end_matches('\r');
            if line.is_empty() {
                return None;
            }
            line.split_once('=')
                .map(|(k, v)| (k.to_string(), v.to_string()))
        })
        .collect()
}

fn parse_workdir(contents: &str) -> Option<String> {
    let trimmed = contents.trim();
    if trimmed.is_empty() || trimmed == "/" {
        None
    } else {
        Some(trimmed.to_string())
    }
}

/// A materialized rootfs and the content identity it was materialized
/// from, when that identity could be established. `identity` is `None`
/// only on the legacy store-cache fallback where no store resolution is
/// available; callers that recorded an identity must refuse to run against
/// such a tree.
pub(crate) struct MaterializedRootfs {
    pub path: PathBuf,
    pub identity: Option<crate::app::manifest::Image>,
}

/// Refuse a materialized tree whose content identity differs from the
/// identity a run manifest recorded. An absent expected identity means the
/// run made no manifest claim and imposes no check.
pub(crate) fn ensure_materialized_identity_matches(
    image_ref: &str,
    expected: Option<&crate::app::manifest::Image>,
    actual: Option<&crate::app::manifest::Image>,
) -> Result<(), Error> {
    let Some(expected) = expected else {
        return Ok(());
    };
    let actual = actual.ok_or_else(|| {
        Error::msg(format!(
            "image {image_ref:?} materialized without a resolved content identity, \
             so it cannot be bound to the identity recorded in this run's manifest"
        ))
    })?;
    if expected.same_content_identity(actual) {
        Ok(())
    } else {
        Err(Error::msg(format!(
            "image {image_ref:?} materialized as {actual:?}, which does not match \
             the image identity recorded in this run's manifest ({expected:?}); \
             refusing to run different content than the manifest names"
        )))
    }
}

/// Materialize the given OCI image reference into a plain, user-owned rootfs
/// directory and return it with its resolved identity. Reusing a previously
/// materialized reference is a no-op that returns the cached directory.
///
/// `image_ref` must already be in the local podman store, e.g.
/// `docker.io/library/busybox@sha256:...` (digest-pinned, recommended for
/// determinism) or `docker.io/library/busybox:latest`, or name a local image
/// input — `oci-dir:/path` or `docker-archive:/path.tar` with an absolute or
/// `./`-/`../`-relative path (see [`crate::app::image_source`]).
///
/// `variant` selects the tree: [`RootfsVariant::Plain`] for an ordinary run,
/// [`RootfsVariant::Audited`] for `hermit run --audit` (see
/// [`RootfsVariant`]). The two are materialized and cached independently.
pub(crate) fn materialize_rootfs(
    image_ref: &str,
    variant: RootfsVariant,
) -> Result<MaterializedRootfs, Error> {
    use crate::app::image_source::ImageSourceRef;
    match crate::app::image_source::parse_image_source(image_ref) {
        ImageSourceRef::Local { kind, path } => {
            return materialize_via_local_source(kind, &path, variant);
        }
        ImageSourceRef::BareRelative { kind, remainder } => {
            return Err(crate::app::image_source::bare_relative_error(
                kind, &remainder,
            ));
        }
        ImageSourceRef::StoreReference => {}
    }
    // Resolve once and use that exact resolution for both the cache key
    // and the layer copy below, so the identity returned here is the
    // identity of the tree being executed. A failed resolution preserves
    // the legacy cache-hit fallback, but yields no identity.
    let resolved_store = match crate::app::podman_store::PodmanStore::probe()? {
        Some(store) => store
            .resolve(image_ref)
            .ok()
            .map(|resolved| (store, resolved)),
        None => None,
    };
    let identity = resolved_store
        .as_ref()
        .map(|(_, resolved)| image_from_resolved(image_ref, resolved))
        .transpose()?;
    let cache = match &resolved_store {
        Some((_, resolved)) => rootfs_cache_dir_for(&resolved.id, variant)?,
        None => rootfs_cache_dir_for(&canonical_image_ref(image_ref), variant)?,
    };
    let rootfs = cache.join("rootfs");
    let cached = |identity| {
        tracing::info!(
            "Reusing cached OCI rootfs for {} at {}",
            image_ref,
            rootfs.display()
        );
        MaterializedRootfs {
            path: rootfs.clone(),
            identity,
        }
    };
    if ready_marker(&cache).exists() {
        return Ok(cached(identity));
    }

    std::fs::create_dir_all(&rootfs)
        .with_context(|| format!("Failed to create rootfs cache dir {}", rootfs.display()))?;
    // One materializer per cache entry, from the readiness recheck
    // through the marker write. Parallel runs of one uncached image
    // against a shared cache are ordinary, and without the lock the
    // clear below made their race worse than a wrong tree: a run that
    // checked the marker just before a concurrent run finished would
    // empty the finished tree, possibly with that run's guest already
    // executing in it, and interleaved copies could recreate a lower
    // layer's symlink after the other run settled that destination.
    // The entry is what's locked, not its parent, so different images
    // still materialize in parallel and prune — which locks the parent
    // and keeps live entries — gains no lock ordering to reason about.
    // A Hermit old enough not to take this lock stays part of the
    // version-thrash residual [`STORE_OVERLAY_MERGE`] names.
    let _materializing = lock_cache_dir(&cache)?;
    if ready_marker(&cache).exists() {
        return Ok(cached(identity));
    }
    tracing::info!("Materializing OCI rootfs for {}", image_ref);

    // Copy the merged tree out of the local podman store's overlay layers.
    let materialized = match &resolved_store {
        Some((store, resolved)) => {
            materialize_via_podman_store(store, resolved, &cache, &rootfs, variant)?
        }
        None => false,
    };
    if materialized {
        std::fs::write(ready_marker(&cache), image_ref.as_bytes())
            .context("Failed to write OCI rootfs readiness marker")?;
        return Ok(MaterializedRootfs {
            path: rootfs,
            identity,
        });
    }

    Err(Error::msg(format!(
        "image {image_ref} is not in the local podman store, so there is no \
         rootfs to materialize. Fetch it first with `hermit oci pull {image_ref}` \
         (or `podman pull {image_ref}`), then re-run."
    )))
}

/// Copy the merged rootfs out of the podman store's overlay layers.
/// Returns `Ok(false)` when no store holds the image. Layers apply
/// base-first onto a cleared tree; overlay whiteouts are honored.
fn materialize_via_podman_store(
    store: &crate::app::podman_store::PodmanStore,
    resolved: &crate::app::podman_store::ResolvedImage,
    cache: &Path,
    rootfs: &Path,
    variant: RootfsVariant,
) -> Result<bool, Error> {
    let Ok(layers) = store.overlay_dirs(resolved) else {
        return Ok(false);
    };
    if layers.is_empty() {
        return Ok(false);
    }
    // Nothing here is ready: the caller rechecked the marker under the
    // entry's lock and holds it through the marker write, so no
    // concurrent materializer can be in this tree either. Anything
    // standing in the rootfs is a partial tree from a run that died
    // partway — whiteout nodes the copy hadn't taken off again
    // included — and applying onto it would keep whatever the image
    // doesn't name.
    clear_unready_rootfs(rootfs)?;
    // overlay_dirs is topmost-first; overlay application is base-first.
    for layer in layers.iter().rev() {
        apply_overlay_layer(Path::new(layer), rootfs)?;
    }
    let config = store.config(resolved)?;
    finish_materialized_rootfs(cache, rootfs, &config, variant)?;
    Ok(true)
}

/// Remove a cache tree, restoring writable directory modes first: a
/// partial local materialization can contain read-only (`0555`) layer
/// directories that plain `remove_dir_all` cannot empty as their owner
/// without a chmod pass. Symlinks are never followed.
fn remove_tree(path: &Path) {
    fn make_writable(dir: &Path) {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o755));
        if let Ok(entries) = std::fs::read_dir(dir) {
            for entry in entries.flatten() {
                let child = entry.path();
                if let Ok(meta) = std::fs::symlink_metadata(&child)
                    && meta.is_dir()
                    && !meta.file_type().is_symlink()
                {
                    make_writable(&child);
                }
            }
        }
    }
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => {
            make_writable(path);
            let _ = std::fs::remove_dir_all(path);
        }
        Ok(_) => {
            let _ = std::fs::remove_file(path);
        }
        Err(_) => {}
    }
}

/// An exclusive `flock` on one rootfs cache directory, held over the
/// whole span a readiness check has to stay true for. A local-image
/// publish locks the entries' parent from its readiness check through
/// the rename into place. Every such publish re-checks readiness under
/// it and clears only an entry that is not a ready tree; and since a
/// ready tree reaches the final location only through such a publish,
/// none can appear between that check and the clear. A ready tree is
/// therefore never deleted by a publish. Prune locks that same parent
/// from its live set through its last removal ([`prune_cache_dirs`]),
/// so prune never removes one either. A store materialization instead
/// locks its own cache entry ([`materialize_rootfs`]), from its
/// readiness recheck through the clear, the layers, the finishing
/// steps and the marker write, so a concurrent winner of that image is
/// never cleared while different images still materialize in parallel.
/// Released when dropped, and by the kernel if the process dies.
struct CacheDirLock {
    _held: std::fs::File,
}

/// Takes [`CacheDirLock`] on `base`, waiting for any other holder. A failure
/// to open or lock refuses the work rather than racing it.
fn lock_cache_dir(base: &Path) -> Result<CacheDirLock, Error> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::OpenOptionsExt;
    let dir = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY)
        .open(base)
        .with_context(|| {
            format!(
                "Failed to open rootfs cache dir {} to lock it",
                base.display()
            )
        })?;
    loop {
        // SAFETY: the descriptor is open for the duration of the call.
        if unsafe { libc::flock(dir.as_raw_fd(), libc::LOCK_EX) } == 0 {
            return Ok(CacheDirLock { _held: dir });
        }
        let err = std::io::Error::last_os_error();
        if err.kind() != std::io::ErrorKind::Interrupted {
            return Err(Error::from(err).context(format!(
                "Failed to lock rootfs cache dir {}",
                base.display()
            )));
        }
    }
}

/// Materialize a local image input (`oci-dir:`/`docker-archive:`) into the
/// rootfs cache, keyed by its verified content identity; podman is never
/// invoked on this path.
///
/// The cache is checked first. For an OCI layout, finding the identity
/// reads and verifies only the index, the manifest and the config: the
/// manifest digest pins every layer, and a ready tree was built from layers
/// that were verified, so a cache hit reads and hashes no layer bytes. On a
/// miss, each layer's blob digest, size and diff_id are verified in one read
/// of the blob ([`crate::app::image_source::PendingLocalImage::verify`])
/// before anything is applied. A docker archive is verified whole when it
/// is opened, because its identity comes from scanning the archive.
///
/// Materialization is atomic at cache granularity: layers apply into a
/// per-identity, per-process staging directory beside the final cache
/// entry, the readiness marker is written inside staging last, and the
/// completed staging directory is renamed into place. An interrupted run
/// therefore leaves only a staging directory — cleaned up on entry — and
/// never a partial, possibly `0555`-locked tree at the final location.
/// If a concurrent materializer publishes the same identity first, the
/// completed tree is reused and the staging copy is discarded. The publish
/// (readiness check, clearing a stale entry, rename) runs under
/// [`CacheDirLock`], so a concurrent winner is never cleared.
///
/// Readiness is a marker naming exactly this identity ([`local_tree_ready`]),
/// checked on the initial hit and on both concurrent-winner branches. This
/// covers local `oci-dir:` and `docker-archive:` images in both cache
/// variants (plain and audited), which share [`materialize_local_at`]. The
/// podman-store path keeps its own marker: podman verifies the layers of its
/// own store, and that path does not apply local layer blobs.
fn materialize_via_local_source(
    kind: crate::app::image_source::LocalImageKind,
    path: &Path,
    variant: RootfsVariant,
) -> Result<MaterializedRootfs, Error> {
    let pending = crate::app::image_source::open_local_image(kind, path)?;
    let cache = local_rootfs_cache_dir(&pending.identity(), variant)?;
    materialize_local_at(
        kind,
        pending,
        &cache,
        variant,
        &mut crate::app::image_source::LayerHashCount::default(),
    )
}

/// A staging tree, removed when this value is dropped unless it was
/// published: on every path out of a materialization, error and panic
/// included, nothing of it is left behind.
struct StagingTree {
    path: PathBuf,
    published: bool,
}

impl Drop for StagingTree {
    fn drop(&mut self) {
        if !self.published {
            remove_tree(&self.path);
        }
    }
}

/// [`materialize_via_local_source`] with the cache directory given, adding
/// the layer bytes it hashes to `hashed` (none on a cache hit).
fn materialize_local_at(
    kind: crate::app::image_source::LocalImageKind,
    pending: crate::app::image_source::PendingLocalImage,
    cache: &Path,
    variant: RootfsVariant,
    hashed: &mut crate::app::image_source::LayerHashCount,
) -> Result<MaterializedRootfs, Error> {
    let image_identity = pending.identity();
    let identity = Some(image_from_local_identity(kind, &image_identity)?);
    let rootfs = cache.join("rootfs");
    if local_tree_ready(cache, &image_identity) {
        tracing::info!(
            "Reusing cached OCI rootfs for {} at {}",
            image_identity,
            rootfs.display()
        );
        return Ok(MaterializedRootfs {
            path: rootfs,
            identity,
        });
    }
    let base = cache
        .parent()
        .map(Path::to_path_buf)
        .ok_or_else(|| Error::msg("OCI rootfs cache dir has no parent".to_string()))?;
    let key = cache
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    // Clean up staging leftovers first: our own earlier staging, and staging
    // from processes that no longer exist. A live concurrent materializer's
    // staging (its pid still exists) is left alone. This runs before
    // verification, so a miss that is then refused leaves no stale staging
    // behind either.
    let my_pid = std::process::id();
    if let Ok(entries) = std::fs::read_dir(&base) {
        let prefix = format!("{key}.staging-");
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let Some(pid_text) = name.strip_prefix(&prefix) else {
                continue;
            };
            let stale = match pid_text.parse::<u32>() {
                Ok(pid) => pid == my_pid || !Path::new(&format!("/proc/{pid}")).exists(),
                Err(_) => false,
            };
            if stale {
                remove_tree(&entry.path());
            }
        }
    }
    // A miss: verify every layer before anything is created or applied. The
    // verified image's layers are Hermit's own private copies, written by
    // that one verifying read; only they are applied, so no byte of the
    // image's own blobs is read again.
    let loaded = pending.verify(hashed)?;
    std::fs::create_dir_all(&base)
        .with_context(|| format!("Failed to create rootfs cache dir {}", base.display()))?;
    let mut staging = StagingTree {
        path: base.join(format!("{key}.staging-{my_pid}")),
        published: false,
    };
    let staging_rootfs = staging.path.join("rootfs");
    tracing::info!("Materializing OCI rootfs for {}", loaded.identity);
    std::fs::create_dir_all(&staging_rootfs).with_context(|| {
        format!(
            "Failed to create rootfs staging dir {}",
            staging_rootfs.display()
        )
    })?;
    crate::app::image_source::apply_layers(&loaded, &staging_rootfs)?;
    finish_materialized_rootfs(&staging.path, &staging_rootfs, &loaded.config, variant)?;
    std::fs::write(ready_marker(&staging.path), loaded.identity.as_bytes())
        .context("Failed to write OCI rootfs readiness marker")?;
    // Publish, under the cache dir lock: the readiness check, the clear and
    // the rename are one step for every publisher of this cache. A complete
    // tree of this identity that appeared meanwhile (a concurrent
    // materializer) wins. An entry whose marker cannot be read is kept, and
    // the publish refused. Any other final entry is cleared to unblock the
    // rename: it can only be a leftover from before staging existed, because
    // this path never writes to the final location directly.
    let published = MaterializedRootfs {
        path: rootfs,
        identity,
    };
    let _publishing = lock_cache_dir(&base)?;
    match local_marker(cache) {
        LocalMarker::Local(found) if found == loaded.identity => return Ok(published),
        LocalMarker::Unreadable(err) => {
            return Err(Error::from(err).context(format!(
                "Cannot read the readiness marker of the cached rootfs {}: Hermit keeps that \
                 entry and does not replace it. Remove it by hand if it is not wanted.",
                cache.display()
            )));
        }
        LocalMarker::Local(_) | LocalMarker::NotLocal => {}
    }
    #[cfg(test)]
    crate::app::image_source::test_seam::before_clear(cache);
    if std::fs::symlink_metadata(cache).is_ok() {
        remove_tree(cache);
    }
    match std::fs::rename(&staging.path, cache) {
        Ok(()) => {
            staging.published = true;
            Ok(published)
        }
        Err(_) if local_tree_ready(cache, &loaded.identity) => Ok(published),
        Err(rename_err) => Err(Error::from(rename_err).context(format!(
            "Failed to move materialized rootfs for {} into place at {}",
            loaded.identity,
            cache.display()
        ))),
    }
}

/// Ensure `rootfs/rel` exists as a chain of real directories, refusing by
/// name if any component the image planted is a symlink: `create_dir_all`
/// and later writes would follow it outside the rootfs. Legitimate trees
/// (real directories or absent components) behave exactly as before.
fn ensure_real_dir(rootfs: &Path, rel: &str) -> Result<PathBuf, Error> {
    let mut current = rootfs.to_path_buf();
    for part in rel.split('/').filter(|part| !part.is_empty()) {
        current.push(part);
        match std::fs::symlink_metadata(&current) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(Error::msg(format!(
                    "refusing to write through symlinked directory {part:?} \
                     (rootfs path {rel:?}): the image planted a symlink where \
                     Hermit must create its own files, and following it would \
                     write outside the image root. Re-export the image with \
                     {rel:?} as a real directory."
                )));
            }
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => {
                return Err(Error::msg(format!(
                    "rootfs path {rel:?} is not a directory in the image, so \
                     Hermit cannot create its files there. Re-export the \
                     image with {rel:?} as a directory."
                )));
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                std::fs::create_dir(&current).with_context(|| {
                    format!("Failed to create rootfs directory {}", current.display())
                })?;
            }
            Err(e) => {
                return Err(
                    Error::from(e).context(format!("Failed to inspect {}", current.display()))
                );
            }
        }
    }
    Ok(current)
}

/// Write `bytes` at `rootfs/rel` (a single basename or a path whose parents
/// [`ensure_real_dir`] has already vetted) without ever following a
/// planted symlink at the final component: a symlink there is replaced
/// itself, and the file is created with `create_new` so nothing pre-existing
/// is written through.
fn write_in_root(rootfs: &Path, rel: &str, bytes: &[u8], what: &str) -> Result<(), Error> {
    use std::io::Write;
    let target = rootfs.join(rel);
    match std::fs::symlink_metadata(&target) {
        Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => {
            return Err(Error::msg(format!(
                "refusing to replace directory {rel:?} in the image root \
                 with {what}. Re-export the image without a directory there."
            )));
        }
        Ok(_) => {
            std::fs::remove_file(&target)
                .with_context(|| format!("Failed to replace {}", target.display()))?;
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            return Err(Error::from(e).context(format!("Failed to inspect {}", target.display())));
        }
    }
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&target)
        .with_context(|| format!("Failed to write {what}"))?;
    file.write_all(bytes)
        .with_context(|| format!("Failed to write {what}"))
}

/// The finishing steps every materialized rootfs needs, whichever source
/// produced the tree: mount points, `/etc/hostname`, device placeholder
/// files and `/dev` symlinks, and the persisted image config (beside the
/// rootfs for host-side reads, inside it for post-chroot reads). Shared by
/// the podman-store path and the local image inputs in
/// [`crate::app::image_source`] so both produce identical trees.
///
/// Every write into the tree is symlink-guarded (`lstat`, never
/// write-through): an image that plants `etc`, `dev`, or a `.hermit-oci-*`
/// name as a symlink to a host path cannot redirect these writes outside
/// the rootfs. Required directories are refused by name when symlinked; a
/// symlinked final component (device placeholder, `/dev` link, in-root
/// config file) is replaced itself.
fn finish_materialized_rootfs(
    cache: &Path,
    rootfs: &Path,
    config: &crate::app::podman_store::ImageRunConfig,
    variant: RootfsVariant,
) -> Result<(), Error> {
    if let Ok(meta) = std::fs::symlink_metadata(rootfs)
        && meta.file_type().is_symlink()
    {
        return Err(Error::msg(format!(
            "refusing to finish rootfs at {}: it is a symlink, and writing \
             into it would escape the cache.",
            rootfs.display()
        )));
    }
    // Mount points, device placeholders, and symlinks, here as plain
    // filesystem operations on our own cache.
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(rootfs, std::fs::Permissions::from_mode(0o755));
    }
    for dir in REQUIRED_DIRS {
        ensure_real_dir(rootfs, dir)
            .with_context(|| format!("Failed to create rootfs mount point {dir}"))?;
    }
    // The audited tree's `/outbox` mountpoint. An entry the image already
    // has there, of any kind (lstat, so a broken symlink counts), is the
    // image's own and is left alone: `hermit run --audit` decides whether it
    // can mount on it. It is not a required directory, so an image whose
    // `/outbox` is a file or a symlink still materializes.
    if variant == RootfsVariant::Audited {
        let outbox = rootfs.join(OUTBOX_DIR);
        match std::fs::symlink_metadata(&outbox) {
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                std::fs::create_dir(&outbox).with_context(|| {
                    format!(
                        "Failed to create the audit mount point {}",
                        outbox.display()
                    )
                })?;
                // Not left to the host's umask.
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&outbox, std::fs::Permissions::from_mode(0o755))
                    .with_context(|| format!("Failed to set the mode of {}", outbox.display()))?;
            }
            Err(e) => {
                return Err(
                    Error::from(e).context(format!("Failed to inspect {}", outbox.display()))
                );
            }
        }
    }
    // Container runtimes provide /etc/hostname; images often omit it. An
    // existing entry of any kind (lstat, so a broken symlink counts) is
    // the image's own and is left alone.
    ensure_real_dir(rootfs, "etc")?;
    let hostname_path = rootfs.join("etc/hostname");
    if std::fs::symlink_metadata(&hostname_path).is_err() {
        write_in_root(
            rootfs,
            "etc/hostname",
            b"hermetic-container.local\n",
            "rootfs /etc/hostname",
        )?;
    }
    for node in DEV_BIND_TARGETS.iter().chain(KVM_DEV_TARGETS.iter()) {
        write_in_root(
            rootfs,
            &format!("dev/{node}"),
            b"",
            &format!("device placeholder {node}"),
        )?;
    }
    for (link, target) in DEV_SYMLINKS {
        let link_path = rootfs.join("dev").join(link);
        match std::fs::symlink_metadata(&link_path) {
            Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => {
                return Err(Error::msg(format!(
                    "refusing to replace directory dev/{link} in the image \
                     root with a symlink. Re-export the image without a \
                     directory there."
                )));
            }
            Ok(_) => {
                std::fs::remove_file(&link_path)
                    .with_context(|| format!("Failed to replace /dev symlink {link}"))?;
            }
            Err(_) => {}
        }
        std::os::unix::fs::symlink(target, &link_path)
            .with_context(|| format!("Failed to create /dev symlink {link}"))?;
    }
    // Persist the image config beside and inside the rootfs, as a container runtime does, so later runs never re-read the store for Env/WorkingDir.
    let env_text = env_text(config);
    let workdir_text = workdir_text(config);
    std::fs::write(env_file(cache), &env_text).context("Failed to write OCI env file")?;
    std::fs::write(workdir_file(cache), &workdir_text)
        .context("Failed to write OCI workdir file")?;
    let argv_text =
        |argv: &[String]| -> String { argv.iter().map(|arg| format!("{arg}\n")).collect() };
    std::fs::write(cache.join(CMD_BASENAME), argv_text(&config.cmd))
        .context("Failed to write OCI cmd file")?;
    std::fs::write(
        cache.join(ENTRYPOINT_BASENAME),
        argv_text(&config.entrypoint),
    )
    .context("Failed to write OCI entrypoint file")?;
    write_in_root(
        rootfs,
        CMD_BASENAME,
        argv_text(&config.cmd).as_bytes(),
        "in-root OCI cmd file",
    )?;
    write_in_root(
        rootfs,
        ENTRYPOINT_BASENAME,
        argv_text(&config.entrypoint).as_bytes(),
        "in-root OCI entrypoint file",
    )?;
    write_in_root(
        rootfs,
        ENV_BASENAME,
        env_text.as_bytes(),
        "in-root OCI env file",
    )?;
    write_in_root(
        rootfs,
        WORKDIR_BASENAME,
        workdir_text.as_bytes(),
        "in-root OCI workdir file",
    )?;
    Ok(())
}

/// The private role this binary re-executes itself in to apply one store
/// overlay layer, under `podman unshare`. See [`apply_overlay_layer`].
pub(super) const APPLY_LAYER_ENTRY: &str = "__hermit-apply-overlay-layer";

/// The private role that clears an unready store rootfs, under the same
/// `podman unshare`. See [`clear_unready_rootfs`].
pub(super) const CLEAR_ROOTFS_ENTRY: &str = "__hermit-clear-overlay-rootfs";

/// Overlay bookkeeping a directory may carry in a store diff. Rootless
/// storage writes the `user.` spelling and rootful storage the
/// `trusted.` one, and the kernel means the same by both.
const OVERLAY_OPAQUE: &[&str] = &["user.overlay.opaque", "trusted.overlay.opaque"];

/// Overlay attributes that say an entry's data lives somewhere this diff
/// doesn't name. An image layer shouldn't carry them — containers/storage
/// unpacks a layer whole, and only a running container's upper layer
/// gains them — so one that does is refused rather than merged into a
/// tree that's quietly missing the data.
const OVERLAY_ELSEWHERE: &[&str] = &[
    "user.overlay.metacopy",
    "trusted.overlay.metacopy",
    "user.overlay.redirect",
    "trusted.overlay.redirect",
];

/// Overlay bookkeeping that isn't part of the guest's filesystem and
/// comes off the copy again.
const OVERLAY_BOOKKEEPING: &[&str] = &[
    "user.overlay.opaque",
    "trusted.overlay.opaque",
    "user.overlay.impure",
    "trusted.overlay.impure",
    "user.overlay.origin",
    "trusted.overlay.origin",
];

/// One piece of merge work for podman's user namespace.
enum OverlayRole<'a> {
    /// Clear everything standing in an unready rootfs.
    Clear { rootfs: &'a Path },
    /// Apply one store diff onto the tree below it.
    Apply { layer: &'a Path, rootfs: &'a Path },
}

impl OverlayRole<'_> {
    #[cfg(test)]
    fn rootfs(&self) -> &Path {
        match self {
            Self::Clear { rootfs } | Self::Apply { rootfs, .. } => rootfs,
        }
    }

    /// What a failure names, so an error says which work didn't happen.
    fn work(&self) -> String {
        match self {
            Self::Clear { rootfs } => {
                format!("clearing the unready rootfs {}", rootfs.display())
            }
            Self::Apply { layer, .. } => format!("applying overlay layer {}", layer.display()),
        }
    }
}

/// Apply one overlay layer onto `rootfs`, honouring whiteouts.
fn apply_overlay_layer(layer: &Path, rootfs: &Path) -> Result<(), Error> {
    run_overlay_role(OverlayRole::Apply { layer, rootfs })
}

/// Clear everything standing in `rootfs`, which holds no ready tree.
///
/// A run that died partway leaves whatever it had copied, whiteout
/// nodes included, and the next run used to apply the base layer onto
/// that: a 0:0 node met a regular file and every retry failed the same
/// way, while a stale file the image doesn't name quietly stayed in
/// the guest's tree. Clearing first makes the tree a function of the
/// image alone again. The caller holds the cache entry's lock and has
/// just rechecked the marker under it, which is what makes emptying
/// the tree safe: no concurrent materializer is in it, and no finished
/// tree can appear between that check and this clear.
fn clear_unready_rootfs(rootfs: &Path) -> Result<(), Error> {
    run_overlay_role(OverlayRole::Clear { rootfs })
}

/// Run `role` in this binary re-executed under `podman unshare`,
/// because only that user namespace can read a layer and write the
/// tree: entries belong to mapped sub-UIDs, and a directory the plain
/// invoking user can't list still holds whiteouts that count, in a
/// partial tree as much as in a diff. Scanning or deleting outside the
/// namespace would skip both silently. There's no fallback to working
/// as the plain user: a podman that can't enter a user namespace fails
/// the materialization by name, and no readiness marker is written.
fn run_overlay_role(role: OverlayRole<'_>) -> Result<(), Error> {
    let started = std::time::Instant::now();
    let mut attempt = 0;
    loop {
        let mut command = Command::new("podman");
        #[cfg(test)]
        crate::app::podman_store::isolate_for_test(&mut command);
        command.arg("unshare");
        overlay_role_command(&mut command, &role)?;
        let output = command
            .stdin(Stdio::null())
            .output()
            .with_context(|| format!("Failed to spawn `podman unshare` for {}", role.work()))?;
        if output.status.success() {
            return Ok(());
        }
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        attempt += 1;
        if !crate::app::podman_store::podman_database_locked(&stderr)
            || !crate::app::podman_store::wait_for_podman_lock(attempt, started)
        {
            let detail = format!("{}{}", stdout.trim(), stderr.trim());
            return Err(Error::msg(format!(
                "{} failed (exit {}): {}",
                role.work(),
                output.status,
                detail.trim()
            )));
        }
    }
}

/// Append this binary, in `role`, to `command`.
///
/// The executable is named by path rather than through `/proc/self/exe`,
/// which would name podman by the time the command runs. The other
/// private helpers re-execute `/proc/self/exe` so a replaced binary
/// can't change their protocol mid-run, and that isn't available here:
/// podman sits in between, and `/proc/<pid>/exe` isn't readable from
/// inside its namespace. A path is what remains, and the role runs with
/// the caller's own mapped ids either way. A libtest executable doesn't
/// enter the production main, so it re-executes an explicit test role
/// that runs the identical merge.
fn overlay_role_command(command: &mut Command, role: &OverlayRole<'_>) -> Result<(), Error> {
    let exe = std::env::current_exe()
        .context("cannot locate this Hermit executable to merge overlay layers")?;
    command.arg(exe);
    #[cfg(not(test))]
    match role {
        OverlayRole::Clear { rootfs } => command.arg(CLEAR_ROOTFS_ENTRY).arg(rootfs),
        OverlayRole::Apply { layer, rootfs } => {
            command.arg(APPLY_LAYER_ENTRY).arg(layer).arg(rootfs)
        }
    };
    #[cfg(test)]
    {
        command
            .arg("--exact")
            .arg("app::image::tests::apply_overlay_layer_entry")
            .arg("--nocapture")
            .arg("--test-threads=1")
            .env(TEST_ROOTFS, role.rootfs());
        match role {
            OverlayRole::Clear { .. } => command.env_remove(TEST_LAYER),
            OverlayRole::Apply { layer, .. } => command.env(TEST_LAYER, layer),
        };
    }
    Ok(())
}

#[cfg(test)]
pub(super) const TEST_LAYER: &str = "HERMIT_TEST_APPLY_OVERLAY_LAYER";
#[cfg(test)]
pub(super) const TEST_ROOTFS: &str = "HERMIT_TEST_APPLY_OVERLAY_ROOTFS";

/// Called before normal CLI parsing or logging. Returning `None` is the
/// normal CLI path; a recognized but malformed private entry is an
/// explicit error.
pub(super) fn maybe_run_overlay_role() -> Option<Result<(), Error>> {
    let mut args = std::env::args_os().skip(1);
    let entry = args.next()?;
    let applying = if entry == APPLY_LAYER_ENTRY {
        true
    } else if entry == CLEAR_ROOTFS_ENTRY {
        false
    } else {
        return None;
    };
    Some((|| {
        let layer = if applying {
            Some(PathBuf::from(args.next().context("missing overlay layer")?))
        } else {
            None
        };
        let rootfs = PathBuf::from(args.next().context("missing rootfs")?);
        anyhow::ensure!(args.next().is_none(), "unexpected overlay role arguments");
        super::retire_inherited_descriptors(&[])
            .context("retire unsolicited overlay role descriptors")?;
        match layer {
            Some(layer) => apply_overlay_layer_here(&layer, &rootfs),
            None => clear_rootfs_here(&rootfs),
        }
    })())
}

/// Refuse a rootfs that isn't a real directory, before anything is
/// deleted from it or copied into it: a symlink there would aim the
/// whole merge at whatever it points at.
fn real_rootfs(rootfs: &Path) -> Result<(), Error> {
    let meta = std::fs::symlink_metadata(rootfs)
        .with_context(|| format!("Failed to inspect rootfs {}", rootfs.display()))?;
    anyhow::ensure!(
        meta.is_dir() && !meta.file_type().is_symlink(),
        "refusing to merge overlay layers into {}: it isn't a real directory, \
         and merging there would write outside the cache",
        rootfs.display()
    );
    Ok(())
}

/// Remove everything standing in `rootfs`, in this process, which the
/// caller has put inside podman's user namespace. Entries go by name
/// and symlinks aren't followed, so a stale link to a host path is
/// unlinked rather than emptied.
fn clear_rootfs_here(rootfs: &Path) -> Result<(), Error> {
    real_rootfs(rootfs)?;
    for child in std::fs::read_dir(rootfs)
        .with_context(|| format!("Failed to read unready rootfs {}", rootfs.display()))?
    {
        remove_entry(&child?.path())?;
    }
    Ok(())
}

/// What one entry of a store diff means for the tree below it.
enum LayerEntry {
    /// A directory, opaque where the diff marks it so.
    Directory { rel: PathBuf, opaque: bool },
    /// An entry the diff deletes, named by the path it deletes and by
    /// the marker the copy will carry over. Overlay storage writes a
    /// same-name character device 0:0; a tar layer's `.wh.<name>` marker
    /// shouldn't reach a diff, but it means the same thing if it does.
    Whiteout { target: PathBuf, marker: PathBuf },
    /// A tar layer's opaque marker, `.wh..wh..opq`, where the diff's
    /// own spelling is the attribute on the directory itself.
    OpaqueMarker { dir: PathBuf, marker: PathBuf },
    /// Anything else the diff carries: a file, symlink, FIFO or device.
    Payload { rel: PathBuf },
}

/// Apply `layer` onto `rootfs` in this process, which the caller has put
/// inside podman's user namespace.
///
/// Within one layer the deletions act on the lower layers' tree only, as
/// they do for tar layers in [`crate::app::image_source`]: the merge
/// clears opaque directories and applies whiteouts before it copies the
/// layer's own entries over them. The copy itself settles nothing, so
/// the merge settles every destination first. GNU `cp -a` writes a
/// regular file *through* a symlink standing at its destination — an
/// absolute one included, which lets a lower layer choose a host path
/// and this layer choose its new contents — blocks forever on a FIFO
/// there, and refuses a dangling symlink, a 0:0 node and either
/// direction of a file/directory change. Two rules cover the whole
/// domain, whatever types meet: a directory's destination is a real
/// directory or absent, settled shallowest first so a symlink a lower
/// layer planted where this layer has a directory is removed before
/// anything is deleted or copied through it, and every other entry's
/// destination is absent, markers included, because a `.wh.` marker
/// copies over a planted symlink exactly as a file does.
fn apply_overlay_layer_here(layer: &Path, rootfs: &Path) -> Result<(), Error> {
    real_rootfs(rootfs)?;
    let entries = scan_overlay_layer(layer)?;
    let mut directories: Vec<(&PathBuf, bool)> = entries
        .iter()
        .filter_map(|entry| match entry {
            LayerEntry::Directory { rel, opaque } => Some((rel, *opaque)),
            _ => None,
        })
        .collect();
    directories.sort_by_key(|(rel, _)| rel.components().count());

    for (rel, _) in &directories {
        let target = rootfs.join(rel);
        match std::fs::symlink_metadata(&target) {
            Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => {}
            Ok(_) => remove_entry(&target)?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(
                    Error::from(error).context(format!("Failed to inspect {}", target.display()))
                );
            }
        }
    }
    let opaque = directories
        .iter()
        .filter(|(_, opaque)| *opaque)
        .map(|(rel, _)| (*rel).clone())
        .chain(entries.iter().filter_map(|entry| match entry {
            LayerEntry::OpaqueMarker { dir, .. } => Some(dir.clone()),
            _ => None,
        }));
    for rel in opaque {
        let dir = rootfs.join(&rel);
        // Settled above, so it's a real directory or absent.
        match std::fs::read_dir(&dir) {
            Ok(children) => {
                for child in children {
                    remove_entry(&child?.path())?;
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(Error::from(error)
                    .context(format!("Failed to read opaque directory {}", dir.display())));
            }
        }
    }
    for entry in &entries {
        if let LayerEntry::Whiteout { target, .. } = entry {
            remove_entry(&rootfs.join(target))?;
        }
    }
    // Every destination the copy will create as something other than a
    // directory, gone before the copy runs. The tar applier removes
    // each non-directory payload's existing entry for the same reason;
    // a diff also carries its markers, so they settle here too. An
    // overlay whiteout's marker is its target and is already gone.
    for entry in &entries {
        let destination = match entry {
            LayerEntry::Directory { .. } => continue,
            LayerEntry::Whiteout { marker, .. } | LayerEntry::OpaqueMarker { marker, .. } => marker,
            LayerEntry::Payload { rel } => rel,
        };
        remove_entry(&rootfs.join(destination))?;
    }

    // Copy the layer with `cp -a` so modes, mtimes, symlinks, hardlinks
    // and extended attributes survive as storage wrote them. The copy
    // creates every non-directory entry whole, since nothing stands at
    // its destination: a hardlink pair in this layer arrives as a pair,
    // and a name whose other hardlink a whiteout removed stands alone.
    let output = Command::new("cp")
        .arg("-a")
        .arg(format!("{}/.", layer.display()))
        .arg(format!("{}/", rootfs.display()))
        .stdin(Stdio::null())
        .output()
        .context("Failed to spawn `cp` to apply an overlay layer")?;
    if !output.status.success() {
        return Err(Error::msg(format!(
            "cp failed applying overlay layer {} (exit {}): {}",
            layer.display(),
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }

    // The copy carried the whiteout nodes and the overlay bookkeeping
    // over with the payload. Neither belongs to the guest: a 0:0 node
    // left standing is what a later layer's re-added file met, and an
    // opaque attribute describes a merge that's already happened. The
    // bookkeeping comes off files as well as directories, because a
    // file can carry `origin` and storage keeps a planted one.
    for entry in &entries {
        match entry {
            LayerEntry::Whiteout { marker, .. } | LayerEntry::OpaqueMarker { marker, .. } => {
                remove_entry(&rootfs.join(marker))?;
            }
            LayerEntry::Directory { rel, .. } | LayerEntry::Payload { rel } => {
                strip_overlay_xattrs(&rootfs.join(rel))?;
            }
        }
    }
    Ok(())
}

/// Read a whole store diff: every entry in it, classified, with the
/// layer's own root first so an opaque root counts too. A directory
/// that can't be read is an error rather than a directory with nothing
/// in it, and symlinks are never followed.
fn scan_overlay_layer(layer: &Path) -> Result<Vec<LayerEntry>, Error> {
    let mut entries = vec![classify_layer_entry(layer, PathBuf::new())?];
    let mut pending = vec![PathBuf::new()];
    while let Some(rel) = pending.pop() {
        let dir = layer.join(&rel);
        let mut children: Vec<PathBuf> = std::fs::read_dir(&dir)
            .with_context(|| {
                format!(
                    "Failed to read overlay layer directory {}; the image can't be \
                     materialized without knowing what's in it",
                    dir.display()
                )
            })?
            .map(|child| child.map(|child| rel.join(child.file_name())))
            .collect::<std::io::Result<_>>()?;
        // A stable order, so a failure names the same entry every run.
        children.sort();
        for child in children {
            let entry = classify_layer_entry(layer, child)?;
            if let LayerEntry::Directory { rel, .. } = &entry {
                pending.push(rel.clone());
            }
            entries.push(entry);
        }
    }
    Ok(entries)
}

fn classify_layer_entry(layer: &Path, rel: PathBuf) -> Result<LayerEntry, Error> {
    use std::os::unix::fs::FileTypeExt;
    use std::os::unix::fs::MetadataExt;

    let path = layer.join(&rel);
    let meta = std::fs::symlink_metadata(&path)
        .with_context(|| format!("Failed to inspect overlay layer entry {}", path.display()))?;
    let attributes = xattr_names(&path)?;
    if let Some(name) = attributes
        .iter()
        .find(|name| OVERLAY_ELSEWHERE.contains(&name.as_str()))
    {
        anyhow::bail!(
            "refusing overlay layer entry {rel:?} in {}: it carries {name}, which says \
             its data lives outside this layer, so copying the layer would build a tree \
             that's missing it. Re-export the image with its layers stored whole: \
             re-pulling returns the same bytes, because the attribute is in the layer.",
            layer.display()
        );
    }
    anyhow::ensure!(
        !rel.as_os_str().is_empty() || (meta.is_dir() && !meta.file_type().is_symlink()),
        "refusing overlay layer {}: its root isn't a real directory",
        layer.display()
    );
    if meta.is_dir() && !meta.file_type().is_symlink() {
        // Opaque is a value, not a presence. The kernel hides the lower
        // contents only where the attribute is exactly "y", and storage
        // preserves a planted "n", so honouring the name alone would
        // delete files podman's own merged view keeps.
        let mut opaque = false;
        for name in attributes
            .iter()
            .filter(|name| OVERLAY_OPAQUE.contains(&name.as_str()))
        {
            opaque |= xattr_value(&path, name)? == b"y";
        }
        return Ok(LayerEntry::Directory { rel, opaque });
    }
    // Overlayfs spells a deletion as a character device 0:0 under the
    // deleted entry's own name, whatever that entry was.
    if meta.file_type().is_char_device() && meta.rdev() == 0 {
        anyhow::ensure!(
            !rel.as_os_str().is_empty(),
            "refusing overlay layer {}: its root is a whiteout",
            layer.display()
        );
        return Ok(LayerEntry::Whiteout {
            target: rel.clone(),
            marker: rel,
        });
    }
    if let Some(name) = rel.file_name().and_then(|name| name.to_str())
        && let Some(target) = name.strip_prefix(".wh.")
    {
        let parent = rel.parent().map(Path::to_path_buf).unwrap_or_default();
        if name == ".wh..wh..opq" {
            return Ok(LayerEntry::OpaqueMarker {
                dir: parent,
                marker: rel,
            });
        }
        anyhow::ensure!(
            !target.is_empty() && target != "." && target != ".." && !target.contains('/'),
            "refusing whiteout {rel:?} in {}: a whiteout may only delete one named entry \
             in its own directory, never \".\" or \"..\"",
            layer.display()
        );
        return Ok(LayerEntry::Whiteout {
            target: parent.join(target),
            marker: rel,
        });
    }
    Ok(LayerEntry::Payload { rel })
}

fn xattr_path(path: &Path) -> Result<std::ffi::CString, Error> {
    use std::os::unix::ffi::OsStrExt;

    std::ffi::CString::new(path.as_os_str().as_bytes())
        .with_context(|| format!("overlay layer path {} holds a NUL", path.display()))
}

/// The value of extended attribute `name` on `path`, never following a
/// symlink. `name` came from listing that same entry, so a value that
/// can't be read is an error rather than an attribute to guess at.
fn xattr_value(path: &Path, name: &str) -> Result<Vec<u8>, Error> {
    let path_c = xattr_path(path)?;
    let name_c = std::ffi::CString::new(name)
        .with_context(|| format!("overlay attribute {name:?} holds a NUL"))?;
    let mut buffer = vec![0u8; 64];
    loop {
        match crate::r#unsafe::lgetxattr(&path_c, &name_c, &mut buffer) {
            Ok(size) => {
                buffer.truncate(size);
                return Ok(buffer);
            }
            Err(error) if error.raw_os_error() == Some(libc::ERANGE) => {
                buffer.resize(buffer.len() * 2, 0);
            }
            Err(error) => {
                return Err(Error::from(error).context(format!(
                    "Failed to read the {name} attribute of {}",
                    path.display()
                )));
            }
        }
    }
}

/// The extended attribute names of `path`, never following a symlink. A
/// filesystem without extended attributes carries none, which also means
/// no directory in it can be opaque.
fn xattr_names(path: &Path) -> Result<Vec<String>, Error> {
    let path_c = xattr_path(path)?;
    let mut buffer = vec![0u8; 4096];
    loop {
        match crate::r#unsafe::llistxattr(&path_c, &mut buffer) {
            Ok(size) => {
                buffer.truncate(size);
                return Ok(buffer
                    .split(|byte| *byte == 0)
                    .filter(|name| !name.is_empty())
                    .map(|name| String::from_utf8_lossy(name).into_owned())
                    .collect());
            }
            Err(error) if error.raw_os_error() == Some(libc::ERANGE) => {
                buffer.resize(buffer.len() * 2, 0);
            }
            Err(error) if error.raw_os_error() == Some(libc::ENOTSUP) => return Ok(Vec::new()),
            Err(error) => {
                return Err(Error::from(error).context(format!(
                    "Failed to list the extended attributes of {}",
                    path.display()
                )));
            }
        }
    }
}

/// Take the overlay bookkeeping off a copied entry. An attribute the
/// copy didn't carry — `trusted.` ones need privilege the copy may not
/// have had — is already gone.
fn strip_overlay_xattrs(path: &Path) -> Result<(), Error> {
    use std::os::unix::ffi::OsStrExt;

    if std::fs::symlink_metadata(path).is_err() {
        return Ok(());
    }
    let path_c = std::ffi::CString::new(path.as_os_str().as_bytes())
        .with_context(|| format!("rootfs path {} holds a NUL", path.display()))?;
    for name in OVERLAY_BOOKKEEPING {
        let name_c = std::ffi::CString::new(*name).expect("a literal attribute name");
        match crate::r#unsafe::lremovexattr(&path_c, &name_c) {
            Ok(()) => {}
            Err(error)
                if matches!(
                    error.raw_os_error(),
                    Some(libc::ENODATA) | Some(libc::ENOTSUP) | Some(libc::EPERM)
                ) => {}
            Err(error) => {
                return Err(Error::from(error)
                    .context(format!("Failed to remove {name} from {}", path.display())));
            }
        }
    }
    Ok(())
}

/// Remove one entry of the tree being built, a directory with everything
/// in it. An entry that isn't there is already deleted; every other
/// failure stops the materialization, since a tree that kept what the
/// image deleted is worse than no tree.
fn remove_entry(path: &Path) -> Result<(), Error> {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(Error::from(error).context(format!("Failed to inspect {}", path.display())));
        }
    };
    let removed = if meta.is_dir() && !meta.file_type().is_symlink() {
        std::fs::remove_dir_all(path)
    } else {
        std::fs::remove_file(path)
    };
    removed.with_context(|| {
        format!(
            "Failed to remove {} while merging overlay layers",
            path.display()
        )
    })
}

/// Resolve an absolute guest path to its on-host location *inside* the rootfs,
/// following symlinks the way the kernel would once the guest has `chroot`ed in.
///
/// This is necessary because images (nixos/nix is the extreme case) populate
/// `/bin/sh`, `/usr/bin/env`, etc. as symlinks whose targets are **absolute**
/// guest paths (e.g. `/nix/store/...-bash/bin/bash`). Those targets only resolve
/// correctly relative to the image root; a naive `fs::metadata` on the host
/// would follow them against the *host* `/` and fail. We therefore walk the path
/// component by component, and whenever we hit a symlink we re-root an absolute
/// target back onto `rootfs` (a relative target stays relative to the link's
/// directory), exactly as a chrooted kernel would. The hop budget guards against
/// symlink loops.
///
/// Returns the final on-host path (which the caller can `stat`/validate). The
/// returned path is not guaranteed to exist; the caller performs that check so
/// it can produce a task-appropriate error message.
pub(crate) fn resolve_in_rootfs(rootfs: &Path, guest_abs: &Path) -> PathBuf {
    const MAX_HOPS: usize = 40;

    // `current` is an on-host path that always stays within `rootfs`.
    let mut current = rootfs.to_path_buf();
    // Remaining guest components to process, as a stack (front = next).
    let mut pending: Vec<std::ffi::OsString> = guest_abs
        .components()
        .filter_map(|c| match c {
            std::path::Component::Normal(part) => Some(part.to_os_string()),
            // Root/prefix are absorbed by starting at `rootfs`; `.`/`..` are
            // handled below.
            std::path::Component::ParentDir => Some(std::ffi::OsString::from("..")),
            _ => None,
        })
        .rev()
        .collect();

    let mut hops = 0usize;
    while let Some(part) = pending.pop() {
        if part == ".." {
            // Never let `..` escape above the rootfs.
            if current != rootfs {
                current.pop();
            }
            continue;
        }
        let candidate = current.join(&part);
        match std::fs::symlink_metadata(&candidate) {
            Ok(meta) if meta.file_type().is_symlink() => {
                hops += 1;
                if hops > MAX_HOPS {
                    // Give up untangling; return best-effort so the caller's
                    // existence check reports a clean error.
                    return candidate;
                }
                match std::fs::read_link(&candidate) {
                    Ok(target) => {
                        if target.is_absolute() {
                            // Re-root the absolute target onto the rootfs and
                            // re-process its components.
                            current = rootfs.to_path_buf();
                        }
                        // Push target components back onto the stack (relative
                        // ones continue from `current`, i.e. the link's dir).
                        for comp in target
                            .components()
                            .filter_map(|c| match c {
                                std::path::Component::Normal(p) => Some(p.to_os_string()),
                                std::path::Component::ParentDir => {
                                    Some(std::ffi::OsString::from(".."))
                                }
                                _ => None,
                            })
                            .rev()
                        {
                            pending.push(comp);
                        }
                    }
                    Err(_) => return candidate,
                }
            }
            _ => {
                // Regular file/dir, or nonexistent: advance and let the caller
                // decide.
                current = candidate;
            }
        }
    }
    current
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The merge role for this libtest executable, which
    /// [`overlay_role_command`] re-executes under `podman unshare`: a
    /// named layer applies, and a rootfs alone clears. Run as an
    /// ordinary case it does nothing, because nothing named a rootfs,
    /// so it isn't coverage of anything; the integration cases drive
    /// the merge through the real binary.
    #[test]
    fn apply_overlay_layer_entry() {
        let Some(rootfs) = std::env::var_os(TEST_ROOTFS) else {
            return;
        };
        match std::env::var_os(TEST_LAYER) {
            Some(layer) => apply_overlay_layer_here(Path::new(&layer), Path::new(&rootfs))
                .expect("apply the overlay layer"),
            None => clear_rootfs_here(Path::new(&rootfs)).expect("clear the unready rootfs"),
        }
    }

    #[test]
    fn cache_key_is_filesystem_safe_and_stable() {
        let a = rootfs_cache_dir("docker.io/library/busybox@sha256:abc123").unwrap();
        let b = rootfs_cache_dir("docker.io/library/busybox@sha256:abc123").unwrap();
        assert_eq!(a, b, "same reference must map to the same cache dir");
        let comp = a.file_name().unwrap().to_string_lossy();
        assert!(
            comp.len() == 64 && comp.chars().all(|c| c.is_ascii_hexdigit()),
            "cache key component must be a SHA-256 hex digest, got {comp}"
        );
    }

    #[test]
    fn canonical_ref_keeps_image_ids_unchanged() {
        let id = "aaef90e065235eb0b2d9938be85d1b81add2902cf89affe2cdfa19be33476ac0";
        assert_eq!(canonical_image_ref(id), id);
        assert_eq!(canonical_image_ref(&format!("sha256:{id}")), id);
    }

    #[test]
    fn canonical_ref_falls_back_for_unresolvable_references() {
        // It reaches podman: keep podman's storage in this test's own folder.
        let isolated_home = tempfile::tempdir().expect("an isolated cache root and podman home");
        let _isolated = crate::app::image_source::test_seam::cache_root_at(isolated_home.path());
        // No store holds this reference, so resolution cannot succeed and the
        // buildah pull-on-first-use spelling must survive unchanged.
        assert_eq!(
            canonical_image_ref("example.invalid/no-such-image:nope"),
            "example.invalid/no-such-image:nope"
        );
    }

    /// The `/dev` bind targets and `/dev/pts` must be created by the
    /// materializer, because the image root is remounted read-only before the
    /// binds are applied and a bind mount cannot create its own target. A node
    /// added to `DEV_BIND_TARGETS` without a matching target is a mount failure
    /// at run time, not a compile error, so pin the relationship here.
    #[test]
    fn every_dev_bind_target_is_created_by_the_materializer() {
        assert!(
            REQUIRED_DIRS.contains(&"dev"),
            "the /dev directory itself must be created"
        );
        assert!(
            REQUIRED_DIRS.contains(&"dev/pts"),
            "the devpts mount point must be created"
        );
        for node in DEV_BIND_TARGETS {
            assert!(
                !node.contains('/'),
                "{node} must be a bare basename under /dev; a nested target would \
                 need its parent directory created too"
            );
            assert!(
                Path::new("/dev").join(node).exists(),
                "/dev/{node} does not exist on this host, so binding it would fail"
            );
        }
    }

    /// The host entropy devices may be bound in, but only because Detcore
    /// virtualizes reads on them by path. Anything else host-coupled must stay
    /// out: `/dev/tty` is the caller's controlling terminal, and `/dev/shm` is
    /// writable cross-process shared state.
    #[test]
    fn minimal_dev_excludes_host_coupled_nodes() {
        for excluded in ["tty", "shm", "console", "kvm", "fuse"] {
            assert!(
                !DEV_BIND_TARGETS.contains(&excluded),
                "/dev/{excluded} is host-coupled and must not be bound into an image guest"
            );
        }
        // These two are present ONLY because detcore/src/syscalls/files.rs
        // recognizes the random devices by device number (character 1:8 and
        // 1:9) and serves their reads from the deterministic PRNG on every
        // backend. A bind keeps the device number, so the bound nodes are
        // recognized as well. If that recognition is ever removed, this bind
        // starts leaking host entropy and must be revisited.
        assert!(DEV_BIND_TARGETS.contains(&"random"));
        assert!(DEV_BIND_TARGETS.contains(&"urandom"));
    }

    /// `/dev/ptmx` must point at the per-container devpts instance, never at a
    /// host node: allocating out of the host's devpts would leak host-global pty
    /// numbers into the guest.
    #[test]
    fn ptmx_resolves_into_the_container_devpts_instance() {
        let ptmx = DEV_SYMLINKS
            .iter()
            .find(|(link, _)| *link == "ptmx")
            .expect("a /dev/ptmx symlink must be created");
        assert_eq!(ptmx.1, "pts/ptmx", "ptmx must be instance-relative");
        assert!(
            !ptmx.1.starts_with('/'),
            "an absolute ptmx target would resolve outside the devpts instance"
        );
        assert!(
            !DEV_BIND_TARGETS.contains(&"ptmx"),
            "ptmx must come from the container's own devpts, not a host bind"
        );
    }

    /// Bumping the layout must change the cache key, or a tree materialized by
    /// an older Hermit is silently reused without the new `/dev` targets.
    #[test]
    fn layout_version_participates_in_the_cache_key() {
        let reference = "docker.io/library/busybox:latest";
        let current = rootfs_cache_dir(reference).unwrap();

        let mut keyed = Vec::from(reference.as_bytes());
        keyed.push(0);
        keyed.extend_from_slice(b"some-other-layout");
        let other = Digest::new(&keyed).to_string();
        assert_ne!(
            current.file_name().unwrap().to_string_lossy(),
            other,
            "a different layout version must produce a different cache dir"
        );

        // ...and the un-versioned key (what pre-/dev Hermit computed) must not
        // collide with the current one, which is the whole point of the bump.
        let unversioned = Digest::new(reference.as_bytes()).to_string();
        assert_ne!(
            current.file_name().unwrap().to_string_lossy(),
            unversioned,
            "the versioned key must differ from the historical un-versioned key"
        );
    }

    #[test]
    fn distinct_references_get_distinct_cache_dirs() {
        let a = rootfs_cache_dir("busybox@sha256:aaaa").unwrap();
        let b = rootfs_cache_dir("busybox@sha256:bbbb").unwrap();
        assert_ne!(a, b);

        // These collided under the old punctuation-to-underscore sanitizer.
        let slash = rootfs_cache_dir("registry.example/a/b:latest").unwrap();
        let colon = rootfs_cache_dir("registry.example/a:b/latest").unwrap();
        assert_ne!(slash, colon);
    }

    #[test]
    fn parse_env_splits_key_value_and_skips_blanks() {
        let parsed = parse_env("USER=root\n\nPATH=/a:/b\r\nNOEQUALS\n");
        assert_eq!(
            parsed,
            vec![
                ("USER".to_string(), "root".to_string()),
                ("PATH".to_string(), "/a:/b".to_string()),
                // A line with no '=' is skipped, not panicked on.
            ]
        );
    }

    #[test]
    fn parse_workdir_treats_root_and_blank_as_none() {
        assert_eq!(parse_workdir(""), None);
        assert_eq!(parse_workdir("  \n"), None);
        assert_eq!(parse_workdir("/"), None);
        assert_eq!(parse_workdir("/srv/app\n"), Some("/srv/app".to_string()));
    }

    #[test]
    fn config_location_with_empty_env_still_preserves_workdir() {
        let tmp = tempfile::TempDir::new().unwrap();
        let env = tmp.path().join("env");
        let workdir = tmp.path().join("workdir");
        std::fs::write(&env, "").unwrap();
        std::fs::write(&workdir, "/srv/app\n").unwrap();

        let config = read_image_config_files(&env, &workdir).unwrap().unwrap();
        assert!(config.env.is_empty());
        assert_eq!(config.workdir.as_deref(), Some("/srv/app"));
    }

    // The chroot-aware resolver must follow an *absolute* symlink target as if
    // it were rooted at the rootfs (the nixos/nix `/bin/sh -> /nix/store/...`
    // case), never against the host `/`.
    #[test]
    fn resolve_in_rootfs_reroots_absolute_symlink_targets() {
        let tmp = tempfile::TempDir::new().unwrap();
        let rootfs = tmp.path();
        // Build: /store/bash (real file), /bin/sh -> /store/bash (absolute).
        std::fs::create_dir_all(rootfs.join("store")).unwrap();
        std::fs::write(rootfs.join("store/bash"), b"#!/bin/true\n").unwrap();
        std::fs::create_dir_all(rootfs.join("bin")).unwrap();
        std::os::unix::fs::symlink("/store/bash", rootfs.join("bin/sh")).unwrap();

        let resolved = resolve_in_rootfs(rootfs, Path::new("/bin/sh"));
        assert_eq!(
            resolved,
            rootfs.join("store/bash"),
            "absolute symlink target must be re-rooted onto the rootfs"
        );
        assert!(resolved.exists(), "resolved target should exist on host");
    }

    // A relative symlink stays relative to the link's own directory, and `..`
    // must never escape above the rootfs.
    #[test]
    fn resolve_in_rootfs_handles_relative_symlinks_and_bounded_parent() {
        let tmp = tempfile::TempDir::new().unwrap();
        let rootfs = tmp.path();
        std::fs::create_dir_all(rootfs.join("usr/bin")).unwrap();
        std::fs::write(rootfs.join("usr/bin/coreutils"), b"x").unwrap();
        // /bin/ls -> ../usr/bin/coreutils (relative).
        std::fs::create_dir_all(rootfs.join("bin")).unwrap();
        std::os::unix::fs::symlink("../usr/bin/coreutils", rootfs.join("bin/ls")).unwrap();
        assert_eq!(
            resolve_in_rootfs(rootfs, Path::new("/bin/ls")),
            rootfs.join("usr/bin/coreutils")
        );

        // Excess leading `..` cannot climb above the rootfs.
        assert_eq!(
            resolve_in_rootfs(rootfs, Path::new("/../../../store")),
            rootfs.join("store")
        );
    }

    fn resolved_fixture() -> crate::app::podman_store::ResolvedImage {
        crate::app::podman_store::ResolvedImage {
            reference: "docker.io/library/debian:trixie-slim".to_string(),
            id: "a".repeat(64),
            digest: Some(format!("sha256:{}", "b".repeat(64))),
            repo_digests: vec![format!(
                "docker.io/library/debian@sha256:{}",
                "c".repeat(64)
            )],
        }
    }

    #[test]
    fn image_from_resolved_cross_checks_pins() {
        let resolved = resolved_fixture();
        // A multi-arch pin names the repo/index digest, while `digest`
        // names the selected platform manifest; both are accepted only
        // when the store resolution itself records that relationship.
        let by_repo = format!("docker.io/library/debian@sha256:{}", "c".repeat(64));
        assert!(image_from_resolved(&by_repo, &resolved).is_ok());
        let by_manifest = format!("docker.io/library/debian@sha256:{}", "b".repeat(64));
        assert!(image_from_resolved(&by_manifest, &resolved).is_ok());
        let by_id = "a".repeat(64);
        assert!(image_from_resolved(&by_id, &resolved).is_ok());
        let mismatch = format!("docker.io/library/debian@sha256:{}", "d".repeat(64));
        let err = image_from_resolved(&mismatch, &resolved).unwrap_err();
        assert!(
            format!("{err:#}").contains("pins sha256:"),
            "mismatched pin must refuse by name: {err:#}"
        );
    }

    #[test]
    fn materialized_identity_must_match_manifest_identity() {
        let expected = crate::app::manifest::Image {
            source: crate::app::manifest::ImageSource::PodmanStore,
            reference: Some("docker.io/library/debian:trixie-slim".to_string()),
            identity: "a".repeat(64),
            manifest_digest: Some(format!("sha256:{}", "b".repeat(64))),
            image_id: Some("a".repeat(64)),
        };
        let mut same = expected.clone();
        same.reference = Some("a".repeat(64));
        ensure_materialized_identity_matches("debian", Some(&expected), Some(&same)).unwrap();
        let mut different = same.clone();
        different.identity = "d".repeat(64);
        different.image_id = Some("d".repeat(64));
        assert!(
            ensure_materialized_identity_matches("debian", Some(&expected), Some(&different))
                .is_err()
        );
        assert!(ensure_materialized_identity_matches("debian", Some(&expected), None).is_err());
        ensure_materialized_identity_matches("debian", None, None).unwrap();
    }

    #[test]
    fn resolved_identity_refuses_bare_relative_and_unresolved_store_refs() {
        // It reaches podman: keep podman's storage in this test's own folder.
        let isolated_home = tempfile::tempdir().expect("an isolated cache root and podman home");
        let _isolated = crate::app::image_source::test_seam::cache_root_at(isolated_home.path());
        let bare = resolved_image_identity("oci-dir:my-image").unwrap_err();
        assert!(format!("{bare:#}").contains("./my-image"), "{bare:#}");
        let missing = resolved_image_identity("localhost.invalid/muse-prov/missing:1").unwrap_err();
        assert!(
            format!("{missing:#}").contains("No local image matches")
                || format!("{missing:#}").contains("no local podman store"),
            "{missing:#}"
        );
    }

    #[test]
    fn pinned_sha256_accepts_only_complete_hex_digests() {
        let digest = "a".repeat(64);
        assert_eq!(
            pinned_sha256(&format!("docker.io/library/debian@sha256:{digest}")),
            Some(digest.clone())
        );
        assert_eq!(
            pinned_sha256(&format!("sha256:{digest}")),
            Some(digest.clone())
        );
        assert_eq!(pinned_sha256(&digest), Some(digest));
        assert_eq!(pinned_sha256("docker.io/library/debian:trixie-slim"), None);
        assert_eq!(
            pinned_sha256("docker.io/library/debian@sha256:not-hex"),
            None
        );
        assert_eq!(pinned_sha256("docker.io/library/debian@sha512:abcd"), None);
    }

    /// L1: a store reference spelled exactly like a local identity must
    /// not alias the local cache key.
    #[test]
    fn local_cache_key_is_domain_separated_from_store_refs() {
        let identity =
            "oci-dir@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let local = local_rootfs_cache_dir(identity, RootfsVariant::Plain).unwrap();
        let store = rootfs_cache_dir(identity).unwrap();
        assert_ne!(
            local, store,
            "raw store reference must not alias the local cache key"
        );
        let other_local = local_rootfs_cache_dir(
            "docker-archive@sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            RootfsVariant::Plain,
        )
        .unwrap();
        assert_ne!(local, other_local);
    }

    /// L1: prune treats a cache whose marker names a local identity as
    /// live, and only those.
    #[test]
    fn local_live_keys_come_from_marker_content() {
        let tmp = tempfile::TempDir::new().unwrap();
        let base = tmp.path();
        for (name, marker) in [
            ("localkey", Some("oci-dir@sha256:abc")),
            ("dockerkey", Some("docker-archive@sha256:def")),
            ("storekey", Some("docker.io/library/busybox:latest")),
            ("nomarker", None),
        ] {
            let dir = base.join(name);
            std::fs::create_dir_all(&dir).unwrap();
            if let Some(marker) = marker {
                std::fs::write(ready_marker(&dir), marker).unwrap();
            }
        }
        let live = local_live_keys_in(base);
        assert!(live.contains("localkey"), "{live:?}");
        assert!(live.contains("dockerkey"), "{live:?}");
        assert!(!live.contains("storekey"), "{live:?}");
        assert!(!live.contains("nomarker"), "{live:?}");
    }

    fn finish_fixture(tmp: &Path) -> (PathBuf, PathBuf, crate::app::podman_store::ImageRunConfig) {
        let cache = tmp.join("cache");
        let rootfs = tmp.join("rootfs");
        std::fs::create_dir_all(&cache).unwrap();
        std::fs::create_dir_all(&rootfs).unwrap();
        let config = crate::app::podman_store::ImageRunConfig {
            env: vec![("TEST_ENV".to_string(), "from-image".to_string())],
            ..Default::default()
        };
        (cache, rootfs, config)
    }

    /// H3: a symlinked `etc` must be refused before the hostname write can
    /// follow it to a host directory.
    #[test]
    fn finish_refuses_symlinked_etc_without_touching_host() {
        let tmp = tempfile::TempDir::new().unwrap();
        let (cache, rootfs, config) = finish_fixture(tmp.path());
        let outside = tmp.path().join("outside-etc");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("sentinel"), b"host").unwrap();
        std::os::unix::fs::symlink(&outside, rootfs.join("etc")).unwrap();
        let err =
            finish_materialized_rootfs(&cache, &rootfs, &config, RootfsVariant::Plain).unwrap_err();
        assert!(
            format!("{err:#}").contains("symlink"),
            "refusal must name the symlink: {err:#}"
        );
        assert!(
            !outside.join("hostname").exists(),
            "hostname must not be written through the etc symlink"
        );
        assert_eq!(std::fs::read(outside.join("sentinel")).unwrap(), b"host");
    }

    /// H3: a symlinked `dev` must be refused before device placeholder
    /// writes can land in a host directory.
    #[test]
    fn finish_refuses_symlinked_dev_without_touching_host() {
        let tmp = tempfile::TempDir::new().unwrap();
        let (cache, rootfs, config) = finish_fixture(tmp.path());
        let outside = tmp.path().join("outside-dev");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("null"), b"host-null").unwrap();
        std::os::unix::fs::symlink(&outside, rootfs.join("dev")).unwrap();
        let err =
            finish_materialized_rootfs(&cache, &rootfs, &config, RootfsVariant::Plain).unwrap_err();
        assert!(format!("{err:#}").contains("symlink"), "{err:#}");
        assert_eq!(
            std::fs::read(outside.join("null")).unwrap(),
            b"host-null",
            "device placeholders must not be written through the dev symlink"
        );
    }

    /// H3: a symlinked in-root config file is replaced itself; its host
    /// target keeps its bytes.
    #[test]
    fn finish_replaces_symlinked_in_root_config_without_touching_host() {
        let tmp = tempfile::TempDir::new().unwrap();
        let (cache, rootfs, config) = finish_fixture(tmp.path());
        let sentinel = tmp.path().join("host-env");
        std::fs::write(&sentinel, b"host-secret").unwrap();
        std::os::unix::fs::symlink(&sentinel, rootfs.join(ENV_BASENAME)).unwrap();
        std::os::unix::fs::symlink(&sentinel, rootfs.join(CMD_BASENAME)).unwrap();
        finish_materialized_rootfs(&cache, &rootfs, &config, RootfsVariant::Plain).unwrap();
        assert_eq!(
            std::fs::read(&sentinel).unwrap(),
            b"host-secret",
            "in-root config writes must not follow planted symlinks"
        );
        for name in [ENV_BASENAME, CMD_BASENAME] {
            let path = rootfs.join(name);
            assert!(
                path.is_file() && !path.is_symlink(),
                "{name} must be a regular file Hermit wrote"
            );
        }
        assert!(
            String::from_utf8(std::fs::read(rootfs.join(ENV_BASENAME)).unwrap())
                .unwrap()
                .contains("TEST_ENV=from-image")
        );
    }

    /// H3 regression keep-green: a legitimate plain tree finishes exactly
    /// as before.
    #[test]
    fn finish_on_plain_tree_creates_expected_entries() {
        let tmp = tempfile::TempDir::new().unwrap();
        let (cache, rootfs, config) = finish_fixture(tmp.path());
        finish_materialized_rootfs(&cache, &rootfs, &config, RootfsVariant::Plain).unwrap();
        for dir in REQUIRED_DIRS {
            assert!(rootfs.join(dir).is_dir(), "{dir}");
        }
        assert_eq!(
            std::fs::read(rootfs.join("etc/hostname")).unwrap(),
            b"hermetic-container.local\n"
        );
        assert!(rootfs.join("dev/null").is_file());
        assert_eq!(
            std::fs::read_link(rootfs.join("dev/ptmx")).unwrap(),
            PathBuf::from("pts/ptmx")
        );
        // The plain tree is the image's: no audit mount point.
        assert!(
            std::fs::symlink_metadata(rootfs.join(OUTBOX_DIR)).is_err(),
            "a plain tree must not gain /{OUTBOX_DIR}"
        );
    }

    /// A store tree's cache key names the overlay merge that built it, so
    /// a tree materialized before the merge honoured whiteouts — one
    /// holding files the image deleted, behind a readiness marker — is
    /// rebuilt rather than reused. A local tree's key is exactly what it
    /// was, since tar layers always honoured whiteouts, and the audited
    /// tree's key differs from the plain one for both.
    #[test]
    fn the_audited_tree_has_its_own_key_and_store_keys_name_the_merge() {
        let key = |fields: &[&str]| {
            let mut keyed = Vec::new();
            for (at, field) in fields.iter().enumerate() {
                if at > 0 {
                    keyed.push(0);
                }
                keyed.extend_from_slice(field.as_bytes());
            }
            Digest::new(&keyed).to_string()
        };
        let reference = "docker.io/library/busybox@sha256:abc123";
        let plain = rootfs_cache_dir_for(reference, RootfsVariant::Plain).unwrap();
        assert_eq!(
            plain.file_name().unwrap().to_str().unwrap(),
            key(&[reference, ROOTFS_LAYOUT_VERSION, STORE_OVERLAY_MERGE])
        );
        assert_ne!(
            plain.file_name().unwrap().to_str().unwrap(),
            key(&[reference, ROOTFS_LAYOUT_VERSION]),
            "a tree built before the merge honoured whiteouts must not be reused"
        );
        assert_eq!(plain, rootfs_cache_dir(reference).unwrap());
        let audited = rootfs_cache_dir_for(reference, RootfsVariant::Audited).unwrap();
        assert_ne!(plain, audited);
        assert_eq!(plain.parent(), audited.parent());
        let identity =
            "oci-dir@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let local = local_rootfs_cache_dir(identity, RootfsVariant::Plain).unwrap();
        let mut keyed = Vec::from(format!("\0hermit-local-image\0{identity}").as_bytes());
        keyed.push(0);
        keyed.extend_from_slice(ROOTFS_LAYOUT_VERSION.as_bytes());
        assert_eq!(
            local.file_name().unwrap().to_str().unwrap(),
            Digest::new(&keyed).to_string(),
            "local trees keep their keys"
        );
        assert_ne!(
            local,
            local_rootfs_cache_dir(identity, RootfsVariant::Audited).unwrap()
        );
    }

    /// An audited tree gains an empty `/outbox` directory, mode 0755, and is
    /// otherwise finished exactly like a plain one.
    #[test]
    fn an_audited_tree_gains_an_empty_outbox() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::TempDir::new().unwrap();
        let (cache, rootfs, config) = finish_fixture(tmp.path());
        finish_materialized_rootfs(&cache, &rootfs, &config, RootfsVariant::Audited).unwrap();
        let outbox = rootfs.join(OUTBOX_DIR);
        let meta = std::fs::symlink_metadata(&outbox).unwrap();
        assert!(meta.is_dir() && !meta.file_type().is_symlink());
        assert_eq!(meta.permissions().mode() & 0o7777, 0o755);
        assert_eq!(std::fs::read_dir(&outbox).unwrap().count(), 0);
        for dir in REQUIRED_DIRS {
            assert!(rootfs.join(dir).is_dir(), "{dir}");
        }
        assert!(rootfs.join("dev/null").is_file());
    }

    /// An image that ships its own `/outbox` keeps it, whatever it is: a
    /// directory with content, a file, a symlink, a dangling symlink. None of
    /// them stops the tree from materializing; `hermit run --audit` decides
    /// whether it can mount there.
    #[test]
    fn an_audited_tree_leaves_the_images_own_outbox_alone() {
        type Plant = fn(&Path);
        let cases: [(&str, Plant); 4] = [
            ("directory with content", |outbox| {
                std::fs::create_dir(outbox).unwrap();
                std::fs::write(outbox.join("kept"), b"image bytes").unwrap();
            }),
            ("file", |outbox| {
                std::fs::write(outbox, b"image file").unwrap()
            }),
            ("symlink", |outbox| {
                std::os::unix::fs::symlink("etc", outbox).unwrap()
            }),
            ("dangling symlink", |outbox| {
                std::os::unix::fs::symlink("/nonexistent", outbox).unwrap()
            }),
        ];
        for (what, plant) in cases {
            let tmp = tempfile::TempDir::new().unwrap();
            let (cache, rootfs, config) = finish_fixture(tmp.path());
            let outbox = rootfs.join(OUTBOX_DIR);
            plant(&outbox);
            let before = std::fs::symlink_metadata(&outbox).unwrap();
            finish_materialized_rootfs(&cache, &rootfs, &config, RootfsVariant::Audited)
                .unwrap_or_else(|e| panic!("{what}: {e:#}"));
            let after = std::fs::symlink_metadata(&outbox).unwrap();
            assert_eq!(before.file_type(), after.file_type(), "{what}");
            match what {
                "directory with content" => {
                    assert_eq!(std::fs::read(outbox.join("kept")).unwrap(), b"image bytes")
                }
                "file" => assert_eq!(std::fs::read(&outbox).unwrap(), b"image file"),
                "symlink" => {
                    assert_eq!(std::fs::read_link(&outbox).unwrap(), PathBuf::from("etc"))
                }
                _ => assert_eq!(
                    std::fs::read_link(&outbox).unwrap(),
                    PathBuf::from("/nonexistent")
                ),
            }
        }
    }

    /// Open the OCI layout at `dir` and materialize it at `cache`, counting
    /// the layer bytes hashed.
    fn materialize_test_layout(
        dir: &Path,
        cache: &Path,
    ) -> (
        Result<MaterializedRootfs, Error>,
        crate::app::image_source::LayerHashCount,
    ) {
        use crate::app::image_source::LocalImageKind;
        let pending = crate::app::image_source::open_local_image(LocalImageKind::OciDir, dir)
            .expect("the test layout's index, manifest and config verify");
        let mut hashed = crate::app::image_source::LayerHashCount::default();
        let result = materialize_local_at(
            LocalImageKind::OciDir,
            pending,
            cache,
            RootfsVariant::Plain,
            &mut hashed,
        );
        (result, hashed)
    }

    /// A cache hit hashes no layer bytes. The second materialization finds
    /// the tree the first made, after the layer blobs were removed, so it
    /// cannot have read them: the manifest digest, which the cache key is,
    /// pins every layer.
    #[test]
    fn an_oci_cache_hit_hashes_no_layer_bytes() {
        use crate::app::image_source::LayerHashCount;
        use crate::app::image_source::TestOciFault;
        use crate::app::image_source::TestOciLayer;
        let tmp = tempfile::TempDir::new().unwrap();
        let image = tmp.path().join("image");
        let layout = crate::app::image_source::write_test_oci_layout(
            &image,
            &[TestOciLayer {
                tar: crate::app::image_source::test_tar(&[("hello.txt", b"hi")]),
                gzip: true,
            }],
            TestOciFault::None,
        );
        let cache = tmp.path().join("oci-rootfs").join("key");

        let (built, first) = materialize_test_layout(&image, &cache);
        let built = built.expect("the first materialization misses and builds the tree");
        assert_eq!(first.stored, layout.stored_bytes);

        for blob in &layout.blobs {
            std::fs::remove_file(blob).unwrap();
        }
        let (reused, second) = materialize_test_layout(&image, &cache);
        let reused = reused.expect("a ready tree is reused without the layer blobs");
        assert_eq!(second, LayerHashCount::default());
        assert_eq!(reused.path, built.path);
        assert_eq!(reused.identity, built.identity);
        assert_eq!(std::fs::read(reused.path.join("hello.txt")).unwrap(), b"hi");
    }

    /// A miss hashes each stored byte once and each decompressed byte once:
    /// a gzipped layer's blob and its tar, and an uncompressed layer's blob,
    /// which is its tar and so needs one digest for both.
    #[test]
    fn an_oci_cache_miss_hashes_each_stored_and_decompressed_byte_once() {
        use crate::app::image_source::LayerHashCount;
        use crate::app::image_source::TestOciFault;
        use crate::app::image_source::TestOciLayer;
        let tmp = tempfile::TempDir::new().unwrap();
        let image = tmp.path().join("image");
        let layout = crate::app::image_source::write_test_oci_layout(
            &image,
            &[
                TestOciLayer {
                    tar: crate::app::image_source::test_tar(&[("gz.txt", &[7u8; 50_000])]),
                    gzip: true,
                },
                TestOciLayer {
                    tar: crate::app::image_source::test_tar(&[("plain.txt", b"plain")]),
                    gzip: false,
                },
            ],
            TestOciFault::None,
        );
        let cache = tmp.path().join("oci-rootfs").join("key");
        let (built, hashed) = materialize_test_layout(&image, &cache);
        let built = built.expect("a whole layout materializes");
        assert_eq!(
            hashed,
            LayerHashCount {
                stored: layout.stored_bytes,
                decompressed: layout.gzip_tar_bytes,
            }
        );
        assert_eq!(
            std::fs::read(built.path.join("gz.txt")).unwrap(),
            [7u8; 50_000]
        );
        assert_eq!(
            std::fs::read(built.path.join("plain.txt")).unwrap(),
            b"plain"
        );
        assert!(ready_marker(&cache).exists());
    }

    /// A layer whose blob digest, declared size or diff_id is wrong is
    /// refused by name, and leaves no ready tree, no tree at all and no
    /// staging directory: not its own, and not the stale staging an
    /// interrupted earlier import left. A live concurrent materializer's
    /// staging is left alone.
    #[test]
    fn an_oci_layer_that_fails_verification_leaves_no_ready_tree_and_no_staging() {
        use crate::app::image_source::TestOciFault;
        use crate::app::image_source::TestOciLayer;
        let cases: [(&str, TestOciFault, &str); 3] = [
            ("blob digest", TestOciFault::None, "digest mismatch"),
            ("size", TestOciFault::Size(1), "size mismatch"),
            ("diff_id", TestOciFault::DiffId(0), "diff_id mismatch"),
        ];
        for (what, fault, expected) in cases {
            let tmp = tempfile::TempDir::new().unwrap();
            let image = tmp.path().join("image");
            let layout = crate::app::image_source::write_test_oci_layout(
                &image,
                &[
                    TestOciLayer {
                        tar: crate::app::image_source::test_tar(&[("a.txt", b"a")]),
                        gzip: true,
                    },
                    TestOciLayer {
                        tar: crate::app::image_source::test_tar(&[("b.txt", b"b")]),
                        gzip: false,
                    },
                ],
                fault,
            );
            if what == "blob digest" {
                // Same length, different bytes: only the digest can tell.
                let mut bytes = std::fs::read(&layout.blobs[1]).unwrap();
                bytes[0] ^= 0xff;
                std::fs::write(&layout.blobs[1], bytes).unwrap();
            }
            let base = tmp.path().join("oci-rootfs");
            let cache = base.join("key");
            // An interrupted earlier import whose process is gone (no pid is
            // 4294967295) left staging; a live concurrent materializer (pid 1
            // exists) has its own.
            let stale = base.join("key.staging-4294967295");
            let live = base.join("key.staging-1");
            for dir in [&stale, &live] {
                std::fs::create_dir_all(dir.join("rootfs")).unwrap();
                std::fs::write(dir.join("rootfs").join("partial"), b"x").unwrap();
            }
            let (result, _) = materialize_test_layout(&image, &cache);
            let err = match result {
                Ok(_) => panic!("{what}: a faulty layer must be refused"),
                Err(err) => format!("{err:#}"),
            };
            assert!(err.contains(expected), "{what}: {err}");
            assert!(!ready_marker(&cache).exists(), "{what}: no ready tree");
            assert!(
                std::fs::symlink_metadata(&cache).is_err(),
                "{what}: nothing at the cache path"
            );
            let mut staging: Vec<String> = std::fs::read_dir(&base)
                .map(|entries| {
                    entries
                        .flatten()
                        .map(|entry| entry.file_name().to_string_lossy().into_owned())
                        .filter(|name| name.contains(".staging-"))
                        .collect()
                })
                .unwrap_or_default();
            staging.sort();
            assert_eq!(
                staging,
                ["key.staging-1"],
                "{what}: only the live materializer's staging may remain"
            );
        }
    }
}

/// Controls for the local cache: a materialization publishes a tree only
/// under the cache dir lock, never clears a ready tree another materializer
/// published, keeps an entry whose marker cannot be read, and reuses a ready
/// tree as is; prune plans before it deletes, under the same lock.
#[cfg(test)]
mod layer_proof_tests {
    use std::path::Path;

    use super::*;
    use crate::app::image_source::LayerHashCount;
    use crate::app::image_source::LocalImageKind;
    use crate::app::image_source::PendingLocalImage;
    use crate::app::image_source::test_seam;
    use crate::app::image_source::test_support::one_file_layer;
    use crate::app::image_source::test_support::write_oci_dir;

    /// What a materialization left in `base`, the cache entries' parent.
    fn left_in(base: &Path) -> Vec<String> {
        std::fs::read_dir(base)
            .map(|entries| {
                entries
                    .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default()
    }

    /// An oci-dir image of one layer holding `verified`, opened: its index,
    /// manifest and config are verified, and its layer is left for the
    /// materialization to verify.
    fn opened_image(tmp: &Path) -> PendingLocalImage {
        let dir = tmp.join("oci");
        write_oci_dir(
            &dir,
            &one_file_layer("verified", b"the verified layer"),
            serde_json::json!({}),
        );
        crate::app::image_source::open_local_image(LocalImageKind::OciDir, &dir).unwrap()
    }

    /// [`materialize_local_at`] of `pending` at `cache`, as a plain tree.
    fn materialize(pending: PendingLocalImage, cache: &Path) -> Result<MaterializedRootfs, Error> {
        materialize_local_at(
            LocalImageKind::OciDir,
            pending,
            cache,
            RootfsVariant::Plain,
            &mut LayerHashCount::default(),
        )
    }

    /// A cache entry at `cache` holding a tree with `stale` in it, under the
    /// readiness marker `marker`, or under none.
    fn cached_entry(cache: &Path, marker: Option<&str>) {
        std::fs::create_dir_all(cache.join("rootfs")).unwrap();
        std::fs::write(cache.join("rootfs").join("stale"), b"an older tree").unwrap();
        if let Some(marker) = marker {
            std::fs::write(ready_marker(cache), marker).unwrap();
        }
    }

    /// Control (d), by name: a file put in the copy's place between its two
    /// passes is never applied; the second pass reads the copy it opened.
    #[test]
    fn a_copy_replaced_between_its_passes_is_not_what_is_applied() {
        let tmp = tempfile::TempDir::new().unwrap();
        let pending = opened_image(tmp.path());
        let _hook = test_seam::between_passes_hook(|copy: &Path| {
            let replacement = copy.with_extension("replacement");
            std::fs::write(
                &replacement,
                one_file_layer("swapped", b"not the verified layer"),
            )
            .unwrap();
            std::fs::rename(&replacement, copy).unwrap();
        });
        let base = tmp.path().join("cache");
        let materialized = materialize(pending, &base.join("entry")).unwrap();
        assert_eq!(
            std::fs::read(materialized.path.join("verified")).unwrap(),
            b"the verified layer"
        );
        assert!(
            !materialized.path.join("swapped").exists(),
            "the file put in the copy's place was applied"
        );
    }

    /// A stand-in for a concurrent materializer of `identity`, acting at the
    /// point between a negative check of a final cache entry and its
    /// clearing. It publishes as every publisher does: holding the lock on
    /// `cache_dir` (tried here without waiting), it re-checks the entry and,
    /// finding it not ready, clears it and renames its ready `tree` into
    /// place. It records whether it found the lock held, and so published
    /// nothing, or published.
    struct StandIn {
        found_held: std::rc::Rc<std::cell::Cell<bool>>,
        published: std::rc::Rc<std::cell::Cell<bool>>,
        _hook: test_seam::Guard,
    }

    fn stand_in(cache_dir: &Path, tree: &Path, identity: &str) -> StandIn {
        use std::os::fd::AsRawFd;
        let found_held = std::rc::Rc::new(std::cell::Cell::new(false));
        let published = std::rc::Rc::new(std::cell::Cell::new(false));
        let (held, meanwhile) = (found_held.clone(), published.clone());
        let (cache_dir, tree, identity) = (
            cache_dir.to_path_buf(),
            tree.to_path_buf(),
            identity.to_string(),
        );
        let hook = test_seam::before_clear_hook(move |entry: &Path| {
            let dir = std::fs::File::open(&cache_dir).unwrap();
            // SAFETY: the descriptor is open for the duration of the call.
            if unsafe { libc::flock(dir.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
                let err = std::io::Error::last_os_error();
                assert_eq!(err.raw_os_error(), Some(libc::EWOULDBLOCK), "{err}");
                held.set(true);
                return;
            }
            if local_tree_ready(entry, &identity) {
                return;
            }
            remove_tree(entry);
            std::fs::rename(&tree, entry).unwrap();
            meanwhile.set(true);
        });
        StandIn {
            found_held,
            published,
            _hook: hook,
        }
    }

    /// A completed, ready tree for `identity` at `tree`, as a concurrent
    /// materializer's staging holds it just before its rename; returns its
    /// inode.
    fn ready_tree(tree: &Path, identity: &str) -> u64 {
        use std::os::unix::fs::MetadataExt;
        std::fs::create_dir_all(tree.join("rootfs")).unwrap();
        std::fs::write(tree.join("rootfs").join("verified"), b"the verified layer").unwrap();
        std::fs::write(ready_marker(tree), identity).unwrap();
        std::fs::metadata(tree).unwrap().ino()
    }

    /// The inode of the entry at `path`, if there is one.
    fn inode_at(path: &Path) -> Option<u64> {
        use std::os::unix::fs::MetadataExt;
        std::fs::metadata(path).map(|meta| meta.ino()).ok()
    }

    /// Control (b): a concurrent materializer of the same image that
    /// publishes its ready tree after this publish's readiness check found
    /// the entry not ready is never deleted by this publish's clear. Where
    /// nothing holds the cache dir lock across that point, the stand-in
    /// publishes there and the clear deletes its tree. Where the publish
    /// holds it, the stand-in finds it held and publishes nothing; it would
    /// take the lock afterwards and find a ready tree.
    #[test]
    fn a_ready_tree_published_after_the_readiness_check_is_never_cleared() {
        let tmp = tempfile::TempDir::new().unwrap();
        let pending = opened_image(tmp.path());
        let identity = pending.identity();
        let base = tmp.path().join("cache");
        let cache = base.join("entry");
        // An incomplete leftover (no marker), so the publish's readiness
        // check is negative.
        cached_entry(&cache, None);
        let winner = tmp.path().join("winner");
        let winner_inode = ready_tree(&winner, &identity);
        let other = stand_in(&base, &winner, &identity);
        let materialized = materialize(pending, &cache).unwrap();
        if other.published.get() {
            assert_eq!(
                inode_at(&cache),
                Some(winner_inode),
                "the concurrent winner was deleted by the clear"
            );
        }
        assert!(
            other.found_held.get(),
            "the publish did not hold the cache dir lock between its check and its clear"
        );
        assert!(winner.exists(), "the stand-in's tree was taken");
        assert!(local_tree_ready(&cache, &identity));
        assert!(!materialized.path.join("stale").exists());
        assert_eq!(
            std::fs::read(materialized.path.join("verified")).unwrap(),
            b"the verified layer"
        );
    }

    /// Control (b), prune: a ready tree published into an entry after prune
    /// judged it unreferenced (it has no marker) is never removed by that
    /// prune. Where prune does not hold the cache dir lock between its
    /// judgement and its removal, the stand-in publishes there and prune
    /// removes the ready tree. Where it does, the stand-in finds it held and
    /// publishes nothing, and prune removes the leftover entry.
    #[test]
    fn prune_never_removes_a_ready_tree_published_after_its_judgement() {
        let tmp = tempfile::TempDir::new().unwrap();
        let base = tmp.path().join("cache");
        let entry = base.join("entry");
        let identity = "oci-dir@sha256:abc";
        cached_entry(&entry, None);
        let winner = tmp.path().join("winner");
        let winner_inode = ready_tree(&winner, identity);
        let other = stand_in(&base, &winner, identity);
        let (removed, _) = prune_cache_dir(&base, &[], |path| {
            remove_tree(path);
            Ok(())
        })
        .unwrap();
        if other.published.get() {
            assert_eq!(
                inode_at(&entry),
                Some(winner_inode),
                "prune removed a ready tree published after it judged the entry unreferenced"
            );
        }
        assert!(
            other.found_held.get(),
            "prune did not hold the cache dir lock between its judgement and its removal"
        );
        assert_eq!(removed, 1);
        assert!(!entry.exists(), "the leftover entry was not pruned");
        assert!(winner.exists(), "the stand-in's tree was taken");
    }

    /// Control (1), the layout: the prune of a released Hermit walks
    /// `hermit/oci-rootfs` under the cache root (as released code builds it),
    /// takes no lock, skips staging, and keeps only entries whose marker
    /// begins with a local identity. Local trees of this Hermit live in
    /// their own directory, so that prune, run exactly so over a temp dir
    /// laid out as the real cache is, never sees them, in either variant.
    #[test]
    fn a_released_prune_never_reaches_a_local_tree() {
        let identity =
            "oci-dir@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let root_real = hermit_cache_root();
        let walked_real = root_real.join("oci-rootfs");
        let tmp = tempfile::TempDir::new().unwrap();
        let walked = tmp
            .path()
            .join(walked_real.strip_prefix(&root_real).unwrap());
        std::fs::create_dir_all(&walked).unwrap();
        let mut local = Vec::new();
        for variant in [RootfsVariant::Plain, RootfsVariant::Audited] {
            let real = local_rootfs_cache_dir(identity, variant).unwrap();
            assert!(
                !real.starts_with(&walked_real),
                "a local tree's entry {} is under the directory a released prune walks",
                real.display()
            );
            let entry = tmp.path().join(real.strip_prefix(&root_real).unwrap());
            cached_entry(&entry, Some(identity));
            local.push(entry);
        }
        // The released prune, over the directory it walks.
        for entry in std::fs::read_dir(&walked).unwrap() {
            let path = entry.unwrap().path();
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            let marker = std::fs::read_to_string(ready_marker(&path)).unwrap_or_default();
            if marker.starts_with("oci-dir@sha256:")
                || marker.starts_with("docker-archive@sha256:")
                || name.contains(".staging-")
            {
                continue;
            }
            remove_tree(&path);
        }
        for entry in &local {
            assert!(
                local_tree_ready(entry, identity),
                "a released prune removed the local tree {}",
                entry.display()
            );
        }
    }

    /// Control (2), prune: an entry whose readiness marker exists but cannot
    /// be read is kept. The marker here is a directory, so reading it fails
    /// for every user, root included.
    #[test]
    fn prune_keeps_an_entry_whose_marker_cannot_be_read() {
        let tmp = tempfile::TempDir::new().unwrap();
        let base = tmp.path().join("cache");
        let entry = base.join("entry");
        std::fs::create_dir_all(entry.join("rootfs")).unwrap();
        std::fs::create_dir_all(ready_marker(&entry)).unwrap();
        let (removed, _) = prune_cache_dir(&base, &[], |path| {
            remove_tree(path);
            Ok(())
        })
        .unwrap();
        assert!(
            entry.join("rootfs").is_dir(),
            "prune removed an entry whose marker could not be read"
        );
        assert_eq!(removed, 0);
    }

    /// Control (2), publish: a publish that finds, at the final location, an
    /// entry whose readiness marker exists but cannot be read keeps that
    /// entry and refuses, naming it, rather than clearing and replacing it.
    #[test]
    fn a_publish_keeps_an_entry_whose_marker_cannot_be_read() {
        let tmp = tempfile::TempDir::new().unwrap();
        let pending = opened_image(tmp.path());
        let base = tmp.path().join("cache");
        let cache = base.join("entry");
        std::fs::create_dir_all(cache.join("rootfs")).unwrap();
        std::fs::write(cache.join("rootfs").join("stale"), b"an older tree").unwrap();
        std::fs::create_dir_all(ready_marker(&cache)).unwrap();
        let err = materialize(pending, &cache)
            .err()
            .expect("a publish replaced an entry whose marker could not be read");
        assert!(
            cache.join("rootfs").join("stale").exists(),
            "the entry whose marker could not be read was cleared"
        );
        let msg = format!("{err:#}");
        assert!(msg.contains("Cannot read the readiness marker"), "{msg}");
        assert!(msg.contains(&cache.display().to_string()), "{msg}");
        assert_eq!(left_in(&base), vec!["entry".to_string()]);
    }

    /// Control (hold 1): this Hermit never deletes in the legacy directory,
    /// `hermit/oci-rootfs`, where earlier Hermits keep their trees. Trees of
    /// every kind there (a store image's, a local image's under its identity
    /// marker, and a stray entry) survive this Hermit's prune of each
    /// directory it prunes: the store trees' (the parent of
    /// `rootfs_cache_dir("probe")`) and the local trees'. The directories are
    /// laid out under a temp dir exactly as the real cache is.
    #[test]
    fn prune_never_deletes_in_the_legacy_directory() {
        let identity =
            "oci-dir@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let root_real = hermit_cache_root();
        let tmp = tempfile::TempDir::new().unwrap();
        let at = |real: &Path| tmp.path().join(real.strip_prefix(&root_real).unwrap());
        let legacy = tmp.path().join("oci-rootfs");
        let earlier = [
            ("store", Some("an earlier Hermit's store tree")),
            ("legacylocal", Some(identity)),
            ("stray", None),
        ];
        for (name, marker) in earlier {
            cached_entry(&legacy.join(name), marker);
        }
        let store_dir = at(rootfs_cache_dir("probe").unwrap().parent().unwrap());
        let local_dir = at(local_rootfs_cache_dir(identity, RootfsVariant::Plain)
            .unwrap()
            .parent()
            .unwrap());
        for dir in [&store_dir, &local_dir] {
            std::fs::create_dir_all(dir).unwrap();
            prune_cache_dir(dir, &[], |path| {
                remove_tree(path);
                Ok(())
            })
            .unwrap();
        }
        for (name, _) in earlier {
            assert!(
                legacy.join(name).join("rootfs").is_dir(),
                "this Hermit's prune deleted {name} in the legacy directory"
            );
        }
    }

    /// Control (hold 2): a prune whose first directory scan fails removes
    /// nothing and fails. The scan is made to fail through the test seam;
    /// without one complete scan before any removal, the failed first scan
    /// leaves the live set empty and a later scan removes every entry, a
    /// ready local tree included.
    #[test]
    fn prune_removes_nothing_when_its_first_scan_fails() {
        let tmp = tempfile::TempDir::new().unwrap();
        let base = tmp.path().join("cache");
        let entries = [("local", Some("oci-dir@sha256:abc")), ("leftover", None)];
        for (name, marker) in entries {
            cached_entry(&base.join(name), marker);
        }
        let _fail = test_seam::fail_scans(1);
        let pruned = prune_cache_dir(&base, &[], |path| {
            remove_tree(path);
            Ok(())
        });
        for (name, _) in entries {
            assert!(
                base.join(name).join("rootfs").is_dir(),
                "a prune whose first scan failed removed {name}"
            );
        }
        assert!(
            pruned.is_err(),
            "a prune whose first scan failed reported success"
        );
    }

    /// An entry whose marker is the image's identity is reused as is, and its
    /// layers are never read: the opened image is never verified.
    #[test]
    fn a_ready_entry_is_reused() {
        let tmp = tempfile::TempDir::new().unwrap();
        let pending = opened_image(tmp.path());
        let identity = pending.identity();
        let cache = tmp.path().join("cache").join("entry");
        cached_entry(&cache, Some(&identity));
        let mut hashed = LayerHashCount::default();
        let materialized = materialize_local_at(
            LocalImageKind::OciDir,
            pending,
            &cache,
            RootfsVariant::Plain,
            &mut hashed,
        )
        .unwrap();
        assert!(materialized.path.join("stale").exists());
        assert_eq!(hashed, LayerHashCount::default());
    }
}
