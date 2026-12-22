/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Local image inputs for `hermit run --image`: OCI layout directories and
//! `docker save`-style archives, read directly by Hermit with no podman
//! invocation.
//!
//! `--image` stays one string. Two explicit prefixes select a local source,
//! but only when the remainder is unambiguously a filesystem path (it starts
//! with `/`, `./`, or `../`):
//!
//! - `--image=oci-dir:/path` — an OCI layout directory (`oci-layout`,
//!   `index.json`, `blobs/sha256/...`). The unique `linux/amd64` manifest is
//!   selected, and the manifest and config digests are verified on every run.
//!   Identity (and therefore the rootfs cache key) is the manifest digest,
//!   which pins every layer: a run that finds a ready tree for it reuses that
//!   tree, which was built only from verified layers, and reads no layer. A
//!   run that builds the tree first verifies every layer blob digest, size
//!   and `diff_id`, in one read per blob, before anything is applied; that
//!   read also writes the blob into a private copy (mode 0600, in a 0700
//!   spool), bounded by the declared size, and only the copies are applied,
//!   so a blob that changes afterwards is never read again. A layer whose
//!   descriptor declares no size is refused.
//! - `--image=docker-archive:/path.tar` — a `podman save`/`docker save`
//!   archive (`manifest.json`, one config, ordered layer tars). Identity is
//!   the SHA-256 of the config bytes, with every layer verified against the
//!   config's `rootfs.diff_ids`. A docker-archive carries no manifest
//!   *blob* and so has no manifest-blob digest to verify; verification is
//!   the config hash plus the `diff_id`s. (For `oci-dir:` the manifest blob
//!   and config digests are verified on every run, and the layer blob
//!   digests and `diff_id`s whenever a tree is built.)
//!
//! Platform: when the image config (or an index descriptor) declares an
//! os/architecture it must be `linux`/`amd64`; an image that declares no
//! os/architecture is accepted as unspecified and treated as linux/amd64.
//!
//! Any other `--image` value is a store reference and flows through the
//! podman-store path in [`crate::app::image`] unchanged. In particular
//! `oci-dir:5000/img` is a store reference (registry host `oci-dir`, port
//! `5000`), not a local path. A prefixed remainder that is neither a rooted
//! path nor port-shaped is refused by name: it reads as an intended local
//! path, and silently treating it as a store reference would hide the typo.
//!
//! Layers apply base-first with overlay whiteout semantics. Within one
//! layer, whiteouts apply against the lower-layer tree only (two passes:
//! whiteouts first, then payload), matching the podman-store path in
//! [`crate::app::image`]; a payload entry created by the same layer
//! therefore survives that layer's opaque whiteout regardless of tar
//! stream order. Paths are confined to the rootfs, symlink ancestors are never
//! written through, hardlinks must name in-root files, device entries are
//! skipped only under `dev/`, and non-`user.*` xattrs are refused by name.
//! Layer uid/gid are flattened to the invoking user (the entries are created
//! by Hermit, unprivileged); modes and mtimes are preserved — subsecond
//! mtimes included where a tar PAX `mtime` record provides them — including
//! a deferred pass for directories. Directories created only as implicit
//! parents of a payload entry get deterministic mode `0o755` and mtime `0`
//! unless an explicit directory entry for the same path overrides them in
//! the deferred pass. Every refusal here is an
//! ordinary error (exit 125), never a guest-program fault (126/127): the
//! guest was never started.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::io::Read;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;

use hermit::Context;
use hermit::Error;
use serde::Deserialize;

use crate::app::podman_store::ImageRunConfig;

/// Largest JSON document (OCI index, manifest, or image config, and
/// docker-archive `manifest.json`/config entries) read into memory. A larger
/// document is refused by name rather than buffered without bound.
pub(crate) const MAX_JSON_BYTES: u64 = 8 * 1024 * 1024;

/// Largest uncompressed (expanded) size of one layer tar. A gzip layer whose
/// tar expands past this is refused during `diff_id` verification, before
/// anything is written to the rootfs.
///
/// Sized from measurement, not preference: the pinned validate image's
/// large layer expands to about 5.47e9 tar-stream bytes (197,974 entries
/// in the overlay diff; total expanded image about 5.49e9, inside
/// [`MAX_TOTAL_EXPANDED_BYTES`], which does not move). This cap is the
/// smallest power of two at or above 1.5x that measured layer, per the
/// raising rule recorded with the measurement. If a future pinned image
/// outgrows it, re-measure and re-derive by the same rule; do not raise
/// it by feel, and never remove it: it is the decompression-bomb bound.
pub(crate) const MAX_LAYER_EXPANDED_BYTES: u64 = 8 * 1024 * 1024 * 1024;

/// The measured expanded size the cap above was derived from, kept so the
/// derivation is checked by every build instead of only in review text.
const PINNED_LAYER_MEASURED_EXPANDED_BYTES: u64 = 5_473_997_312;

/// The raising rule, checked at compile time in every build: the cap is a
/// power of two, at least 1.5x the measured layer, and the smallest such
/// power.
const _: () = {
    let cap = MAX_LAYER_EXPANDED_BYTES as u128;
    let need = PINNED_LAYER_MEASURED_EXPANDED_BYTES as u128 * 3 / 2;
    assert!(MAX_LAYER_EXPANDED_BYTES.is_power_of_two());
    assert!(cap >= need);
    assert!(cap / 2 < need);
    assert!(MAX_TOTAL_EXPANDED_BYTES > PINNED_LAYER_MEASURED_EXPANDED_BYTES);
};

/// Largest total payload bytes written while applying all layers of one
/// image, and likewise the largest total bytes spooled for one
/// docker-archive's referenced layers. Exceeding it is refused by name.
pub(crate) const MAX_TOTAL_EXPANDED_BYTES: u64 = 8 * 1024 * 1024 * 1024;

/// The total quota in force: [`MAX_TOTAL_EXPANDED_BYTES`], or a test's
/// lower one. Each write it covers is bounded by what is left of it before
/// the write, so no byte past it is ever written.
fn total_quota() -> u64 {
    #[cfg(test)]
    if let Some(bytes) = test_seam::total_quota() {
        return bytes;
    }
    MAX_TOTAL_EXPANDED_BYTES
}

/// Which local image format a `--image` prefix names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LocalImageKind {
    OciDir,
    DockerArchive,
}

impl LocalImageKind {
    /// The `--image` prefix (without the colon) for this kind.
    pub(crate) fn prefix(self) -> &'static str {
        match self {
            LocalImageKind::OciDir => "oci-dir",
            LocalImageKind::DockerArchive => "docker-archive",
        }
    }
}

/// How a `--image` value dispatches: to a local source, to the podman store,
/// or to a by-name refusal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ImageSourceRef {
    /// An ordinary store reference; the existing podman-store path handles it.
    StoreReference,
    /// A local image input at `path`, selected by an explicit prefix whose
    /// remainder started with `/`, `./`, or `../`.
    Local { kind: LocalImageKind, path: PathBuf },
    /// A prefixed value whose remainder is a bare relative path. Kept distinct
    /// from `StoreReference` so the likely-intended local path is refused by
    /// name instead of being looked up in the store.
    BareRelative {
        kind: LocalImageKind,
        remainder: String,
    },
}

/// Classify a `--image` value. Dispatch to a local source happens only when a
/// known prefix is followed by `/`, `./`, or `../`; a `<digits>/...` remainder
/// keeps the whole value a store reference (registry `host:port/path`).
pub(crate) fn parse_image_source(image_ref: &str) -> ImageSourceRef {
    for kind in [LocalImageKind::OciDir, LocalImageKind::DockerArchive] {
        let Some(remainder) = image_ref
            .strip_prefix(kind.prefix())
            .and_then(|rest| rest.strip_prefix(':'))
        else {
            continue;
        };
        if remainder.starts_with('/') || remainder.starts_with("./") || remainder.starts_with("../")
        {
            return ImageSourceRef::Local {
                kind,
                path: PathBuf::from(remainder),
            };
        }
        // `oci-dir:5000/img` is a store reference to registry host `oci-dir`
        // port 5000, so a port-shaped remainder is not a local path either.
        if is_port_shaped(remainder) {
            return ImageSourceRef::StoreReference;
        }
        return ImageSourceRef::BareRelative {
            kind,
            remainder: remainder.to_string(),
        };
    }
    ImageSourceRef::StoreReference
}

/// Whether `remainder` looks like `<port>/<path>` of a registry reference.
fn is_port_shaped(remainder: &str) -> bool {
    let Some((head, _)) = remainder.split_once('/') else {
        return false;
    };
    !head.is_empty() && head.chars().all(|c| c.is_ascii_digit())
}

/// The refusal for a bare-relative prefixed `--image` value.
pub(crate) fn bare_relative_error(kind: LocalImageKind, remainder: &str) -> Error {
    Error::msg(format!(
        "--image={}:{remainder} names a bare relative path, which is ambiguous \
         with a store reference and is refused. Prefix it with ./ for a local \
         image (--image={}:./{remainder}) or pass an absolute path \
         (--image={}:/absolute/path).",
        kind.prefix(),
        kind.prefix(),
        kind.prefix(),
    ))
}

/// A verified local image, ready to apply to a rootfs directory.
pub(crate) struct LoadedImage {
    /// Cache-key identity: `oci-dir@sha256:<manifest>` or
    /// `docker-archive@sha256:<config>`.
    pub identity: String,
    /// The image's declared run config (Env, WorkingDir, Cmd, Entrypoint).
    pub config: ImageRunConfig,
    /// Layers in application (base-first) order.
    layers: Vec<LayerFile>,
    /// The private spool directory (mode 0700) holding the layers: the
    /// docker-archive layers extracted from the outer tar, or the OCI layers'
    /// copies made by their verifying read. Kept alive until the layers have
    /// been applied, and removed when the image is dropped.
    _spool: Option<tempfile::TempDir>,
}

/// One layer tar on disk. In a [`LoadedImage`] it is always a file only
/// Hermit wrote: an OCI layer's private copy, written by the one read that
/// verified the image's blob ([`verify_oci_layer`]), or a docker-archive
/// layer spooled when the archive was loaded.
#[derive(Debug)]
struct LayerFile {
    path: PathBuf,
    compression: Compression,
    /// Human-readable origin for error messages.
    origin: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Compression {
    Plain,
    Gzip,
}

/// The SHA-256 hex digest of `data`.
fn sha256_hex(data: &[u8]) -> String {
    detcore::Digest::new(data).to_string()
}

/// Split a `sha256:<hex>` digest, refusing other algorithms by name.
fn parse_sha256_digest(digest: &str, what: &str) -> Result<String, Error> {
    let hex = digest.strip_prefix("sha256:").ok_or_else(|| {
        Error::msg(format!(
            "{what} uses digest {digest:?}; only sha256 digests are supported. \
             Re-export the image so its digests are sha256."
        ))
    })?;
    if hex.len() != 64 || !hex.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(Error::msg(format!(
            "{what} uses malformed sha256 digest {digest:?}; re-export the image."
        )));
    }
    Ok(hex.to_ascii_lowercase())
}

// ---------------------------------------------------------------------------
// Image config (shared by OCI image config blobs and docker-archive configs)
// ---------------------------------------------------------------------------

#[derive(Deserialize, Default)]
struct RawImageConfig {
    architecture: Option<String>,
    os: Option<String>,
    config: Option<RawRuntimeConfig>,
    rootfs: Option<RawRootfs>,
}

#[derive(Deserialize, Default)]
struct RawRuntimeConfig {
    #[serde(rename = "Env")]
    env: Option<Vec<String>>,
    #[serde(rename = "WorkingDir")]
    working_dir: Option<String>,
    #[serde(rename = "Cmd")]
    cmd: Option<serde_json::Value>,
    #[serde(rename = "Entrypoint")]
    entrypoint: Option<serde_json::Value>,
}

#[derive(Deserialize, Default)]
struct RawRootfs {
    diff_ids: Option<Vec<String>>,
}

/// Normalize a Cmd/Entrypoint value: the image spec allows an array (exec
/// form) or a string (shell form, run through `/bin/sh -c` by runtimes).
fn normalize_argv(value: &Option<serde_json::Value>, what: &str) -> Result<Vec<String>, Error> {
    match value {
        None | Some(serde_json::Value::Null) => Ok(Vec::new()),
        Some(serde_json::Value::String(s)) => {
            Ok(vec!["/bin/sh".to_string(), "-c".to_string(), s.clone()])
        }
        Some(serde_json::Value::Array(items)) => items
            .iter()
            .map(|item| {
                item.as_str().map(str::to_string).ok_or_else(|| {
                    Error::msg(format!("image config {what} contains a non-string entry"))
                })
            })
            .collect(),
        Some(_) => Err(Error::msg(format!(
            "image config {what} is neither a string nor an array"
        ))),
    }
}

/// Parse an image config body into the run config plus the ordered `diff_id`
/// hex strings every layer must verify against.
fn parse_image_config(bytes: &[u8], what: &str) -> Result<(ImageRunConfig, Vec<String>), Error> {
    let raw: RawImageConfig = serde_json::from_slice(bytes)
        .with_context(|| format!("{what} is not valid OCI image config JSON"))?;
    if let Some(arch) = &raw.architecture
        && arch != "amd64"
    {
        return Err(Error::msg(format!(
            "{what} declares architecture {arch:?}; only linux/amd64 images are \
             supported. Export the linux/amd64 variant of the image."
        )));
    }
    if let Some(os) = &raw.os
        && os != "linux"
    {
        return Err(Error::msg(format!(
            "{what} declares os {os:?}; only linux/amd64 images are supported. \
             Export the linux/amd64 variant of the image."
        )));
    }
    let runtime = raw.config.unwrap_or_default();
    let config = ImageRunConfig {
        env: runtime
            .env
            .unwrap_or_default()
            .iter()
            .filter_map(|entry| entry.split_once('='))
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect(),
        workdir: runtime.working_dir.filter(|w| !w.is_empty() && w != "/"),
        cmd: normalize_argv(&runtime.cmd, "Cmd")?,
        entrypoint: normalize_argv(&runtime.entrypoint, "Entrypoint")?,
    };
    let diff_ids = raw
        .rootfs
        .and_then(|rootfs| rootfs.diff_ids)
        .ok_or_else(|| {
            Error::msg(format!(
                "{what} declares no rootfs.diff_ids, so its layers cannot be \
                 verified. Re-export the image with a complete config."
            ))
        })?
        .iter()
        .map(|digest| parse_sha256_digest(digest, "rootfs.diff_ids"))
        .collect::<Result<Vec<_>, _>>()?;
    Ok((config, diff_ids))
}

// ---------------------------------------------------------------------------
// OCI layout directories (--image=oci-dir:...)
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct OciIndex {
    #[serde(default)]
    manifests: Vec<OciDescriptor>,
}

#[derive(Deserialize)]
struct OciManifest {
    config: OciDescriptor,
    #[serde(default)]
    layers: Vec<OciDescriptor>,
}

#[derive(Deserialize)]
struct OciDescriptor {
    #[serde(rename = "mediaType")]
    media_type: Option<String>,
    digest: String,
    /// Declared size of the referenced blob, when the descriptor carries
    /// one. Honored as an exact bound: a blob whose length differs is
    /// refused before it is buffered or hashed.
    size: Option<u64>,
    platform: Option<OciPlatform>,
}

#[derive(Deserialize)]
struct OciPlatform {
    architecture: Option<String>,
    os: Option<String>,
}

/// An OCI layer blob to verify and apply.
struct OciLayer {
    blob: PathBuf,
    /// Expected SHA-256 hex of the blob bytes as stored (compressed form).
    blob_digest: String,
    /// Descriptor-declared blob size, when present.
    size: Option<u64>,
    compression: Compression,
}

/// The metadata half of an OCI-dir load: manifest selection, config parse,
/// and the layer list. Manifest and config digests are verified here; layer
/// blob digests and diff_ids are verified by [`verify_oci_layers`], which
/// only a materialization that misses the rootfs cache needs.
struct OciMetadata {
    manifest_digest: String,
    config: ImageRunConfig,
    diff_ids: Vec<String>,
    layers: Vec<OciLayer>,
}

fn oci_export_remedy(path: &Path) -> String {
    format!(
        "Export an OCI layout directory there, for example \
         `podman save --format oci-dir -o {} <image>`, then re-run.",
        path.display()
    )
}

/// Read at most `max` bytes from `reader`, refusing by name past the bound.
fn read_bounded<R: Read>(reader: R, max: u64, what: &str) -> Result<Vec<u8>, Error> {
    let mut bytes = Vec::new();
    reader
        .take(max + 1)
        .read_to_end(&mut bytes)
        .with_context(|| format!("Failed to read {what}"))?;
    if bytes.len() as u64 > max {
        return Err(Error::msg(format!(
            "{what} exceeds the {max}-byte limit for image JSON documents; \
             refusing to buffer it. Re-export the image with a smaller \
             index, manifest, or config."
        )));
    }
    Ok(bytes)
}

/// Read and digest-verify one `blobs/sha256/<hex>` JSON blob into memory.
/// The read is bounded by [`MAX_JSON_BYTES`] and, when the descriptor
/// declares a size, by that exact size.
fn read_oci_blob(
    dir: &Path,
    digest_hex: &str,
    expected_size: Option<u64>,
    what: &str,
) -> Result<Vec<u8>, Error> {
    let blob = dir.join("blobs").join("sha256").join(digest_hex);
    let file = std::fs::File::open(&blob).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            Error::msg(format!(
                "OCI layout at {} is missing blob sha256:{digest_hex} for {what} \
                 (expected at {}). {}",
                dir.display(),
                blob.display(),
                oci_export_remedy(dir)
            ))
        } else {
            Error::from(e).context(format!("Failed to read OCI blob {}", blob.display()))
        }
    })?;
    let bytes = read_bounded(file, MAX_JSON_BYTES, &format!("OCI {what}"))?;
    let actual = sha256_hex(&bytes);
    if actual != digest_hex {
        return Err(Error::msg(format!(
            "OCI {what} digest mismatch: the layout names sha256:{digest_hex} \
             but the blob hashes to sha256:{actual}. The layout is corrupt or \
             was tampered with; re-export the image."
        )));
    }
    // Honor a declared descriptor size once the digest checks out, so a
    // corrupt blob is still reported as the digest mismatch it is.
    if let Some(declared) = expected_size
        && bytes.len() as u64 != declared
    {
        return Err(Error::msg(format!(
            "OCI {what} size mismatch: the descriptor declares {declared} \
             bytes but blob sha256:{digest_hex} is {} bytes. The layout is \
             inconsistent; re-export the image.",
            bytes.len()
        )));
    }
    Ok(bytes)
}

/// Map a layer media type to its compression, refusing zstd and unknown
/// types by name.
fn layer_compression(media_type: Option<&str>, what: &str) -> Result<Compression, Error> {
    let media_type = media_type.unwrap_or("");
    if media_type.contains("zstd") {
        return Err(Error::msg(format!(
            "{what} uses zstd-compressed layers (media type {media_type:?}), \
             which are not supported. Re-export the image with gzip or \
             uncompressed layers."
        )));
    }
    if media_type.contains("gzip") {
        return Ok(Compression::Gzip);
    }
    if media_type.contains("tar") {
        return Ok(Compression::Plain);
    }
    Err(Error::msg(format!(
        "{what} uses unsupported layer media type {media_type:?}; only tar and \
         tar+gzip layers are supported. Re-export the image with gzip or \
         uncompressed layers."
    )))
}

fn load_oci_metadata(dir: &Path) -> Result<OciMetadata, Error> {
    load_oci_metadata_checked(dir, |_| Ok(()))
}

/// [`load_oci_metadata`], passing the image's identity
/// (`oci-dir@sha256:<manifest>`) to `check` as soon as the index names it,
/// before the manifest or the config is read or parsed: a refusal by
/// identity is never pre-empted by a manifest or config that does not load.
fn load_oci_metadata_checked(
    dir: &Path,
    check: impl FnOnce(&str) -> Result<(), Error>,
) -> Result<OciMetadata, Error> {
    match std::fs::metadata(dir) {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => {
            return Err(Error::msg(format!(
                "oci-dir image path {} is not a directory. {}",
                dir.display(),
                oci_export_remedy(dir)
            )));
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(Error::msg(format!(
                "oci-dir image path {} does not exist. {}",
                dir.display(),
                oci_export_remedy(dir)
            )));
        }
        Err(e) => {
            return Err(Error::from(e).context(format!(
                "Failed to inspect oci-dir image path {}",
                dir.display()
            )));
        }
    }
    if !dir.join("oci-layout").is_file() {
        return Err(Error::msg(format!(
            "{} is not an OCI layout directory: it has no oci-layout file. {}",
            dir.display(),
            oci_export_remedy(dir)
        )));
    }
    let index_path = dir.join("index.json");
    let index_file = std::fs::File::open(&index_path).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            Error::msg(format!(
                "{} is not an OCI layout directory: it has no index.json. {}",
                dir.display(),
                oci_export_remedy(dir)
            ))
        } else {
            Error::from(e).context(format!("Failed to read {}", index_path.display()))
        }
    })?;
    let index_bytes = read_bounded(
        index_file,
        MAX_JSON_BYTES,
        &format!("OCI index {}", index_path.display()),
    )?;
    let index: OciIndex = serde_json::from_slice(&index_bytes)
        .with_context(|| format!("{} is not valid OCI index JSON", index_path.display()))?;

    // Select the unique linux/amd64 image manifest. A descriptor with no
    // platform is a candidate too; its config is then the architecture
    // authority (parse_image_config refuses a non-linux/amd64 config).
    let candidates: Vec<&OciDescriptor> = index
        .manifests
        .iter()
        .filter(|descriptor| {
            descriptor
                .media_type
                .as_deref()
                .is_none_or(|mt| mt.contains("manifest") && !mt.contains("manifest.list"))
        })
        .filter(|descriptor| match &descriptor.platform {
            None => true,
            Some(platform) => {
                platform.os.as_deref().is_none_or(|os| os == "linux")
                    && platform
                        .architecture
                        .as_deref()
                        .is_none_or(|arch| arch == "amd64")
            }
        })
        .collect();
    let descriptor = match candidates.as_slice() {
        [] => {
            return Err(Error::msg(format!(
                "OCI layout at {} has no linux/amd64 manifest in index.json. \
                 Export the linux/amd64 variant of the image.",
                dir.display()
            )));
        }
        [only] => *only,
        many => {
            return Err(Error::msg(format!(
                "OCI layout at {} has {} linux/amd64 manifests in index.json, \
                 so the image is ambiguous. Export a single-platform image.",
                dir.display(),
                many.len()
            )));
        }
    };

    let manifest_digest = parse_sha256_digest(&descriptor.digest, "the OCI manifest")?;
    check(&oci_dir_identity(&manifest_digest))?;
    let manifest_bytes = read_oci_blob(dir, &manifest_digest, descriptor.size, "manifest")?;
    let manifest: OciManifest = serde_json::from_slice(&manifest_bytes).with_context(|| {
        format!(
            "OCI manifest sha256:{manifest_digest} at {} is not valid JSON",
            dir.display()
        )
    })?;

    let config_digest = parse_sha256_digest(&manifest.config.digest, "the image config")?;
    let config_bytes = read_oci_blob(dir, &config_digest, manifest.config.size, "config")?;
    let (config, diff_ids) = parse_image_config(&config_bytes, "the image config")?;

    if manifest.layers.len() != diff_ids.len() {
        return Err(Error::msg(format!(
            "OCI manifest sha256:{manifest_digest} lists {} layers but the \
             config declares {} rootfs.diff_ids; the image is inconsistent. \
             Re-export the image.",
            manifest.layers.len(),
            diff_ids.len()
        )));
    }
    let mut layers = Vec::new();
    for (i, layer) in manifest.layers.iter().enumerate() {
        let blob_digest = parse_sha256_digest(&layer.digest, &format!("layer {i}"))?;
        let compression = layer_compression(layer.media_type.as_deref(), &format!("layer {i}"))?;
        layers.push(OciLayer {
            blob: dir.join("blobs").join("sha256").join(&blob_digest),
            blob_digest,
            size: layer.size,
            compression,
        });
    }
    Ok(OciMetadata {
        manifest_digest,
        config,
        diff_ids,
        layers,
    })
}

/// The bytes OCI layer verification hashed: each layer's stored (possibly
/// compressed) blob bytes and, for a compressed layer, its decompressed tar
/// bytes. An uncompressed layer's stored bytes are its tar, so one digest
/// serves as both its blob digest and its diff_id, and `decompressed` gains
/// nothing for it. A materialization that finds its tree in the rootfs cache
/// hashes no layer bytes at all.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct LayerHashCount {
    pub(crate) stored: u64,
    pub(crate) decompressed: u64,
}

/// A reader that hashes, and counts, every byte read through it.
struct HashingReader<R> {
    inner: R,
    digest: detcore::DigestBuilder,
    bytes: u64,
}

impl<R: Read> HashingReader<R> {
    fn new(inner: R) -> Self {
        HashingReader {
            inner,
            digest: detcore::DigestBuilder::default(),
            bytes: 0,
        }
    }

    /// The SHA-256 hex of every byte read so far, and their count.
    fn finish(self) -> (String, u64) {
        (self.digest.finish().to_string(), self.bytes)
    }
}

impl<R: Read> Read for HashingReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.digest.update(&buf[..n]);
        self.bytes += n as u64;
        Ok(n)
    }
}

/// Read `reader` to its end, discarding the bytes.
fn drain(reader: &mut impl Read) -> std::io::Result<u64> {
    std::io::copy(reader, &mut std::io::sink())
}

/// A local image whose identity and run config are verified, opened by
/// [`open_local_image`]. An OCI layout's layers are not verified until
/// [`PendingLocalImage::verify`], which only a materialization that misses
/// the rootfs cache needs: the manifest digest, which the identity is, pins
/// every layer.
pub(crate) struct PendingLocalImage(Pending);

enum Pending {
    /// An OCI layout: its index, manifest and config are read and verified.
    OciDir { dir: PathBuf, meta: OciMetadata },
    /// A docker archive, loaded and verified whole: its identity is its
    /// config's digest, and finding the config means scanning the archive,
    /// which loading does while it verifies the layers.
    Loaded(LoadedImage),
}

fn oci_dir_identity(manifest_digest: &str) -> String {
    format!("oci-dir@sha256:{manifest_digest}")
}

impl PendingLocalImage {
    /// The cache-key identity: `oci-dir@sha256:<manifest>` or
    /// `docker-archive@sha256:<config>`.
    pub(crate) fn identity(&self) -> String {
        match &self.0 {
            Pending::OciDir { meta, .. } => oci_dir_identity(&meta.manifest_digest),
            Pending::Loaded(loaded) => loaded.identity.clone(),
        }
    }

    /// Verify what opening did not: each OCI layer's blob digest, size and
    /// diff_id, in one read of the blob. The bytes hashed are added to
    /// `hashed`.
    pub(crate) fn verify(self, hashed: &mut LayerHashCount) -> Result<LoadedImage, Error> {
        match self.0 {
            Pending::OciDir { dir, meta } => {
                verify_oci_layers(&dir, meta, MAX_LAYER_EXPANDED_BYTES, hashed)
            }
            Pending::Loaded(loaded) => Ok(loaded),
        }
    }
}

/// Open a local image: an OCI layout's index, manifest and config are read
/// and verified, and its layers are left for [`PendingLocalImage::verify`];
/// a docker archive is loaded and verified whole.
pub(crate) fn open_local_image(
    kind: LocalImageKind,
    path: &Path,
) -> Result<PendingLocalImage, Error> {
    Ok(PendingLocalImage(match kind {
        LocalImageKind::OciDir => Pending::OciDir {
            dir: path.to_path_buf(),
            meta: load_oci_metadata(path)?,
        },
        LocalImageKind::DockerArchive => Pending::Loaded(load_docker_archive(path)?),
    }))
}

/// Verify every layer of the OCI layout at `dir`, whose verified metadata
/// `meta` holds, and keep what was verified: the one read that verifies a
/// layer's blob also writes it into a new owner-only copy in a private spool
/// directory ([`verify_oci_layer`]), and the [`LoadedImage`] returned names
/// those copies, never the image's own blobs, which are not read again. So
/// nothing is applied that was not verified, and each stored and each
/// decompressed byte is hashed exactly once. The spool goes with the image.
fn verify_oci_layers(
    dir: &Path,
    meta: OciMetadata,
    expanded_limit: u64,
    hashed: &mut LayerHashCount,
) -> Result<LoadedImage, Error> {
    let spool = tempfile::Builder::new()
        .prefix(LAYER_SPOOL_PREFIX)
        .permissions(private_dir_permissions())
        .tempdir()
        .context("Failed to create a private spool directory for the image's layer copies")?;
    require_private_dir(spool.path())?;
    let quota = total_quota();
    let mut spooled = 0u64;
    let mut layers = Vec::new();
    for (i, layer) in meta.layers.iter().enumerate() {
        let what = format!("layer {i}");
        let origin = format!("OCI blob sha256:{}", layer.blob_digest);
        let path = spool.path().join(format!("layer-{i}"));
        let written = verify_oci_layer(
            dir,
            layer,
            &LayerCheck {
                what: &what,
                origin: &origin,
                expected_diff_id: &meta.diff_ids[i],
                expanded_limit,
            },
            &LayerCopy {
                path: &path,
                room: quota.saturating_sub(spooled),
                quota,
            },
            hashed,
        )?;
        spooled = spooled.saturating_add(written);
        layers.push(LayerFile {
            path,
            compression: layer.compression,
            origin,
        });
    }
    Ok(LoadedImage {
        identity: oci_dir_identity(&meta.manifest_digest),
        config: meta.config,
        layers,
        _spool: Some(spool),
    })
}

/// What [`verify_oci_layer`] checks a layer against, and names it by.
struct LayerCheck<'a> {
    /// The layer's position, for messages (`layer 0`).
    what: &'a str,
    /// The layer's origin, for messages (`OCI blob sha256:...`).
    origin: &'a str,
    /// The config's diff_id for the layer.
    expected_diff_id: &'a str,
    /// The per-layer expansion quota.
    expanded_limit: u64,
}

/// Where [`verify_oci_layer`] keeps a layer's copy, and within what.
struct LayerCopy<'a> {
    /// The new owner-only file to write.
    path: &'a Path,
    /// What is left of the spool quota.
    room: u64,
    /// The whole spool quota, for the refusal.
    quota: u64,
}

/// The write side of [`TeeToCopy`]: the copy, the room left in it, how many
/// bytes it got, and the first write error.
struct CopySink {
    file: std::fs::File,
    room: u64,
    written: u64,
    error: Option<std::io::Error>,
}

/// Passes on every byte read from `inner`, and writes the first of them, up
/// to the sink's room, into the copy. Bytes past the room are passed on, so
/// they are still hashed, but never written. A write error is kept in the
/// sink, not returned, so the read and its hashes complete and the refusal
/// order stays the verifier's.
struct TeeToCopy<'a, R> {
    inner: R,
    sink: &'a mut CopySink,
}

impl<R: Read> Read for TeeToCopy<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        use std::io::Write;
        let n = self.inner.read(buf)?;
        let keep = usize::try_from(self.sink.room.min(n as u64)).unwrap_or(n);
        if keep > 0 && self.sink.error.is_none() {
            match self.sink.file.write_all(&buf[..keep]) {
                Ok(()) => self.sink.written += keep as u64,
                Err(error) => self.sink.error = Some(error),
            }
        }
        self.sink.room -= keep as u64;
        Ok(n)
    }
}

/// Verify one OCI layer blob in a single read, and keep it: the stored bytes
/// are hashed for the blob digest as they stream into the decompressor,
/// whose output is hashed for the diff_id, and the same read writes the
/// stored bytes into the new owner-only file `copy.path`, the only thing a
/// materialization then applies. The blob digest is judged first, then the
/// declared size, then the decompression and the diff_id, so a blob with the
/// wrong bytes is named as such even when it does not decompress; a failed
/// write of the copy is judged last. Returns the bytes written.
///
/// The copy is bounded by the size the manifest declares: no byte past it
/// reaches the disk, while the read still runs to the blob's end, so every
/// stored byte is in the blob digest. A layer whose descriptor declares no
/// size has no bound and is refused before anything is read; so is one that
/// declares more than what is left of the spool quota.
fn verify_oci_layer(
    dir: &Path,
    layer: &OciLayer,
    check: &LayerCheck<'_>,
    copy: &LayerCopy<'_>,
    hashed: &mut LayerHashCount,
) -> Result<u64, Error> {
    let LayerCheck {
        what,
        origin,
        expected_diff_id,
        expanded_limit,
    } = *check;
    let Some(declared) = layer.size else {
        return Err(Error::msg(format!(
            "{origin}: its manifest descriptor declares no size, so Hermit has no bound \
             for the copy it applies the layer from. Nothing is applied from it; \
             re-export the image (OCI descriptors carry a size)."
        )));
    };
    if declared > copy.room {
        #[cfg(test)]
        test_seam::quota_refused(copy.path);
        return Err(Error::msg(format!(
            "OCI layout {} exceeds the {}-byte quota for spooled layer bytes at {what} \
             ({origin}, {declared} bytes declared); refusing the image. Re-export it with \
             smaller layers.",
            dir.display(),
            copy.quota
        )));
    }
    let file = open_oci_blob(&layer.blob, dir, what)?;
    let mut sink = CopySink {
        file: create_private_file(copy.path).with_context(|| {
            format!(
                "Failed to create the private copy of {what} at {}",
                copy.path.display()
            )
        })?,
        room: declared,
        written: 0,
        error: None,
    };
    let mut stored = HashingReader::new(TeeToCopy {
        inner: file,
        sink: &mut sink,
    });
    let exceeded = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    // The decompressed tar's digest (None when the stored bytes are the
    // tar), or the read error that stopped it.
    let decoded: std::io::Result<Option<String>> = match layer.compression {
        Compression::Plain => drain(&mut ExpansionLimited {
            inner: &mut stored,
            remaining: expanded_limit,
            limit: expanded_limit,
            exceeded: exceeded.clone(),
        })
        .map(|_| None),
        Compression::Gzip => {
            let mut tar = HashingReader::new(ExpansionLimited {
                inner: flate2::read::GzDecoder::new(&mut stored),
                remaining: expanded_limit,
                limit: expanded_limit,
                exceeded: exceeded.clone(),
            });
            let drained = drain(&mut tar);
            let (digest, bytes) = tar.finish();
            hashed.decompressed += bytes;
            drained.map(|_| Some(digest))
        }
    };
    // Bytes after the gzip member, or left by a read that failed, still
    // belong to the blob and its digest.
    let rest = drain(&mut stored);
    let (blob_digest, blob_bytes) = stored.finish();
    hashed.stored += blob_bytes;
    #[cfg(test)]
    test_seam::copy_written(copy.path);
    rest.with_context(|| format!("Failed to hash {}", layer.blob.display()))?;
    if blob_digest != layer.blob_digest {
        return Err(Error::msg(format!(
            "OCI {what} digest mismatch: the manifest names \
             sha256:{} but the blob hashes to sha256:{blob_digest}. The layout \
             is corrupt or was tampered with; re-export the image.",
            layer.blob_digest
        )));
    }
    if blob_bytes != declared {
        return Err(Error::msg(format!(
            "OCI {what} size mismatch: the manifest declares {declared} \
             bytes but the blob is {blob_bytes} bytes. The layout is \
             inconsistent; re-export the image."
        )));
    }
    let tar_digest = match decoded {
        Ok(Some(digest)) => digest,
        Ok(None) => blob_digest,
        Err(error) => {
            return Err(layer_read_error(
                error,
                exceeded.load(std::sync::atomic::Ordering::SeqCst),
                layer.compression,
                what,
                origin,
                expanded_limit,
            ));
        }
    };
    if tar_digest != expected_diff_id {
        return Err(diff_id_mismatch(
            what,
            origin,
            expected_diff_id,
            &tar_digest,
        ));
    }
    if let Some(error) = sink.error {
        return Err(Error::from(error).context(format!(
            "Failed to write the private copy of {what} at {}",
            copy.path.display()
        )));
    }
    Ok(sink.written)
}

/// Open an OCI blob, naming a missing one as such.
fn open_oci_blob(path: &Path, dir: &Path, what: &str) -> Result<std::fs::File, Error> {
    std::fs::File::open(path).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            let digest = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            Error::msg(format!(
                "OCI layout at {} is missing blob sha256:{digest} for {what} \
                 (expected at {}). {}",
                dir.display(),
                path.display(),
                oci_export_remedy(dir)
            ))
        } else {
            Error::from(e).context(format!("Failed to read {}", path.display()))
        }
    })
}

/// Open a layer's uncompressed tar stream.
fn open_layer(layer: &LayerFile) -> Result<Box<dyn Read>, Error> {
    let file = std::fs::File::open(&layer.path)
        .with_context(|| format!("Failed to open layer {}", layer.path.display()))?;
    match layer.compression {
        Compression::Plain => Ok(Box::new(file)),
        Compression::Gzip => Ok(Box::new(flate2::read::GzDecoder::new(file))),
    }
}

/// A layer's uncompressed tar stream read from `input`, the layer's one open
/// descriptor, rewound to its first byte: each application pass reads the
/// layer this way, so a file put in the layer's place meanwhile is never read.
fn layer_stream<'a>(
    input: &'a std::fs::File,
    layer: &LayerFile,
) -> Result<Box<dyn Read + 'a>, Error> {
    use std::io::Seek;
    let mut file = input;
    file.seek(std::io::SeekFrom::Start(0))
        .with_context(|| format!("Failed to rewind layer {}", layer.path.display()))?;
    Ok(match layer.compression {
        Compression::Plain => Box::new(file),
        Compression::Gzip => Box::new(flate2::read::GzDecoder::new(file)),
    })
}

/// A reader that fails once more than `limit` expanded bytes are read, so a
/// gzip bomb is refused while streaming instead of expanding without bound.
struct ExpansionLimited<R: Read> {
    inner: R,
    remaining: u64,
    limit: u64,
    exceeded: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl<R: Read> Read for ExpansionLimited<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.remaining == 0 {
            // Distinguish a stream that ends exactly at the limit from one
            // with more bytes behind it.
            let mut probe = [0u8; 1];
            return match self.inner.read(&mut probe)? {
                0 => Ok(0),
                _ => {
                    self.exceeded
                        .store(true, std::sync::atomic::Ordering::SeqCst);
                    Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        format!("expanded layer exceeds the {}-byte quota", self.limit),
                    ))
                }
            };
        }
        let cap = usize::try_from(self.remaining.min(buf.len() as u64)).unwrap_or(buf.len());
        let n = self.inner.read(&mut buf[..cap])?;
        self.remaining -= n as u64;
        Ok(n)
    }
}

/// Verify a layer's uncompressed tar hashes to the config's `diff_id`.
fn verify_diff_id(layer: &LayerFile, expected_hex: &str, what: &str) -> Result<(), Error> {
    verify_diff_id_with_limit(layer, expected_hex, what, MAX_LAYER_EXPANDED_BYTES)
}

fn verify_diff_id_with_limit(
    layer: &LayerFile,
    expected_hex: &str,
    what: &str,
    expanded_limit: u64,
) -> Result<(), Error> {
    let exceeded = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let reader = ExpansionLimited {
        inner: open_layer(layer)?,
        remaining: expanded_limit,
        limit: expanded_limit,
        exceeded: exceeded.clone(),
    };
    let actual = detcore::Digest::digest_reader(reader).map_err(|e| {
        layer_read_error(
            e,
            exceeded.load(std::sync::atomic::Ordering::SeqCst),
            layer.compression,
            what,
            &layer.origin,
            expanded_limit,
        )
    })?;
    let actual = actual.to_string();
    if actual != expected_hex {
        return Err(diff_id_mismatch(what, &layer.origin, expected_hex, &actual));
    }
    Ok(())
}

/// Why reading a layer's tar stream failed: the expansion quota (when
/// `exceeded`), a gzip stream that does not decompress, or the read itself.
fn layer_read_error(
    error: std::io::Error,
    exceeded: bool,
    compression: Compression,
    what: &str,
    origin: &str,
    expanded_limit: u64,
) -> Error {
    if exceeded {
        return Error::msg(format!(
            "expanded size of {what} ({origin}) exceeds the {expanded_limit}-byte \
             quota for one layer; refusing the image. Re-export it with \
             smaller layers."
        ));
    }
    if compression == Compression::Gzip {
        Error::from(error).context(format!(
            "corrupt gzip in {what} ({origin}): the layer cannot be decompressed. \
             Re-export the image."
        ))
    } else {
        Error::from(error).context(format!("Failed to read {what} ({origin})"))
    }
}

/// A layer whose tar does not hash to the config's `diff_id`.
fn diff_id_mismatch(what: &str, origin: &str, expected_hex: &str, actual_hex: &str) -> Error {
    Error::msg(format!(
        "diff_id mismatch for {what} ({origin}): the config names \
         sha256:{expected_hex} but the uncompressed layer hashes to \
         sha256:{actual_hex}. The image is corrupt or was tampered with; \
         re-export the image."
    ))
}

// ---------------------------------------------------------------------------
// Docker archives (--image=docker-archive:...)
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct DockerManifestEntry {
    #[serde(rename = "Config")]
    config: String,
    #[serde(rename = "Layers", default)]
    layers: Vec<String>,
}

/// What one streaming pass over a docker-archive outer tar collects.
struct DockerArchiveScan {
    manifest_json: Option<Vec<u8>>,
    /// Regular `.json` entries by archive path (config candidates are small).
    json_entries: BTreeMap<String, Vec<u8>>,
    /// Spooled non-JSON regular entries by archive path (the layers).
    spooled: BTreeMap<String, PathBuf>,
    /// Non-JSON regular entry names seen when not spooling.
    entry_names: Vec<String>,
    spool: Option<tempfile::TempDir>,
}

fn docker_export_remedy(path: &Path) -> String {
    format!(
        "Create one with `podman save -o {} <image>` (or `docker save`), \
         then re-run.",
        path.display()
    )
}

/// Detect gzip/zstd by magic bytes at the start of `path`.
fn sniff_compression(path: &Path, what: &str) -> Result<Compression, Error> {
    let mut head = [0u8; 4];
    let mut file =
        std::fs::File::open(path).with_context(|| format!("Failed to open {}", path.display()))?;
    let mut read = 0;
    while read < head.len() {
        match file.read(&mut head[read..]) {
            Ok(0) => break,
            Ok(n) => read += n,
            Err(e) => {
                return Err(Error::from(e).context(format!("Failed to read {}", path.display())));
            }
        }
    }
    if head == [0x28, 0xb5, 0x2f, 0xfd] {
        return Err(Error::msg(format!(
            "{what} is zstd-compressed, which is not supported. Re-export the \
             image with gzip or uncompressed layers."
        )));
    }
    if head[..read.min(2)] == [0x1f, 0x8b] {
        return Ok(Compression::Gzip);
    }
    Ok(Compression::Plain)
}

/// Stream the outer tar of a docker archive once. When `spool_only` is
/// `Some(set)`, only the named (manifest-referenced) layer entries are
/// spooled to a temp directory, within [`MAX_TOTAL_EXPANDED_BYTES`];
/// unreferenced entries are skipped, never spooled. Callers that need the
/// referenced set scan first with `None` (names only), parse
/// `manifest.json`, then scan again spooling just those layers.
fn scan_docker_archive(
    path: &Path,
    spool_only: Option<&BTreeSet<String>>,
) -> Result<DockerArchiveScan, Error> {
    match std::fs::metadata(path) {
        Ok(meta) if meta.is_file() => {}
        Ok(_) => {
            return Err(Error::msg(format!(
                "docker-archive image path {} is not a regular file. {}",
                path.display(),
                docker_export_remedy(path)
            )));
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(Error::msg(format!(
                "docker-archive image path {} does not exist. {}",
                path.display(),
                docker_export_remedy(path)
            )));
        }
        Err(e) => {
            return Err(Error::from(e).context(format!(
                "Failed to inspect docker-archive image path {}",
                path.display()
            )));
        }
    }
    let outer = sniff_compression(path, "the docker-archive")?;
    let file =
        std::fs::File::open(path).with_context(|| format!("Failed to open {}", path.display()))?;
    let reader: Box<dyn Read> = match outer {
        Compression::Plain => Box::new(file),
        Compression::Gzip => Box::new(flate2::read::GzDecoder::new(file)),
    };
    let mut archive = tar::Archive::new(reader);
    let spool_dir = if spool_only.is_some() {
        let spool = tempfile::Builder::new()
            .prefix("hermit-docker-archive-")
            .permissions(private_dir_permissions())
            .tempdir()
            .context("Failed to create a spool directory for docker-archive layers")?;
        require_private_dir(spool.path())?;
        Some(spool)
    } else {
        None
    };
    let mut scan = DockerArchiveScan {
        manifest_json: None,
        json_entries: BTreeMap::new(),
        spooled: BTreeMap::new(),
        entry_names: Vec::new(),
        spool: spool_dir,
    };
    let entries = archive.entries().map_err(|e| {
        Error::from(e).context(format!(
            "{} is a truncated or corrupt docker-archive: its tar entries \
             cannot be read. {}",
            path.display(),
            docker_export_remedy(path)
        ))
    })?;
    let mut index = 0usize;
    let mut spooled_bytes: u64 = 0;
    for entry in entries {
        let mut entry = entry.map_err(|e| {
            Error::from(e).context(format!(
                "{} is a truncated or corrupt docker-archive: a tar entry \
                 cannot be read. {}",
                path.display(),
                docker_export_remedy(path)
            ))
        })?;
        let entry_path = entry
            .path()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();
        let normalized = entry_path.trim_start_matches("./").to_string();
        if !entry.header().entry_type().is_file() {
            continue;
        }
        // Bounded JSON reads: header size first, then a capped read, so a
        // hostile archive cannot make Hermit buffer an unbounded "config".
        let declared_size = entry.header().size().unwrap_or(0);
        if normalized == "manifest.json" || normalized.ends_with(".json") {
            if declared_size > MAX_JSON_BYTES {
                return Err(Error::msg(format!(
                    "docker-archive entry {normalized:?} in {} exceeds the \
                     {MAX_JSON_BYTES}-byte limit for image JSON documents; \
                     refusing to buffer it. Re-export the image.",
                    path.display()
                )));
            }
            let bytes = read_bounded(
                &mut entry,
                MAX_JSON_BYTES,
                &format!("docker-archive entry {normalized} in {}", path.display()),
            )
            .map_err(|e| {
                Error::msg(format!(
                    "{e} ({} is a truncated or corrupt docker-archive: {normalized} \
                     cannot be read.)",
                    path.display()
                ))
            })?;
            if normalized == "manifest.json" {
                scan.manifest_json = Some(bytes);
            } else {
                scan.json_entries.insert(normalized, bytes);
            }
        } else if let Some(referenced) = spool_only {
            if !referenced.contains(&normalized) {
                // Unreferenced by manifest.json: never spooled.
                scan.entry_names.push(normalized);
                continue;
            }
            let Some(spool_dir) = &scan.spool else {
                continue;
            };
            let target = spool_dir.path().join(format!("entry-{index}"));
            index += 1;
            // The quota bounds the write, not only the total afterwards: an
            // entry declaring more than what is left of it is refused before
            // anything of it is spooled, and the copy itself never writes past
            // it, whatever the entry then yields.
            let quota = total_quota();
            let remaining = quota.saturating_sub(spooled_bytes);
            let refuse = |target: &Path| {
                #[cfg(test)]
                test_seam::quota_refused(target);
                let _ = target;
                Error::msg(format!(
                    "docker-archive {} exceeds the {quota}-byte \
                     quota for spooled layer bytes; refusing the image. \
                     Re-export it with smaller layers.",
                    path.display()
                ))
            };
            if declared_size > remaining {
                return Err(refuse(&target));
            }
            let mut out = create_private_file(&target)
                .with_context(|| format!("Failed to spool docker-archive entry {normalized}"))?;
            let mut bounded = ReadBound {
                inner: &mut entry,
                remaining,
                exceeded: false,
            };
            let copied = match std::io::copy(&mut bounded, &mut out) {
                Ok(copied) => copied,
                Err(_) if bounded.exceeded => return Err(refuse(&target)),
                Err(e) => {
                    return Err(Error::from(e).context(format!(
                        "{} is a truncated or corrupt docker-archive: {normalized} \
                         cannot be read.",
                        path.display()
                    )));
                }
            };
            spooled_bytes = spooled_bytes.saturating_add(copied);
            scan.spooled.insert(normalized, target);
        } else {
            scan.entry_names.push(normalized);
        }
    }
    Ok(scan)
}

/// Parse the scanned archive's manifest.json and config.
fn docker_manifest_and_config(
    scan: &DockerArchiveScan,
    path: &Path,
) -> Result<(DockerManifestEntry, Vec<u8>), Error> {
    let Some(manifest_json) = &scan.manifest_json else {
        return Err(Error::msg(format!(
            "{} has no manifest.json, so it is not a docker-archive image. A \
             plain rootfs tar is not an image input. {}",
            path.display(),
            docker_export_remedy(path)
        )));
    };
    let manifest: Vec<DockerManifestEntry> = serde_json::from_slice(manifest_json)
        .with_context(|| format!("manifest.json in {} is not valid JSON", path.display()))?;
    let entry = match manifest.len() {
        1 => manifest.into_iter().next().expect("one manifest entry"),
        0 => {
            return Err(Error::msg(format!(
                "docker-archive {} contains no image (manifest.json is empty). {}",
                path.display(),
                docker_export_remedy(path)
            )));
        }
        n => {
            return Err(Error::msg(format!(
                "docker-archive {} contains {n} images, so the image is \
                 ambiguous. Save exactly one image per archive.",
                path.display()
            )));
        }
    };
    // On a non-spooling scan, layer presence is still checkable by name.
    if scan.spool.is_none() {
        for layer in &entry.layers {
            let normalized = layer.trim_start_matches("./");
            if !scan.entry_names.iter().any(|name| name == normalized) {
                return Err(Error::msg(format!(
                    "docker-archive {} is missing layer {layer:?} named by \
                     manifest.json. {}",
                    path.display(),
                    docker_export_remedy(path)
                )));
            }
        }
    }
    let config_name = entry.config.trim_start_matches("./").to_string();
    let config_bytes = scan
        .json_entries
        .get(&config_name)
        .cloned()
        .ok_or_else(|| {
            Error::msg(format!(
                "docker-archive {} is missing its config {config_name:?} named \
                 by manifest.json. {}",
                path.display(),
                docker_export_remedy(path)
            ))
        })?;
    Ok((entry, config_bytes))
}

/// Fully load and verify a docker-archive image. Two outer-tar passes:
/// the first reads names and JSON only so `manifest.json` can name the
/// referenced layers; the second spools exactly those layers (unreferenced
/// entries are never spooled).
fn load_docker_archive(path: &Path) -> Result<LoadedImage, Error> {
    let first = scan_docker_archive(path, None)?;
    let (entry, config_bytes) = docker_manifest_and_config(&first, path)?;
    let referenced: BTreeSet<String> = entry
        .layers
        .iter()
        .map(|layer| layer.trim_start_matches("./").to_string())
        .collect();
    let scan = scan_docker_archive(path, Some(&referenced))?;
    let identity = format!("docker-archive@sha256:{}", sha256_hex(&config_bytes));
    let (config, diff_ids) = parse_image_config(&config_bytes, "the image config")?;
    if entry.layers.len() != diff_ids.len() {
        return Err(Error::msg(format!(
            "docker-archive {} lists {} layers but the config declares {} \
             rootfs.diff_ids; the image is inconsistent. Re-export the image.",
            path.display(),
            entry.layers.len(),
            diff_ids.len()
        )));
    }
    let mut layers = Vec::new();
    for (i, layer_name) in entry.layers.iter().enumerate() {
        let normalized = layer_name.trim_start_matches("./");
        let spooled = scan.spooled.get(normalized).ok_or_else(|| {
            Error::msg(format!(
                "docker-archive {} is missing layer {layer_name:?} named by \
                 manifest.json. {}",
                path.display(),
                docker_export_remedy(path)
            ))
        })?;
        let compression = sniff_compression(spooled, &format!("layer {i} ({layer_name})"))?;
        let layer_file = LayerFile {
            path: spooled.clone(),
            compression,
            origin: format!("docker-archive layer {layer_name}"),
        };
        verify_diff_id(&layer_file, &diff_ids[i], &format!("layer {i}"))?;
        layers.push(layer_file);
    }
    Ok(LoadedImage {
        identity,
        config,
        layers,
        _spool: scan.spool,
    })
}

/// The namespaced cache identity of a local image, without layer
/// verification (manifest/config digests are still verified for oci-dir).
/// Used to find the cache directory before materialization.
pub(crate) fn local_identity(kind: LocalImageKind, path: &Path) -> Result<String, Error> {
    match kind {
        LocalImageKind::OciDir => Ok(format!(
            "oci-dir@sha256:{}",
            load_oci_metadata(path)?.manifest_digest
        )),
        LocalImageKind::DockerArchive => {
            let scan = scan_docker_archive(path, None)?;
            let (_, config_bytes) = docker_manifest_and_config(&scan, path)?;
            Ok(format!(
                "docker-archive@sha256:{}",
                sha256_hex(&config_bytes)
            ))
        }
    }
}

/// The declared run config of a local image, without layer verification.
/// Materialization (which always precedes guest execution) verifies every
/// layer before it builds a tree, and reuses only a tree built that way;
/// this only answers Entrypoint/Cmd questions early.
pub(crate) fn peek_local_config(
    kind: LocalImageKind,
    path: &Path,
) -> Result<ImageRunConfig, Error> {
    match kind {
        LocalImageKind::OciDir => Ok(load_oci_metadata(path)?.config),
        LocalImageKind::DockerArchive => {
            let scan = scan_docker_archive(path, None)?;
            let (_, config_bytes) = docker_manifest_and_config(&scan, path)?;
            Ok(parse_image_config(&config_bytes, "the image config")?.0)
        }
    }
}

/// A local image's identity and its declared run config, read from the same
/// content. `check` sees the identity before the config is read or parsed,
/// so a refusal by identity is never pre-empted by a config that does not
/// parse, and the config returned is the one that identity names: an
/// oci-dir's config blob is verified by the digest its manifest names, and a
/// docker-archive's identity is the digest of the very config bytes parsed.
pub(crate) fn bind_local_image(
    kind: LocalImageKind,
    path: &Path,
    check: impl FnOnce(&str) -> Result<(), Error>,
) -> Result<(String, ImageRunConfig), Error> {
    match kind {
        LocalImageKind::OciDir => {
            let meta = load_oci_metadata_checked(path, check)?;
            Ok((oci_dir_identity(&meta.manifest_digest), meta.config))
        }
        LocalImageKind::DockerArchive => {
            let scan = scan_docker_archive(path, None)?;
            let (_, config_bytes) = docker_manifest_and_config(&scan, path)?;
            let identity = format!("docker-archive@sha256:{}", sha256_hex(&config_bytes));
            check(&identity)?;
            let (config, _) = parse_image_config(&config_bytes, "the image config")?;
            Ok((identity, config))
        }
    }
}

// ---------------------------------------------------------------------------
// Layer application: sequential tar with whiteouts, confined to the rootfs
// ---------------------------------------------------------------------------

/// A directory whose mode/mtime are applied after every layer has streamed,
/// so later entries created inside it cannot clobber them. The path is kept
/// root-relative: the deferred pass re-runs symlink-ancestor confinement and
/// opens the directory with `openat(O_NOFOLLOW)` per component immediately
/// before touching it, so an ancestor replaced by a symlink after the entry
/// streamed cannot redirect the chmod/utimens outside the rootfs.
struct DeferredDir {
    rel: PathBuf,
    mode: u32,
    mtime_sec: u64,
    mtime_nsec: u32,
}

/// Bookkeeping shared across all layers of one materialization.
#[derive(Default)]
struct ApplyState {
    /// Entries whose layer uid/gid differed from the invoking user's and so
    /// were flattened by construction (Hermit creates them unprivileged).
    flattened: usize,
    /// Device entries skipped under `dev/`.
    skipped_devices: usize,
    /// Total payload bytes written, against [`MAX_TOTAL_EXPANDED_BYTES`].
    expanded_total: u64,
    deferred_dirs: Vec<DeferredDir>,
}

/// The mode of every directory Hermit makes to hold layer bytes (the layer
/// copies' spool and the docker-archive spool): the owner alone.
fn private_dir_permissions() -> std::fs::Permissions {
    use std::os::unix::fs::PermissionsExt;
    std::fs::Permissions::from_mode(0o700)
}

/// Refuses `dir` unless it is a real directory (not a symlink), owned by the
/// invoking user, with no group or other permission bits: the only kind of
/// directory Hermit keeps an image's layer bytes in. The check reads the
/// opened directory (`fstat`), so a name swapped after the open cannot pass
/// for it.
fn require_private_dir(dir: &Path) -> Result<(), Error> {
    use std::os::unix::fs::MetadataExt;
    use std::os::unix::fs::OpenOptionsExt;
    let opened = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(dir)
        .with_context(|| format!("Failed to open the layer directory {}", dir.display()))?;
    let meta = opened
        .metadata()
        .with_context(|| format!("Failed to inspect the layer directory {}", dir.display()))?;
    let (uid, _) = my_ids();
    if !meta.is_dir() || meta.uid() != uid || meta.mode() & 0o077 != 0 {
        return Err(Error::msg(format!(
            "the layer directory {} is not private (mode {:o}, owner uid {}): Hermit keeps \
             an image's layer bytes only in a directory that the invoking user (uid {uid}) \
             alone can enter, so no other user can read or change them",
            dir.display(),
            meta.mode() & 0o7777,
            meta.uid()
        )));
    }
    Ok(())
}

/// Creates `path`, which must not exist yet, readable and writable by its
/// owner alone (mode 0600), and checks that mode on the opened file.
fn create_private_file(path: &Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::MetadataExt;
    use std::os::unix::fs::OpenOptionsExt;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    let mode = file.metadata()?.mode();
    if mode & 0o077 != 0 {
        return Err(std::io::Error::other(format!(
            "{} was created with mode {:o}, not owner-only",
            path.display(),
            mode & 0o7777
        )));
    }
    Ok(file)
}

/// The name prefix of the private spool directories that hold an OCI
/// image's layer copies ([`verify_oci_layers`]).
const LAYER_SPOOL_PREFIX: &str = "hermit-oci-layers-";

/// A reader that never yields more than `remaining` bytes: once they have
/// been read it probes for one more and, if there is one, fails instead of
/// returning it. A copy written from it therefore never holds more than the
/// bound, even when the source keeps growing.
struct ReadBound<R: Read> {
    inner: R,
    remaining: u64,
    exceeded: bool,
}

impl<R: Read> Read for ReadBound<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.remaining == 0 {
            let mut probe = [0u8; 1];
            return match self.inner.read(&mut probe)? {
                0 => Ok(0),
                _ => {
                    self.exceeded = true;
                    Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "more bytes than the manifest declares",
                    ))
                }
            };
        }
        let cap = usize::try_from(self.remaining.min(buf.len() as u64)).unwrap_or(buf.len());
        let read = self.inner.read(&mut buf[..cap])?;
        self.remaining -= read as u64;
        Ok(read)
    }
}

/// Apply every layer of `image` onto `rootfs`, base first, then fix up
/// directory modes/mtimes. Logs the uid/gid flattening count and any skipped
/// device entries.
pub(crate) fn apply_layers(image: &LoadedImage, rootfs: &Path) -> Result<(), Error> {
    let mut state = ApplyState::default();
    for layer in &image.layers {
        // Every layer of a loaded image is a file only Hermit wrote, in a
        // private spool: an OCI layer's copy, written by the one read that
        // verified the image's blob, or a docker-archive layer spooled when
        // the archive was loaded and verified. It is opened once, and both
        // passes read that one descriptor from its first byte. Neither pass
        // hashes it again: the verification that wrote it is the one hash
        // (re-hashing an owner-only file guards it against nobody who could
        // not equally change the published tree).
        let input = std::fs::File::open(&layer.path)
            .with_context(|| format!("Failed to open layer {}", layer.path.display()))?;
        // Two passes per layer, matching the podman-store path
        // (`image::apply_overlay_layer` applies whiteouts before copying
        // payload): whiteouts act on the lower-layer tree only.
        apply_layer_stream(
            layer_stream(&input, layer)?,
            rootfs,
            &layer.origin,
            &mut state,
            true,
        )?;
        #[cfg(test)]
        test_seam::between_passes(&layer.path);
        apply_layer_stream(
            layer_stream(&input, layer)?,
            rootfs,
            &layer.origin,
            &mut state,
            false,
        )?;
    }
    for dir in &state.deferred_dirs {
        // Re-run confinement at touch time: an ancestor may have been
        // replaced by a symlink by a later entry. open_dir_nofollow then
        // pins the directory by fd so the chmod/utimens cannot be
        // redirected either.
        ensure_no_symlink_ancestors(rootfs, &dir.rel, "deferred directory metadata")?;
        let dest = rootfs.join(&dir.rel);
        match std::fs::symlink_metadata(&dest) {
            Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => {}
            // Deleted or replaced by a later layer/entry: stale, drop it.
            Ok(_) => continue,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => {
                return Err(Error::from(e).context(format!("Failed to inspect {}", dest.display())));
            }
        }
        let fd_file = open_dir_nofollow(rootfs, &dir.rel)?;
        set_mode_fd(&fd_file, dir.mode, &dest)?;
        set_mtime_fd(&fd_file, dir.mtime_sec, dir.mtime_nsec, &dest)?;
    }
    if state.flattened > 0 {
        tracing::info!(
            "Image layers carried non-invoking-user uid/gid on {} entries; \
             ownership flattened to the invoking user (uid/gid are not \
             preserved by local image materialization)",
            state.flattened
        );
    }
    if state.skipped_devices > 0 {
        tracing::info!(
            "Skipped {} device entries under /dev in image layers; Hermit \
             binds its own device nodes",
            state.skipped_devices
        );
    }
    Ok(())
}

fn my_ids() -> (u32, u32) {
    // SAFETY: getuid/getgid always succeed.
    unsafe { (libc::getuid(), libc::getgid()) }
}

fn set_mode(path: &Path, mode: u32) -> Result<(), Error> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode & 0o7777))
        .with_context(|| format!("Failed to set mode {mode:o} on {}", path.display()))
}

fn timespecs(sec: u64, nsec: u32) -> [libc::timespec; 2] {
    let secs = libc::time_t::try_from(sec).unwrap_or(libc::time_t::MAX);
    let nsecs = libc::c_long::from(nsec.min(999_999_999));
    [
        libc::timespec {
            tv_sec: secs,
            tv_nsec: nsecs,
        },
        libc::timespec {
            tv_sec: secs,
            tv_nsec: nsecs,
        },
    ]
}

/// Set atime=mtime to `sec`+`nsec`. Tar carries no separate atime; the
/// subsecond part comes from a PAX `mtime` record when present. (The
/// `filetime` crate is only a transitive lockfile entry, not a direct
/// dependency of this crate, so the libc calls the code already used carry
/// the nanoseconds.)
fn set_mtime(path: &Path, sec: u64, nsec: u32, follow: bool) -> Result<(), Error> {
    use std::os::unix::ffi::OsStrExt;
    let c_path = std::ffi::CString::new(path.as_os_str().as_bytes())
        .with_context(|| format!("path {} contains a NUL byte", path.display()))?;
    let times = timespecs(sec, nsec);
    let flags = if follow { 0 } else { libc::AT_SYMLINK_NOFOLLOW };
    // SAFETY: c_path is a valid C string; times points to two timespecs.
    let ret = unsafe { libc::utimensat(libc::AT_FDCWD, c_path.as_ptr(), times.as_ptr(), flags) };
    if ret != 0 {
        return Err(Error::from(std::io::Error::last_os_error())
            .context(format!("Failed to set mtime on {}", path.display())));
    }
    Ok(())
}

/// Open `rootfs/rel` as a directory without following any symlink component,
/// walking `openat(O_NOFOLLOW|O_DIRECTORY)` from the rootfs fd. Refuses by
/// name when a component is a symlink (`ELOOP`).
fn open_dir_nofollow(rootfs: &Path, rel: &Path) -> Result<std::fs::File, Error> {
    use std::os::fd::AsRawFd;
    use std::os::fd::FromRawFd;
    use std::os::unix::ffi::OsStrExt;
    fn open_one(parent: &std::fs::File, name: &std::ffi::OsStr) -> Result<std::fs::File, Error> {
        let c_name = std::ffi::CString::new(name.as_bytes())
            .with_context(|| format!("path component {name:?} contains a NUL byte"))?;
        // SAFETY: parent is a live directory fd; c_name is a valid C string.
        let fd = unsafe {
            libc::openat(
                parent.as_raw_fd(),
                c_name.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::ELOOP) {
                return Err(Error::msg(format!(
                    "symlink ancestor in deferred directory metadata: \
                     component {name:?} is a symlink, and setting directory \
                     metadata through it could escape the image root. \
                     Re-export the image without entries beneath symlinks."
                )));
            }
            return Err(
                Error::from(err).context(format!("Failed to open directory component {name:?}"))
            );
        }
        // SAFETY: fd is a fresh owned descriptor from openat.
        Ok(unsafe { std::fs::File::from_raw_fd(fd) })
    }
    let mut current = std::fs::File::open(rootfs)
        .with_context(|| format!("Failed to open rootfs {}", rootfs.display()))?;
    for component in rel.components() {
        let Component::Normal(part) = component else {
            continue;
        };
        current = open_one(&current, part)?;
    }
    Ok(current)
}

fn set_mode_fd(file: &std::fs::File, mode: u32, shown: &Path) -> Result<(), Error> {
    use std::os::fd::AsRawFd;
    // SAFETY: file is a live fd for the directory being chmod'ed.
    let ret = unsafe { libc::fchmod(file.as_raw_fd(), (mode & 0o7777) as libc::mode_t) };
    if ret != 0 {
        return Err(
            Error::from(std::io::Error::last_os_error()).context(format!(
                "Failed to set mode {mode:o} on {}",
                shown.display()
            )),
        );
    }
    Ok(())
}

fn set_mtime_fd(file: &std::fs::File, sec: u64, nsec: u32, shown: &Path) -> Result<(), Error> {
    use std::os::fd::AsRawFd;
    let times = timespecs(sec, nsec);
    // SAFETY: file is a live fd; times points to two timespecs.
    let ret = unsafe { libc::futimens(file.as_raw_fd(), times.as_ptr()) };
    if ret != 0 {
        return Err(Error::from(std::io::Error::last_os_error())
            .context(format!("Failed to set mtime on {}", shown.display())));
    }
    Ok(())
}

/// Reduce a tar entry path to a rootfs-relative path, refusing `..`
/// traversal by name. A single leading `/` is the image root itself
/// (docker layer convention, and what the Nix streamer emits), so it
/// is skipped while rebuilding from normal components; the result is
/// never handed to `Path::join` unreduced, where an absolute path
/// would discard the rootfs base. An empty result is the root itself.
/// Symlink targets do not pass through here: they stay verbatim
/// absolute guest paths. Hardlink targets stay strict in
/// [`normalize_hardlink_target`].
fn normalize_entry_path(path: &Path, origin: &str) -> Result<PathBuf, Error> {
    let mut out = PathBuf::new();
    let mut first = true;
    for component in path.components() {
        match component {
            Component::Normal(part) => out.push(part),
            Component::CurDir => {}
            Component::RootDir if first => {}
            Component::ParentDir => {
                return Err(Error::msg(format!(
                    "path traversal in {origin}: entry {path:?} contains \
                     \"../\", which would escape the image root. Re-export the \
                     image with confined relative paths."
                )));
            }
            Component::RootDir | Component::Prefix(_) => {
                return Err(Error::msg(format!(
                    "absolute path in {origin}: entry {path:?} is not relative \
                     to the image root. Re-export the image with relative \
                     layer paths."
                )));
            }
        }
        first = false;
    }
    Ok(out)
}

/// Refuse to write `rootfs/rel` when any existing ancestor of `rel` (above its
/// final component) is a symlink: following it would write outside the rootfs
/// wherever the link points.
fn ensure_no_symlink_ancestors(rootfs: &Path, rel: &Path, origin: &str) -> Result<(), Error> {
    let mut current = rootfs.to_path_buf();
    let mut shown = PathBuf::new();
    let components: Vec<_> = rel.components().collect();
    for component in components.iter().take(components.len().saturating_sub(1)) {
        let Component::Normal(part) = component else {
            continue;
        };
        current.push(part);
        shown.push(part);
        match std::fs::symlink_metadata(&current) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(Error::msg(format!(
                    "symlink ancestor in {origin}: {shown:?} is a symlink, and \
                     writing {rel:?} through it could escape the image root. \
                     Re-export the image without entries beneath symlinks."
                )));
            }
            Ok(meta) if !meta.is_dir() => {
                return Err(Error::msg(format!(
                    "in {origin}: ancestor {shown:?} of {rel:?} is not a \
                     directory, so the entry cannot be created. Re-export \
                     the image with a consistent tree."
                )));
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(
                    Error::from(e).context(format!("Failed to inspect {}", current.display()))
                );
            }
        }
    }
    Ok(())
}

/// Remove whatever is at `path` (file, symlink, or whole directory tree).
fn remove_existing(path: &Path) -> Result<(), Error> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => {
            // A directory from an earlier entry may carry a restrictive
            // deferred mode only after the final pass, so removal here still
            // works as the owner.
            std::fs::remove_dir_all(path)
                .with_context(|| format!("Failed to remove directory {}", path.display()))
        }
        Ok(_) => std::fs::remove_file(path)
            .with_context(|| format!("Failed to remove {}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(Error::from(e).context(format!("Failed to inspect {}", path.display()))),
    }
}

/// Ensure `rootfs/rel`'s parent directory chain exists as real directories.
/// A parent created here only implicitly (no explicit tar entry) gets
/// deterministic deferred metadata — mode `0o755`, mtime `0` — instead of
/// the host umask and wall clock; a later explicit directory entry for the
/// same path pushes its own deferred record after this one and wins.
fn ensure_parent_dirs(
    rootfs: &Path,
    rel: &Path,
    origin: &str,
    state: &mut ApplyState,
) -> Result<PathBuf, Error> {
    ensure_no_symlink_ancestors(rootfs, rel, origin)?;
    let mut current = rootfs.to_path_buf();
    let mut current_rel = PathBuf::new();
    if let Some(parent) = rel.parent() {
        for component in parent.components() {
            let Component::Normal(part) = component else {
                continue;
            };
            current.push(part);
            current_rel.push(part);
            match std::fs::symlink_metadata(&current) {
                Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => {}
                Ok(_) => {
                    // ensure_no_symlink_ancestors already refused symlink
                    // and non-directory ancestors by name.
                    return Err(Error::msg(format!(
                        "in {origin}: ancestor {current_rel:?} of {rel:?} is \
                         not a directory, so the entry cannot be created. \
                         Re-export the image with a consistent tree."
                    )));
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    std::fs::create_dir(&current).with_context(|| {
                        format!("Failed to create directory {}", current.display())
                    })?;
                    set_mode(&current, 0o755)?;
                    state.deferred_dirs.push(DeferredDir {
                        rel: current_rel.clone(),
                        mode: 0o755,
                        mtime_sec: 0,
                        mtime_nsec: 0,
                    });
                }
                Err(e) => {
                    return Err(
                        Error::from(e).context(format!("Failed to inspect {}", current.display()))
                    );
                }
            }
        }
    }
    Ok(rootfs.join(rel))
}

/// Apply an overlay whiteout named `.wh.<name>` (or the opaque marker) found
/// at rootfs-relative `rel`. The whiteout target must be exactly one
/// ordinary filename component: a target of `.` or `..` (from `.wh..` /
/// `.wh...`, including at the image root) would name the containing
/// directory itself or escape the rootfs to its parent, so it is refused
/// by name and nothing is removed. Removal therefore never targets the
/// rootfs itself or anything above it.
fn apply_whiteout(rootfs: &Path, rel: &Path, name: &str, origin: &str) -> Result<(), Error> {
    let parent_rel = rel.parent().map(Path::to_path_buf).unwrap_or_default();
    if name == ".wh..wh..opq" {
        // rel's final component is the marker itself, so ancestors of rel
        // here means the chain above the directory being made opaque.
        ensure_no_symlink_ancestors(rootfs, rel, origin)?;
        let dir = rootfs.join(&parent_rel);
        if dir.is_dir() && !dir.is_symlink() {
            for child in std::fs::read_dir(&dir)
                .with_context(|| format!("Failed to read directory {}", dir.display()))?
            {
                remove_existing(&child?.path())?;
            }
        }
        return Ok(());
    }
    let Some(target_name) = name.strip_prefix(".wh.") else {
        return Ok(());
    };
    let is_plain_component = {
        let mut components = Path::new(target_name).components();
        matches!(components.next(), Some(Component::Normal(_))) && components.next().is_none()
    };
    if !is_plain_component || target_name.contains('\0') {
        return Err(Error::msg(format!(
            "refusing whiteout {rel:?} in {origin}: its target {target_name:?} \
             is not a plain filename (a whiteout may only delete one named \
             entry in its own directory, never \".\" or \"..\"). Re-export \
             the image without this whiteout."
        )));
    }
    let target_rel = parent_rel.join(target_name);
    if target_rel.as_os_str().is_empty() {
        return Err(Error::msg(format!(
            "refusing whiteout {rel:?} in {origin}: it would delete the \
             image root itself. Re-export the image without this whiteout."
        )));
    }
    // Check the chain above the deleted entry (deleting the entry itself,
    // symlink or not, never follows it).
    ensure_no_symlink_ancestors(rootfs, &target_rel, origin)?;
    remove_existing(&rootfs.join(&target_rel))
}

/// Parse a PAX `mtime` value (`<sec>[.<fraction>]`) into `(sec, nsec)`,
/// preserving subsecond precision to nanoseconds.
fn parse_pax_mtime(value: &str) -> Option<(u64, u32)> {
    let (sec, frac) = match value.split_once('.') {
        Some((sec, frac)) => (sec, frac),
        None => (value, ""),
    };
    let sec: u64 = sec.parse().ok()?;
    if !frac.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let mut digits = String::from(&frac[..frac.len().min(9)]);
    while digits.len() < 9 {
        digits.push('0');
    }
    let nsec: u32 = if digits.is_empty() {
        0
    } else {
        digits.parse().ok()?
    };
    Some((sec, nsec))
}

/// Metadata collected from one entry's PAX extensions: its `user.*`
/// xattrs and its optional `mtime` override as `(sec, nsec)`.
type PaxMetadata = (Vec<(String, Vec<u8>)>, Option<(u64, u32)>);

/// Collect an entry's pax-derived metadata: its `user.*` xattrs (refusing
/// any other xattr namespace by name: unprivileged materialization cannot
/// set `security.*`/`trusted.*`, and silently dropping a capability xattr
/// would change what the guest runs) and its optional PAX `mtime`
/// override, which is where subsecond mtimes live.
fn collect_pax<R: Read>(
    entry: &mut tar::Entry<'_, R>,
    rel: &Path,
    origin: &str,
) -> Result<PaxMetadata, Error> {
    let mut xattrs = Vec::new();
    let mut mtime = None;
    let extensions = entry.pax_extensions().map_err(|e| {
        Error::from(e).context(format!("corrupt pax extensions for {rel:?} in {origin}"))
    })?;
    let Some(extensions) = extensions else {
        return Ok((xattrs, mtime));
    };
    for extension in extensions {
        let extension = extension.map_err(|e| {
            Error::from(e).context(format!("corrupt pax extensions for {rel:?} in {origin}"))
        })?;
        let Ok(key) = extension.key() else {
            continue;
        };
        if key == "mtime" {
            if let Ok(value) = extension.value() {
                mtime = parse_pax_mtime(value);
            }
            continue;
        }
        let Some(name) = key.strip_prefix("SCHILY.xattr.") else {
            continue;
        };
        if !name.starts_with("user.") {
            return Err(Error::msg(format!(
                "refusing non-user.* xattr {name:?} on {rel:?} in {origin}: \
                 only user.* extended attributes can be materialized \
                 unprivileged. Re-export the image without the {name:?} \
                 attribute."
            )));
        }
        xattrs.push((name.to_string(), extension.value_bytes().to_vec()));
    }
    Ok((xattrs, mtime))
}

fn apply_xattrs(path: &Path, xattrs: &[(String, Vec<u8>)]) -> Result<(), Error> {
    use std::os::unix::ffi::OsStrExt;
    if xattrs.is_empty() {
        return Ok(());
    }
    let c_path = std::ffi::CString::new(path.as_os_str().as_bytes())
        .with_context(|| format!("path {} contains a NUL byte", path.display()))?;
    for (name, value) in xattrs {
        let c_name = std::ffi::CString::new(name.as_bytes())
            .with_context(|| format!("xattr name {name:?} contains a NUL byte"))?;
        // SAFETY: both C strings outlive the call; value is a byte buffer.
        let ret = unsafe {
            libc::lsetxattr(
                c_path.as_ptr(),
                c_name.as_ptr(),
                value.as_ptr().cast(),
                value.len(),
                0,
            )
        };
        if ret != 0 {
            return Err(
                Error::from(std::io::Error::last_os_error()).context(format!(
                    "Failed to set xattr {name:?} on {}",
                    path.display()
                )),
            );
        }
    }
    Ok(())
}

fn make_fifo(path: &Path, mode: u32) -> Result<(), Error> {
    use std::os::unix::ffi::OsStrExt;
    let c_path = std::ffi::CString::new(path.as_os_str().as_bytes())
        .with_context(|| format!("path {} contains a NUL byte", path.display()))?;
    // SAFETY: c_path is a valid C string.
    let ret = unsafe { libc::mkfifo(c_path.as_ptr(), (mode & 0o7777) as libc::mode_t) };
    if ret != 0 {
        return Err(Error::from(std::io::Error::last_os_error())
            .context(format!("Failed to create FIFO {}", path.display())));
    }
    Ok(())
}

/// Apply one pass of one layer's tar stream onto `rootfs`. With
/// `whiteouts_only`, only whiteout instructions are applied (against the
/// pre-layer tree); otherwise only payload entries are applied, in stream
/// order. See [`apply_layers`] for why a layer takes both passes.
fn apply_layer_stream<R: Read>(
    reader: R,
    rootfs: &Path,
    origin: &str,
    state: &mut ApplyState,
    whiteouts_only: bool,
) -> Result<(), Error> {
    let (my_uid, my_gid) = my_ids();
    let mut archive = tar::Archive::new(reader);
    let entries = archive
        .entries()
        .map_err(|e| tune_layer_read_error(e, origin))?;
    for entry in entries {
        let mut entry = entry.map_err(|e| tune_layer_read_error(e, origin))?;
        let header = entry.header().clone();
        let raw_path = entry.path().map_err(|e| {
            Error::from(e).context(format!("unreadable tar entry path in {origin}"))
        })?;
        let rel = normalize_entry_path(&raw_path, origin)?;
        let mode = header.mode().unwrap_or(0o644);
        // Overlay whiteouts are instructions, not files. They apply in the
        // first pass only, against the lower-layer tree.
        let is_whiteout = rel
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|name| name.starts_with(".wh."));
        if whiteouts_only {
            if is_whiteout {
                let name = rel
                    .file_name()
                    .and_then(|n| n.to_str())
                    .expect("whiteout name checked above");
                // `name` borrows `rel`; copy it out before the call.
                let name = name.to_string();
                apply_whiteout(rootfs, &rel, &name, origin)?;
            }
            continue;
        }
        if is_whiteout {
            continue;
        }
        // Count ownership flattening once, in the payload pass.
        if (header.uid().unwrap_or(0) as u32) != my_uid
            || (header.gid().unwrap_or(0) as u32) != my_gid
        {
            state.flattened += 1;
        }
        if rel.as_os_str().is_empty() {
            // The root directory entry: finish_materialized_rootfs sets the
            // root mode, matching the store path.
            continue;
        }
        let (xattrs, pax_mtime) = collect_pax(&mut entry, &rel, origin)?;
        let (mtime_sec, mtime_nsec) = pax_mtime.unwrap_or((header.mtime().unwrap_or(0), 0));
        let entry_type = header.entry_type();
        if entry_type.is_dir() {
            let dest = ensure_parent_dirs(rootfs, &rel, origin, state)?;
            if let Ok(meta) = std::fs::symlink_metadata(&dest)
                && (!meta.is_dir() || meta.file_type().is_symlink())
            {
                remove_existing(&dest)?;
            }
            std::fs::create_dir_all(&dest)
                .with_context(|| format!("Failed to create directory {}", dest.display()))?;
            apply_xattrs(&dest, &xattrs)?;
            state.deferred_dirs.push(DeferredDir {
                rel: rel.clone(),
                mode,
                mtime_sec,
                mtime_nsec,
            });
        } else if entry_type.is_file() || entry_type == tar::EntryType::Continuous {
            let dest = ensure_parent_dirs(rootfs, &rel, origin, state)?;
            remove_existing(&dest)?;
            // The total quota bounds the write, as for a docker-archive
            // spool: a file declaring more than what is left of it is refused
            // before it is created, and the copy never writes past it.
            let quota = total_quota();
            let remaining = quota.saturating_sub(state.expanded_total);
            let refuse = |dest: &Path| {
                #[cfg(test)]
                test_seam::quota_refused(dest);
                let _ = dest;
                Error::msg(format!(
                    "total expanded size of the image exceeds the \
                     {quota}-byte quota at {rel:?} in \
                     {origin}; refusing the image. Re-export it with \
                     smaller layers."
                ))
            };
            if header.size().unwrap_or(0) > remaining {
                return Err(refuse(&dest));
            }
            let mut out = std::fs::File::create(&dest)
                .with_context(|| format!("Failed to create {}", dest.display()))?;
            let mut bounded = ReadBound {
                inner: &mut entry,
                remaining,
                exceeded: false,
            };
            let written = match std::io::copy(&mut bounded, &mut out) {
                Ok(written) => written,
                Err(_) if bounded.exceeded => return Err(refuse(&dest)),
                Err(e) => return Err(tune_layer_read_error_ctx(e, origin, &rel)),
            };
            state.expanded_total = state.expanded_total.saturating_add(written);
            drop(out);
            set_mode(&dest, mode)?;
            set_mtime(&dest, mtime_sec, mtime_nsec, true)?;
            apply_xattrs(&dest, &xattrs)?;
        } else if entry_type == tar::EntryType::Symlink {
            let target = entry
                .link_name()
                .map_err(|e| Error::from(e).context(format!("Unreadable link in {origin}")))?
                .ok_or_else(|| Error::msg(format!("symlink {rel:?} in {origin} has no target")))?;
            let dest = ensure_parent_dirs(rootfs, &rel, origin, state)?;
            remove_existing(&dest)?;
            std::os::unix::fs::symlink(&target, &dest)
                .with_context(|| format!("Failed to create symlink {}", dest.display()))?;
            set_mtime(&dest, mtime_sec, mtime_nsec, false)?;
            apply_xattrs(&dest, &xattrs)?;
        } else if entry_type == tar::EntryType::Link {
            let target = entry
                .link_name()
                .map_err(|e| Error::from(e).context(format!("Unreadable link in {origin}")))?
                .ok_or_else(|| Error::msg(format!("hardlink {rel:?} in {origin} has no target")))?;
            let target_rel = normalize_hardlink_target(&target, &rel, origin)?;
            ensure_no_symlink_ancestors(rootfs, &target_rel, origin)?;
            let source = rootfs.join(&target_rel);
            match std::fs::symlink_metadata(&source) {
                Ok(meta) if meta.is_file() && !meta.file_type().is_symlink() => {}
                _ => {
                    return Err(Error::msg(format!(
                        "hardlink {rel:?} in {origin} targets {target:?}, which \
                         is not a regular file materialized from an earlier \
                         entry. Re-export the image with the target present."
                    )));
                }
            }
            let dest = ensure_parent_dirs(rootfs, &rel, origin, state)?;
            remove_existing(&dest)?;
            std::fs::hard_link(&source, &dest).with_context(|| {
                format!(
                    "Failed to hardlink {} to {}",
                    dest.display(),
                    source.display()
                )
            })?;
        } else if entry_type == tar::EntryType::Fifo {
            let dest = ensure_parent_dirs(rootfs, &rel, origin, state)?;
            remove_existing(&dest)?;
            make_fifo(&dest, mode)?;
            set_mtime(&dest, mtime_sec, mtime_nsec, true)?;
            apply_xattrs(&dest, &xattrs)?;
        } else if entry_type == tar::EntryType::Char || entry_type == tar::EntryType::Block {
            let under_dev = rel
                .components()
                .next()
                .is_some_and(|c| c == Component::Normal(std::ffi::OsStr::new("dev")))
                && rel.components().count() > 1;
            if under_dev {
                // Never write through a symlinked dev/ on the way, either;
                // the entry is skipped, but a hostile tree must not be able
                // to make even the skip touch outside paths.
                ensure_no_symlink_ancestors(rootfs, &rel, origin)?;
                tracing::info!(
                    "Skipping device entry {rel:?} in {origin}; Hermit binds \
                     its own /dev nodes"
                );
                state.skipped_devices += 1;
            } else {
                return Err(Error::msg(format!(
                    "device entry {rel:?} outside /dev in {origin}: device \
                     nodes are only permitted (and skipped) under /dev, where \
                     Hermit binds its own. Re-export the image without device \
                     entries outside /dev."
                )));
            }
        } else {
            return Err(Error::msg(format!(
                "unsupported tar entry type {entry_type:?} for {rel:?} in \
                 {origin}. Re-export the image with ordinary file, \
                 directory, symlink, hardlink, and FIFO entries."
            )));
        }
    }
    Ok(())
}

/// A hardlink target must be an in-root relative path with no escape.
/// Unlike entry names, targets stay strict: an absolute target is
/// refused here even though entry paths map a leading `/` to the root.
fn normalize_hardlink_target(target: &Path, rel: &Path, origin: &str) -> Result<PathBuf, Error> {
    if matches!(
        target.components().next(),
        Some(Component::RootDir | Component::Prefix(_))
    ) {
        return Err(Error::msg(format!(
            "escaping hardlink {rel:?} in {origin}: target {target:?} is not \
             an in-root relative path. Only hardlinks to files inside the \
             image root are supported; re-export the image without it."
        )));
    }
    match normalize_entry_path(target, origin) {
        Ok(p) if !p.as_os_str().is_empty() => Ok(p),
        _ => Err(Error::msg(format!(
            "escaping hardlink {rel:?} in {origin}: target {target:?} is not \
             an in-root relative path. Only hardlinks to files inside the \
             image root are supported; re-export the image without it."
        ))),
    }
}

fn tune_layer_read_error(e: std::io::Error, origin: &str) -> Error {
    Error::from(e).context(format!(
        "failed to read layer tar from {origin}: the layer is truncated or \
         corrupt (or its gzip stream is corrupt). Re-export the image."
    ))
}

fn tune_layer_read_error_ctx(e: std::io::Error, origin: &str, rel: &Path) -> Error {
    Error::from(e).context(format!(
        "failed to read {rel:?} from {origin}: the layer is truncated or \
         corrupt (or its gzip stream is corrupt). Re-export the image."
    ))
}

/// A tar of regular files (mode 0644, mtime 0), for test layouts.
#[cfg(test)]
pub(crate) fn test_tar(files: &[(&str, &[u8])]) -> Vec<u8> {
    let mut builder = tar::Builder::new(Vec::new());
    for (path, data) in files {
        let mut header = tar::Header::new_ustar();
        header.set_path(path).unwrap();
        header.set_size(data.len() as u64);
        header.set_mode(0o644);
        header.set_mtime(0);
        header.set_entry_type(tar::EntryType::Regular);
        header.set_cksum();
        builder.append(&header, *data).unwrap();
    }
    builder.into_inner().unwrap()
}

/// One layer of a test OCI layout: its uncompressed tar, stored gzipped or
/// as is.
#[cfg(test)]
pub(crate) struct TestOciLayer {
    pub(crate) tar: Vec<u8>,
    pub(crate) gzip: bool,
}

/// A deliberate inconsistency in a test OCI layout. The layout is otherwise
/// whole: its index, manifest and config verify, so only layer verification
/// can find the fault.
#[cfg(test)]
#[derive(Clone, Copy)]
pub(crate) enum TestOciFault {
    None,
    /// The config names a wrong diff_id for this layer.
    DiffId(usize),
    /// The manifest declares one byte too many for this layer's blob.
    Size(usize),
}

/// What [`write_test_oci_layout`] wrote.
#[cfg(test)]
pub(crate) struct TestOciLayout {
    /// Each layer's stored blob, in layer order.
    pub(crate) blobs: Vec<PathBuf>,
    /// The stored bytes of every layer blob.
    pub(crate) stored_bytes: u64,
    /// The uncompressed tar bytes of every gzipped layer.
    pub(crate) gzip_tar_bytes: u64,
}

/// Write a linux/amd64 OCI layout of `layers` at `dir`, with `fault` in it.
#[cfg(test)]
pub(crate) fn write_test_oci_layout(
    dir: &Path,
    layers: &[TestOciLayer],
    fault: TestOciFault,
) -> TestOciLayout {
    use std::io::Write;
    let blobs_dir = dir.join("blobs").join("sha256");
    std::fs::create_dir_all(&blobs_dir).unwrap();
    std::fs::write(dir.join("oci-layout"), br#"{"imageLayoutVersion":"1.0.0"}"#).unwrap();
    let write_blob = |bytes: &[u8]| -> (String, PathBuf) {
        let hex = sha256_hex(bytes);
        let path = blobs_dir.join(&hex);
        std::fs::write(&path, bytes).unwrap();
        (hex, path)
    };
    let mut layout = TestOciLayout {
        blobs: Vec::new(),
        stored_bytes: 0,
        gzip_tar_bytes: 0,
    };
    let mut descriptors = Vec::new();
    let mut diff_ids = Vec::new();
    for (i, layer) in layers.iter().enumerate() {
        let stored = if layer.gzip {
            let mut encoder =
                flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
            encoder.write_all(&layer.tar).unwrap();
            layout.gzip_tar_bytes += layer.tar.len() as u64;
            encoder.finish().unwrap()
        } else {
            layer.tar.clone()
        };
        let (hex, path) = write_blob(&stored);
        layout.stored_bytes += stored.len() as u64;
        layout.blobs.push(path);
        let size = match fault {
            TestOciFault::Size(at) if at == i => stored.len() as u64 + 1,
            _ => stored.len() as u64,
        };
        let media_type = if layer.gzip {
            "application/vnd.oci.image.layer.v1.tar+gzip"
        } else {
            "application/vnd.oci.image.layer.v1.tar"
        };
        descriptors.push(serde_json::json!({
            "mediaType": media_type,
            "digest": format!("sha256:{hex}"),
            "size": size,
        }));
        let diff_id = match fault {
            TestOciFault::DiffId(at) if at == i => sha256_hex(b"not this layer's tar"),
            _ => sha256_hex(&layer.tar),
        };
        diff_ids.push(format!("sha256:{diff_id}"));
    }
    let config = serde_json::to_vec(&serde_json::json!({
        "architecture": "amd64",
        "os": "linux",
        "config": {},
        "rootfs": {"type": "layers", "diff_ids": diff_ids},
    }))
    .unwrap();
    let (config_hex, _) = write_blob(&config);
    let manifest = serde_json::to_vec(&serde_json::json!({
        "schemaVersion": 2,
        "mediaType": "application/vnd.oci.image.manifest.v1+json",
        "config": {
            "mediaType": "application/vnd.oci.image.config.v1+json",
            "digest": format!("sha256:{config_hex}"),
            "size": config.len(),
        },
        "layers": descriptors,
    }))
    .unwrap();
    let (manifest_hex, _) = write_blob(&manifest);
    let index = serde_json::to_vec(&serde_json::json!({
        "schemaVersion": 2,
        "manifests": [{
            "mediaType": "application/vnd.oci.image.manifest.v1+json",
            "digest": format!("sha256:{manifest_hex}"),
            "size": manifest.len(),
        }],
    }))
    .unwrap();
    std::fs::write(dir.join("index.json"), index).unwrap();
    layout
}

/// Test-only hooks, so a test can act at a point it could not otherwise
/// reach in time: between a layer's two application passes (to replace the
/// file it was opened from), when an OCI layer's verifying read has written
/// its copy (to see how much was written before a refusal removes it), at a
/// refusal at a quota (to see what was written of the file being written),
/// and between the negative check of a final cache entry and its clearing,
/// by a publish (not ready) or by prune (not live), to act as a concurrent
/// materializer there. A test may also lower the total quota, make the next
/// cache directory scans fail, or hold its own cache root in place of the
/// user's. Each hook is per thread and lasts until its guard is dropped. Not
/// compiled outside tests.
#[cfg(test)]
pub(crate) mod test_seam {
    use std::cell::Cell;
    use std::cell::RefCell;
    use std::path::Path;
    use std::path::PathBuf;

    type Hook = Box<dyn FnMut(&Path)>;

    thread_local! {
        static BETWEEN_PASSES: RefCell<Option<Hook>> = const { RefCell::new(None) };
        static COPY_WRITTEN: RefCell<Option<Hook>> = const { RefCell::new(None) };
        static QUOTA_REFUSED: RefCell<Option<Hook>> = const { RefCell::new(None) };
        static BEFORE_CLEAR: RefCell<Option<Hook>> = const { RefCell::new(None) };
        static TOTAL_QUOTA: Cell<Option<u64>> = const { Cell::new(None) };
        static SCAN_FAILURES: Cell<u32> = const { Cell::new(0) };
        static CACHE_ROOT: RefCell<Option<PathBuf>> = const { RefCell::new(None) };
    }

    /// Calls `hook` with the layer file's path after each layer's first pass
    /// on this thread, until the returned guard is dropped.
    pub(crate) fn between_passes_hook(hook: impl FnMut(&Path) + 'static) -> Guard {
        BETWEEN_PASSES.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
        Guard(|| BETWEEN_PASSES.with(|slot| *slot.borrow_mut() = None))
    }

    /// Calls `hook` with an OCI layer copy's path once the verifying read
    /// that writes it has ended, before any refusal, on this thread, until
    /// the returned guard is dropped.
    pub(crate) fn copy_written_hook(hook: impl FnMut(&Path) + 'static) -> Guard {
        COPY_WRITTEN.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
        Guard(|| COPY_WRITTEN.with(|slot| *slot.borrow_mut() = None))
    }

    /// Calls `hook` with the path of the file being written (a
    /// docker-archive layer's spool file, an OCI layer's copy, or a layer
    /// file in the rootfs) when it is refused at a quota on this thread,
    /// until the returned guard is dropped.
    pub(crate) fn quota_refused_hook(hook: impl FnMut(&Path) + 'static) -> Guard {
        QUOTA_REFUSED.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
        Guard(|| QUOTA_REFUSED.with(|slot| *slot.borrow_mut() = None))
    }

    /// Calls `hook` with a final cache entry's path after it was found not
    /// ready (by a publish) or not live (by prune) and before it is cleared,
    /// on this thread, until the returned guard is dropped.
    pub(crate) fn before_clear_hook(hook: impl FnMut(&Path) + 'static) -> Guard {
        BEFORE_CLEAR.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
        Guard(|| BEFORE_CLEAR.with(|slot| *slot.borrow_mut() = None))
    }

    /// Lowers the total quota to `bytes` on this thread, until the returned
    /// guard is dropped.
    pub(crate) fn total_quota_of(bytes: u64) -> Guard {
        TOTAL_QUOTA.with(|quota| quota.set(Some(bytes)));
        Guard(|| TOTAL_QUOTA.with(|quota| quota.set(None)))
    }

    /// Makes the next `count` cache directory scans on this thread fail, until
    /// the returned guard is dropped.
    pub(crate) fn fail_scans(count: u32) -> Guard {
        SCAN_FAILURES.with(|left| left.set(count));
        Guard(|| SCAN_FAILURES.with(|left| left.set(0)))
    }

    /// Whether this cache directory scan is one a test made fail.
    pub(crate) fn scan_fails() -> bool {
        SCAN_FAILURES.with(|left| {
            let n = left.get();
            left.set(n.saturating_sub(1));
            n > 0
        })
    }

    /// Makes `root` Hermit's cache root on this thread, in place of
    /// `$XDG_CACHE_HOME/hermit` or `$HOME/.cache/hermit`, until the returned
    /// guard is dropped, so a test that materializes an image never writes
    /// the user's cache. Podman commands run on this thread meanwhile keep
    /// their home in `<root>/podman-home` (`podman_store::isolate_for_test`),
    /// so a test that only resolves an image never writes podman's storage
    /// into the user's home either; a test that reaches podman without
    /// holding this root panics there by name.
    pub(crate) fn cache_root_at(root: &Path) -> Guard {
        CACHE_ROOT.with(|slot| *slot.borrow_mut() = Some(root.to_path_buf()));
        Guard(|| CACHE_ROOT.with(|slot| *slot.borrow_mut() = None))
    }

    /// The cache root a test holds on this thread, if any.
    pub(crate) fn cache_root() -> Option<PathBuf> {
        CACHE_ROOT.with(|slot| slot.borrow().clone())
    }

    /// Removes its hook or quota when dropped.
    pub(crate) struct Guard(fn());

    impl Drop for Guard {
        fn drop(&mut self) {
            (self.0)();
        }
    }

    fn call(slot: &'static std::thread::LocalKey<RefCell<Option<Hook>>>, path: &Path) {
        slot.with(|slot| {
            if let Some(hook) = slot.borrow_mut().as_mut() {
                hook(path);
            }
        });
    }

    pub(super) fn between_passes(layer: &Path) {
        call(&BETWEEN_PASSES, layer);
    }

    pub(super) fn copy_written(copy: &Path) {
        call(&COPY_WRITTEN, copy);
    }

    pub(super) fn quota_refused(target: &Path) {
        call(&QUOTA_REFUSED, target);
    }

    pub(crate) fn before_clear(cache: &Path) {
        call(&BEFORE_CLEAR, cache);
    }

    pub(super) fn total_quota() -> Option<u64> {
        TOTAL_QUOTA.with(Cell::get)
    }
}

/// Image fixtures for this crate's tests.
#[cfg(test)]
pub(crate) mod test_support {
    use std::path::Path;

    /// A layer holding one regular file, `path`, with `data` in it (mode
    /// 0755), and its parent directories.
    pub(crate) fn one_file_layer(path: &str, data: &[u8]) -> Vec<u8> {
        let mut builder = tar::Builder::new(Vec::new());
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Regular);
        header.set_mode(0o755);
        header.set_mtime(1_700_000_000);
        header.set_size(data.len() as u64);
        builder.append_data(&mut header, path, data).unwrap();
        builder.into_inner().unwrap()
    }

    /// Writes an `oci-dir` image at `root`: one uncompressed layer, `layer`,
    /// and `run_config` as the `config` object of its image config (`Env`,
    /// `WorkingDir`, `Cmd`, `Entrypoint`, written as given, so a test can
    /// write one that does not parse).
    pub(crate) fn write_oci_dir(root: &Path, layer: &[u8], run_config: serde_json::Value) {
        write_oci_dir_sized(root, layer, run_config, true);
    }

    /// [`write_oci_dir`], with the layer descriptor's `size` written only
    /// when `declare_size` is true.
    pub(crate) fn write_oci_dir_sized(
        root: &Path,
        layer: &[u8],
        run_config: serde_json::Value,
        declare_size: bool,
    ) {
        let blob = |bytes: &[u8]| -> String {
            let hex = super::sha256_hex(bytes);
            let path = root.join("blobs").join("sha256").join(&hex);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, bytes).unwrap();
            hex
        };
        std::fs::create_dir_all(root).unwrap();
        std::fs::write(
            root.join("oci-layout"),
            br#"{"imageLayoutVersion":"1.0.0"}"#,
        )
        .unwrap();
        let config = serde_json::to_vec(&serde_json::json!({
            "architecture": "amd64",
            "os": "linux",
            "config": run_config,
            "rootfs": {
                "type": "layers",
                "diff_ids": [format!("sha256:{}", super::sha256_hex(layer))],
            },
        }))
        .unwrap();
        let config_hex = blob(&config);
        let layer_hex = blob(layer);
        let mut descriptor = serde_json::json!({
            "mediaType": "application/vnd.oci.image.layer.v1.tar",
            "digest": format!("sha256:{layer_hex}"),
        });
        if declare_size {
            descriptor["size"] = serde_json::json!(layer.len());
        }
        let manifest = serde_json::to_vec(&serde_json::json!({
            "schemaVersion": 2,
            "mediaType": "application/vnd.oci.image.manifest.v1+json",
            "config": {
                "mediaType": "application/vnd.oci.image.config.v1+json",
                "digest": format!("sha256:{config_hex}"),
                "size": config.len(),
            },
            "layers": [descriptor],
        }))
        .unwrap();
        let manifest_hex = blob(&manifest);
        let index = serde_json::to_vec(&serde_json::json!({
            "schemaVersion": 2,
            "mediaType": "application/vnd.oci.image.index.v1+json",
            "manifests": [{
                "mediaType": "application/vnd.oci.image.manifest.v1+json",
                "digest": format!("sha256:{manifest_hex}"),
                "size": manifest.len(),
                "platform": {"architecture": "amd64", "os": "linux"},
            }],
        }))
        .unwrap();
        std::fs::write(root.join("index.json"), index).unwrap();
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::MetadataExt;
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    #[test]
    fn parse_dispatches_only_rooted_prefixed_paths() {
        assert_eq!(
            parse_image_source("oci-dir:/srv/img"),
            ImageSourceRef::Local {
                kind: LocalImageKind::OciDir,
                path: PathBuf::from("/srv/img"),
            }
        );
        assert_eq!(
            parse_image_source("oci-dir:./img"),
            ImageSourceRef::Local {
                kind: LocalImageKind::OciDir,
                path: PathBuf::from("./img"),
            }
        );
        assert_eq!(
            parse_image_source("docker-archive:../img.tar"),
            ImageSourceRef::Local {
                kind: LocalImageKind::DockerArchive,
                path: PathBuf::from("../img.tar"),
            }
        );
    }

    #[test]
    fn parse_keeps_store_references_verbatim() {
        // A port-shaped remainder is a registry host:port reference whose
        // host happens to be spelled like a prefix.
        assert_eq!(
            parse_image_source("oci-dir:5000/img"),
            ImageSourceRef::StoreReference
        );
        assert_eq!(
            parse_image_source("docker-archive:5000/img:tag"),
            ImageSourceRef::StoreReference
        );
        assert_eq!(
            parse_image_source("docker.io/library/busybox:latest"),
            ImageSourceRef::StoreReference
        );
        assert_eq!(
            parse_image_source("busybox"),
            ImageSourceRef::StoreReference
        );
    }

    #[test]
    fn parse_refuses_bare_relative_prefixed_paths_by_name() {
        assert_eq!(
            parse_image_source("oci-dir:my-image"),
            ImageSourceRef::BareRelative {
                kind: LocalImageKind::OciDir,
                remainder: "my-image".to_string(),
            }
        );
        assert_eq!(
            parse_image_source("docker-archive:img.tar"),
            ImageSourceRef::BareRelative {
                kind: LocalImageKind::DockerArchive,
                remainder: "img.tar".to_string(),
            }
        );
        let err = bare_relative_error(LocalImageKind::OciDir, "my-image");
        assert!(format!("{err}").contains("./my-image"), "{err}");
    }

    /// One tar entry for applier tests.
    struct TestEntry {
        path: String,
        kind: tar::EntryType,
        mode: u32,
        mtime: u64,
        uid: u64,
        data: Vec<u8>,
        link: Option<String>,
    }

    fn file_entry(path: &str, data: &str) -> TestEntry {
        TestEntry {
            path: path.to_string(),
            kind: tar::EntryType::Regular,
            mode: 0o640,
            mtime: 1_700_000_000,
            uid: 0,
            data: data.as_bytes().to_vec(),
            link: None,
        }
    }

    fn build_layer(entries: &[TestEntry]) -> Vec<u8> {
        let mut builder = tar::Builder::new(Vec::new());
        for entry in entries {
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(entry.kind);
            header.set_mode(entry.mode);
            header.set_mtime(entry.mtime);
            header.set_uid(entry.uid);
            header.set_gid(entry.uid);
            header.set_size(entry.data.len() as u64);
            if let Some(link) = &entry.link {
                header.set_link_name(link).unwrap();
            }
            builder
                .append_data(&mut header, &entry.path, entry.data.as_slice())
                .unwrap();
        }
        builder.into_inner().unwrap()
    }

    fn apply_to(rootfs: &Path, layer_bytes: &[u8]) -> Result<(), Error> {
        apply_many(rootfs, &[layer_bytes.to_vec()])
    }

    fn apply_many(rootfs: &Path, layers: &[Vec<u8>]) -> Result<(), Error> {
        let scratch = rootfs.parent().unwrap();
        let mut files = Vec::new();
        for (i, bytes) in layers.iter().enumerate() {
            let layer_path = scratch.join(format!("layer-{i}.tar"));
            std::fs::write(&layer_path, bytes).unwrap();
            files.push(LayerFile {
                path: layer_path,
                compression: Compression::Plain,
                origin: format!("test layer {i}"),
            });
        }
        let image = LoadedImage {
            identity: "test@sha256:0".to_string(),
            config: ImageRunConfig::default(),
            layers: files,
            _spool: None,
        };
        apply_layers(&image, rootfs)
    }

    fn dir_entry(path: &str, mode: u32, mtime: u64) -> TestEntry {
        let mut entry = file_entry(path, "");
        entry.kind = tar::EntryType::Directory;
        entry.mode = mode;
        entry.mtime = mtime;
        entry
    }

    #[test]
    fn applier_preserves_contents_mode_mtime_symlink_and_flattens_owner() {
        let tmp = tempfile::TempDir::new().unwrap();
        let rootfs = tmp.path().join("rootfs");
        std::fs::create_dir_all(&rootfs).unwrap();
        let mut bin_dir = file_entry("bin", "");
        bin_dir.kind = tar::EntryType::Directory;
        bin_dir.mode = 0o750;
        bin_dir.mtime = 1_600_000_000;
        let mut prog = file_entry("bin/prog", "program-bytes");
        prog.mode = 0o751;
        prog.uid = 12345;
        let mut link = file_entry("bin/prog-link", "");
        link.kind = tar::EntryType::Symlink;
        link.link = Some("prog".to_string());
        let layer = build_layer(&[bin_dir, prog, link]);
        apply_to(&rootfs, &layer).unwrap();

        let prog_path = rootfs.join("bin/prog");
        assert_eq!(std::fs::read(&prog_path).unwrap(), b"program-bytes");
        let meta = std::fs::metadata(&prog_path).unwrap();
        assert_eq!(meta.permissions().mode() & 0o7777, 0o751);
        assert_eq!(meta.mtime(), 1_700_000_000);
        let (uid, _) = my_ids();
        assert_eq!(meta.uid(), uid, "layer uid must flatten to the invoker");
        assert_eq!(
            std::fs::read_link(rootfs.join("bin/prog-link")).unwrap(),
            PathBuf::from("prog")
        );
        let dir_meta = std::fs::metadata(rootfs.join("bin")).unwrap();
        assert_eq!(dir_meta.permissions().mode() & 0o7777, 0o750);
        assert_eq!(dir_meta.mtime(), 1_600_000_000, "deferred dir mtime");
    }

    /// Store parity: a layer's whiteouts act on the lower-layer tree only
    /// (`image::apply_overlay_layer` deletes before copying payload), so a
    /// file created by the same layer survives its own whiteout, while a
    /// file from a lower layer is deleted.
    #[test]
    fn applier_applies_whiteouts_to_lower_layers_only() {
        let tmp = tempfile::TempDir::new().unwrap();
        let rootfs = tmp.path().join("rootfs");
        std::fs::create_dir_all(&rootfs).unwrap();
        let base = build_layer(&[
            file_entry("keep.txt", "keep"),
            file_entry("gone.txt", "gone"),
        ]);
        let upper = build_layer(&[
            file_entry("same-layer.txt", "new"),
            file_entry(".wh.same-layer.txt", ""),
            file_entry(".wh.gone.txt", ""),
        ]);
        apply_many(&rootfs, &[base, upper]).unwrap();
        assert!(rootfs.join("keep.txt").exists());
        assert!(
            !rootfs.join("gone.txt").exists(),
            "whiteout must delete the lower-layer file"
        );
        assert_eq!(
            std::fs::read(rootfs.join("same-layer.txt")).unwrap(),
            b"new",
            "same-layer creation must survive the layer's whiteout"
        );
        assert!(!rootfs.join(".wh.gone.txt").exists());
        assert!(!rootfs.join(".wh.same-layer.txt").exists());
    }

    /// Both stream orderings of an opaque whiteout relative to same-layer
    /// content give the store result: lower content cleared, same-layer
    /// content kept.
    #[test]
    fn applier_opaque_whiteout_keeps_same_layer_content_in_either_order() {
        for content_first in [true, false] {
            let tmp = tempfile::TempDir::new().unwrap();
            let rootfs = tmp.path().join("rootfs");
            std::fs::create_dir_all(&rootfs).unwrap();
            let base = build_layer(&[
                dir_entry("d", 0o755, 1_600_000_000),
                file_entry("d/old.txt", "old"),
            ]);
            let new_file = file_entry("d/new.txt", "new");
            let opaque = file_entry("d/.wh..wh..opq", "");
            let upper = if content_first {
                build_layer(&[new_file, opaque])
            } else {
                build_layer(&[opaque, new_file])
            };
            apply_many(&rootfs, &[base, upper]).unwrap();
            assert!(
                !rootfs.join("d/old.txt").exists(),
                "opaque must clear lower content (content_first={content_first})"
            );
            assert_eq!(
                std::fs::read(rootfs.join("d/new.txt")).unwrap(),
                b"new",
                "same-layer content must survive opaque (content_first={content_first})"
            );
        }
    }

    /// H1: a whiteout whose target is `.` or `..` names the containing
    /// directory or escapes the root; it must be refused by name and
    /// remove nothing — in particular not the rootfs or its parent.
    #[test]
    fn applier_refuses_whiteouts_targeting_dot_or_dotdot() {
        for whiteout in [".wh...", ".wh..", "sub/.wh..", "sub/.wh..."] {
            let tmp = tempfile::TempDir::new().unwrap();
            let rootfs = tmp.path().join("rootfs");
            std::fs::create_dir_all(rootfs.join("sub")).unwrap();
            std::fs::write(rootfs.join("sub/keep.txt"), b"keep").unwrap();
            let sentinel = tmp.path().join("sentinel.txt");
            std::fs::write(&sentinel, b"host-sentinel").unwrap();
            let mut entries = vec![];
            if whiteout.starts_with("sub/") {
                entries.push(dir_entry("sub", 0o755, 1_600_000_000));
            }
            entries.push(file_entry(whiteout, ""));
            let layer = build_layer(&entries);
            let err = apply_to(&rootfs, &layer).unwrap_err();
            assert!(
                format!("{err:#}").contains("refusing whiteout"),
                "{whiteout}: {err:#}"
            );
            assert_eq!(
                std::fs::read(&sentinel).unwrap(),
                b"host-sentinel",
                "{whiteout}: host sentinel outside the rootfs must be untouched"
            );
            assert_eq!(
                std::fs::read(rootfs.join("sub/keep.txt")).unwrap(),
                b"keep",
                "{whiteout}: nothing inside the rootfs may be removed"
            );
            assert!(rootfs.is_dir(), "{whiteout}: rootfs itself must remain");
        }
    }

    /// H2: a deferred directory whose ancestor is replaced by a symlink
    /// after the directory streamed must be refused at deferred-fixup
    /// time, never chmod'ed/utime'ed through the link.
    #[test]
    fn applier_deferred_dir_refuses_symlink_ancestor_replacement() {
        let tmp = tempfile::TempDir::new().unwrap();
        let rootfs = tmp.path().join("rootfs");
        std::fs::create_dir_all(&rootfs).unwrap();
        // Host sentinel tree outside the rootfs: outside/b with a known
        // mode and mtime in the past.
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(outside.join("b")).unwrap();
        std::fs::set_permissions(outside.join("b"), std::fs::Permissions::from_mode(0o700))
            .unwrap();
        set_mtime(&outside.join("b"), 1_500_000_000, 0, true).unwrap();
        let mut link = file_entry("a", "");
        link.kind = tar::EntryType::Symlink;
        link.link = Some(outside.to_string_lossy().into_owned());
        let layer = build_layer(&[
            dir_entry("a", 0o755, 1_600_000_000),
            dir_entry("a/b", 0o777, 1_700_000_000),
            link,
        ]);
        let err = apply_to(&rootfs, &layer).unwrap_err();
        assert!(format!("{err:#}").contains("symlink ancestor"), "{err:#}");
        let meta = std::fs::metadata(outside.join("b")).unwrap();
        assert_eq!(
            meta.permissions().mode() & 0o7777,
            0o700,
            "deferred chmod must not reach through the replaced ancestor"
        );
        assert_eq!(
            meta.mtime(),
            1_500_000_000,
            "deferred utimens must not reach through the replaced ancestor"
        );
    }

    /// M4: implicit parents get mode 0o755 / mtime 0, and a later explicit
    /// directory entry overrides the implicit record.
    #[test]
    fn applier_implicit_parents_are_deterministic_and_explicit_dirs_win() {
        let tmp = tempfile::TempDir::new().unwrap();
        let rootfs = tmp.path().join("rootfs");
        std::fs::create_dir_all(&rootfs).unwrap();
        let layer = build_layer(&[file_entry("a/b/c.txt", "data")]);
        apply_to(&rootfs, &layer).unwrap();
        for rel in ["a", "a/b"] {
            let meta = std::fs::metadata(rootfs.join(rel)).unwrap();
            assert_eq!(meta.permissions().mode() & 0o7777, 0o755, "{rel}");
            assert_eq!(meta.mtime(), 0, "{rel}");
        }

        let tmp = tempfile::TempDir::new().unwrap();
        let rootfs = tmp.path().join("rootfs");
        std::fs::create_dir_all(&rootfs).unwrap();
        let layer = build_layer(&[
            file_entry("x/file.txt", "data"),
            dir_entry("x", 0o750, 1_600_000_123),
        ]);
        apply_to(&rootfs, &layer).unwrap();
        let meta = std::fs::metadata(rootfs.join("x")).unwrap();
        assert_eq!(meta.permissions().mode() & 0o7777, 0o750);
        assert_eq!(meta.mtime(), 1_600_000_123);
    }

    /// Rewrite a built tar's placeholder entry name to `target` (same
    /// length) and fix the header checksum. The tar *writer* refuses `..`
    /// and absolute names, so hostile reader inputs are patched in.
    fn patch_entry_name(tar: &mut [u8], placeholder: &str, target: &str) {
        assert_eq!(placeholder.len(), target.len());
        let at = tar
            .windows(placeholder.len())
            .position(|w| w == placeholder.as_bytes())
            .expect("placeholder name in built tar");
        tar[at..at + target.len()].copy_from_slice(target.as_bytes());
        let block = at / 512 * 512;
        for byte in &mut tar[block + 148..block + 156] {
            *byte = b' ';
        }
        let sum: u32 = tar[block..block + 512].iter().map(|b| *b as u32).sum();
        let encoded = format!("{sum:06o}\0 ");
        tar[block + 148..block + 156].copy_from_slice(encoded.as_bytes());
    }

    #[test]
    fn applier_refuses_traversal_and_symlink_ancestors() {
        for (placeholder, target) in [
            ("zz/evil", "../evil"),
            ("zzz/evil", "/../evil"),
            ("za/zz/b", "/a/../b"),
        ] {
            let tmp = tempfile::TempDir::new().unwrap();
            let rootfs = tmp.path().join("rootfs");
            std::fs::create_dir_all(&rootfs).unwrap();
            let mut layer = build_layer(&[file_entry(placeholder, "x")]);
            patch_entry_name(&mut layer, placeholder, target);
            let err = apply_to(&rootfs, &layer).unwrap_err();
            assert!(
                format!("{err:#}").contains("path traversal"),
                "{target}: {err:#}"
            );
            assert!(std::fs::read_dir(&rootfs).unwrap().next().is_none());
        }
        // Symlink ancestors point at a tempdir canary, never host /etc:
        // a regression here must not write host files even as root.
        for patch in [None, Some(("zlink/pwn", "/link/pwn"))] {
            let tmp = tempfile::TempDir::new().unwrap();
            let rootfs = tmp.path().join("rootfs");
            std::fs::create_dir_all(&rootfs).unwrap();
            let outside = tmp.path().join("outside");
            std::fs::create_dir_all(&outside).unwrap();
            std::fs::write(outside.join("secret"), "host-secret").unwrap();
            let mut link = file_entry("link", "");
            link.kind = tar::EntryType::Symlink;
            link.link = Some(outside.to_str().unwrap().to_string());
            let child = if patch.is_some() {
                "zlink/pwn"
            } else {
                "link/pwn"
            };
            let mut layer = build_layer(&[link, file_entry(child, "x")]);
            if let Some((placeholder, target)) = patch {
                patch_entry_name(&mut layer, placeholder, target);
            }
            let err = apply_to(&rootfs, &layer).unwrap_err();
            assert!(
                format!("{err:#}").contains("symlink ancestor"),
                "symlink ancestor: {err:#}"
            );
            assert_eq!(
                std::fs::read_to_string(outside.join("secret")).unwrap(),
                "host-secret"
            );
            assert!(!outside.join("pwn").exists());
        }
    }

    #[test]
    fn applier_maps_absolute_entries_under_rootfs() {
        let tmp = tempfile::TempDir::new().unwrap();
        let rootfs = tmp.path().join("rootfs");
        std::fs::create_dir_all(&rootfs).unwrap();
        let mut layer = build_layer(&[file_entry("zabs/evil", "x")]);
        patch_entry_name(&mut layer, "zabs/evil", "/abs/evil");
        apply_to(&rootfs, &layer).unwrap();
        assert_eq!(
            std::fs::read_to_string(rootfs.join("abs/evil")).unwrap(),
            "x"
        );
        // Double-slash spelling maps the same way.
        let tmp = tempfile::TempDir::new().unwrap();
        let rootfs = tmp.path().join("rootfs");
        std::fs::create_dir_all(&rootfs).unwrap();
        let mut layer = build_layer(&[file_entry("zzabs/evil", "x")]);
        patch_entry_name(&mut layer, "zzabs/evil", "//abs/evil");
        apply_to(&rootfs, &layer).unwrap();
        assert_eq!(
            std::fs::read_to_string(rootfs.join("abs/evil")).unwrap(),
            "x"
        );
    }

    #[test]
    fn applier_absolute_host_path_lands_under_rootfs_not_on_host() {
        // Canary: the absolute name is a host path this test can write,
        // so a loader that accepts absolute names without confining
        // them would succeed on the host and only this check catches it.
        let tmp = tempfile::TempDir::new().unwrap();
        let rootfs = tmp.path().join("rootfs");
        std::fs::create_dir_all(&rootfs).unwrap();
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("secret"), "host-secret").unwrap();
        std::fs::write(tmp.path().join("sentinel.txt"), "host-sentinel").unwrap();
        let host_target = outside.join("evil");
        let name = host_target.to_str().unwrap().to_string();
        assert!(name.len() <= 100, "raw name must fit the tar name field");
        let placeholder = "z".repeat(name.len());
        let mut layer = build_layer(&[file_entry(&placeholder, "x")]);
        patch_entry_name(&mut layer, &placeholder, &name);
        apply_to(&rootfs, &layer).unwrap();
        assert!(!host_target.exists(), "host path written: {name}");
        let mapped = rootfs.join(host_target.strip_prefix("/").unwrap());
        assert_eq!(std::fs::read_to_string(&mapped).unwrap(), "x");
        assert_eq!(
            std::fs::read_to_string(outside.join("secret")).unwrap(),
            "host-secret"
        );
        assert_eq!(
            std::fs::read_to_string(tmp.path().join("sentinel.txt")).unwrap(),
            "host-sentinel"
        );
    }

    #[test]
    fn applier_absolute_whiteouts_are_confined() {
        // (a) Plain whiteout with an absolute name deletes in-root only.
        let tmp = tempfile::TempDir::new().unwrap();
        let rootfs = tmp.path().join("rootfs");
        std::fs::create_dir_all(&rootfs).unwrap();
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("secret"), "host-secret").unwrap();
        let lower = build_layer(&[file_entry("gone.txt", "g"), file_entry("keep.txt", "k")]);
        let mut upper = build_layer(&[file_entry("z.wh.gone.txt", "")]);
        patch_entry_name(&mut upper, "z.wh.gone.txt", "/.wh.gone.txt");
        apply_many(&rootfs, &[lower, upper]).unwrap();
        assert!(!rootfs.join("gone.txt").exists());
        assert!(rootfs.join("keep.txt").exists());
        assert!(!rootfs.join(".wh.gone.txt").exists());
        assert_eq!(
            std::fs::read_to_string(outside.join("secret")).unwrap(),
            "host-secret"
        );
        // (b) Nested opaque whiteout with absolute names.
        let tmp = tempfile::TempDir::new().unwrap();
        let rootfs = tmp.path().join("rootfs");
        std::fs::create_dir_all(&rootfs).unwrap();
        let lower = build_layer(&[
            dir_entry("d", 0o755, 1_700_000_000),
            file_entry("d/old.txt", "o"),
        ]);
        let mut upper = build_layer(&[
            file_entry("zd/.wh..wh..opq", ""),
            file_entry("zd/new.txt", "n"),
        ]);
        patch_entry_name(&mut upper, "zd/.wh..wh..opq", "/d/.wh..wh..opq");
        patch_entry_name(&mut upper, "zd/new.txt", "/d/new.txt");
        apply_many(&rootfs, &[lower, upper]).unwrap();
        assert!(!rootfs.join("d/old.txt").exists());
        assert_eq!(
            std::fs::read_to_string(rootfs.join("d/new.txt")).unwrap(),
            "n"
        );
        // (c) Root opaque whiteout clears only rootfs children; the
        // sentinel beside the rootfs survives.
        let tmp = tempfile::TempDir::new().unwrap();
        let rootfs = tmp.path().join("rootfs");
        std::fs::create_dir_all(&rootfs).unwrap();
        std::fs::write(tmp.path().join("sentinel.txt"), "host-sentinel").unwrap();
        let lower = build_layer(&[
            file_entry("a", "a"),
            dir_entry("b", 0o755, 1_700_000_000),
            file_entry("b/c", "c"),
        ]);
        let mut upper = build_layer(&[file_entry("z.wh..wh..opq", "")]);
        patch_entry_name(&mut upper, "z.wh..wh..opq", "/.wh..wh..opq");
        apply_many(&rootfs, &[lower, upper]).unwrap();
        assert!(std::fs::read_dir(&rootfs).unwrap().next().is_none());
        assert_eq!(
            std::fs::read_to_string(tmp.path().join("sentinel.txt")).unwrap(),
            "host-sentinel"
        );
        // (d) Dot and dotdot whiteout targets stay refused, nothing removed.
        for (placeholder, target) in [("z.wh..", "/.wh.."), ("z.wh...", "/.wh...")] {
            let tmp = tempfile::TempDir::new().unwrap();
            let rootfs = tmp.path().join("rootfs");
            std::fs::create_dir_all(rootfs.join("sub")).unwrap();
            std::fs::write(rootfs.join("sub/keep.txt"), "keep").unwrap();
            let mut layer = build_layer(&[file_entry(placeholder, "")]);
            patch_entry_name(&mut layer, placeholder, target);
            let err = apply_to(&rootfs, &layer).unwrap_err();
            assert!(
                format!("{err:#}").contains("refusing whiteout"),
                "{target}: {err:#}"
            );
            assert_eq!(
                std::fs::read(rootfs.join("sub/keep.txt")).unwrap(),
                b"keep",
                "{target}"
            );
        }
    }

    #[test]
    fn applier_refuses_devices_outside_dev_and_escaping_hardlinks() {
        let tmp = tempfile::TempDir::new().unwrap();
        let rootfs = tmp.path().join("rootfs");
        std::fs::create_dir_all(&rootfs).unwrap();
        let mut device = file_entry("usr/tty0", "");
        device.kind = tar::EntryType::Char;
        let layer = build_layer(&[device]);
        let err = apply_to(&rootfs, &layer).unwrap_err();
        assert!(format!("{err:#}").contains("outside /dev"), "{err:#}");

        let tmp = tempfile::TempDir::new().unwrap();
        let rootfs = tmp.path().join("rootfs");
        std::fs::create_dir_all(&rootfs).unwrap();
        let mut hardlink = file_entry("escape", "");
        hardlink.kind = tar::EntryType::Link;
        hardlink.link = Some("/etc/passwd".to_string());
        let layer = build_layer(&[hardlink]);
        let err = apply_to(&rootfs, &layer).unwrap_err();
        assert!(format!("{err:#}").contains("escaping hardlink"), "{err:#}");

        // Policy, not existence: an absolute hardlink target is refused
        // even when the in-root target file exists.
        let tmp = tempfile::TempDir::new().unwrap();
        let rootfs = tmp.path().join("rootfs");
        std::fs::create_dir_all(&rootfs).unwrap();
        let mut hardlink = file_entry("x", "");
        hardlink.kind = tar::EntryType::Link;
        hardlink.link = Some("/etc/passwd".to_string());
        let layer = build_layer(&[file_entry("etc/passwd", "p"), hardlink]);
        let err = apply_to(&rootfs, &layer).unwrap_err();
        assert!(format!("{err:#}").contains("escaping hardlink"), "{err:#}");
        assert!(!rootfs.join("x").exists());

        // The same target spelled relative is accepted and shares the
        // in-root inode, including under an absolute entry name.
        let tmp = tempfile::TempDir::new().unwrap();
        let rootfs = tmp.path().join("rootfs");
        std::fs::create_dir_all(&rootfs).unwrap();
        let mut hardlink = file_entry("zx", "");
        hardlink.kind = tar::EntryType::Link;
        hardlink.link = Some("etc/passwd".to_string());
        let mut layer = build_layer(&[file_entry("etc/passwd", "p"), hardlink]);
        patch_entry_name(&mut layer, "zx", "/x");
        apply_to(&rootfs, &layer).unwrap();
        let a = std::fs::metadata(rootfs.join("x")).unwrap();
        let b = std::fs::metadata(rootfs.join("etc/passwd")).unwrap();
        assert_eq!(a.ino(), b.ino());
    }

    #[test]
    fn applier_refuses_non_user_xattrs_by_name() {
        // Hand-build a pax header carrying SCHILY.xattr.security.capability.
        let record = {
            let kv = "SCHILY.xattr.security.capability=cap";
            let mut len = kv.len() + 2;
            loop {
                let total = len.to_string().len() + 1 + kv.len() + 1;
                if total == len {
                    break;
                }
                len = total;
            }
            format!("{len} {kv}\n")
        };
        let mut builder = tar::Builder::new(Vec::new());
        let mut pax = tar::Header::new_gnu();
        pax.set_entry_type(tar::EntryType::XHeader);
        pax.set_size(record.len() as u64);
        builder
            .append_data(&mut pax, "PaxHeaders/file", record.as_bytes())
            .unwrap();
        let entry = file_entry("file", "data");
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(entry.kind);
        header.set_mode(entry.mode);
        header.set_size(entry.data.len() as u64);
        builder
            .append_data(&mut header, &entry.path, entry.data.as_slice())
            .unwrap();
        let layer = builder.into_inner().unwrap();

        let tmp = tempfile::TempDir::new().unwrap();
        let rootfs = tmp.path().join("rootfs");
        std::fs::create_dir_all(&rootfs).unwrap();
        let err = apply_to(&rootfs, &layer).unwrap_err();
        assert!(format!("{err:#}").contains("non-user.* xattr"), "{err:#}");
        assert!(
            format!("{err:#}").contains("security.capability"),
            "{err:#}"
        );
    }

    fn pax_record(kv: &str) -> String {
        let mut len = kv.len() + 2;
        loop {
            let total = len.to_string().len() + 1 + kv.len() + 1;
            if total == len {
                break;
            }
            len = total;
        }
        format!("{len} {kv}\n")
    }

    /// M4: a PAX `mtime` with fractional seconds survives to the file.
    #[test]
    fn applier_preserves_pax_subsecond_mtime() {
        let record = pax_record("mtime=1700000000.123456789");
        let mut builder = tar::Builder::new(Vec::new());
        let mut pax = tar::Header::new_gnu();
        pax.set_entry_type(tar::EntryType::XHeader);
        pax.set_size(record.len() as u64);
        builder
            .append_data(&mut pax, "PaxHeaders/file", record.as_bytes())
            .unwrap();
        let entry = file_entry("file", "data");
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(entry.kind);
        header.set_mode(entry.mode);
        header.set_mtime(1_700_000_000);
        header.set_size(entry.data.len() as u64);
        builder
            .append_data(&mut header, &entry.path, entry.data.as_slice())
            .unwrap();
        let layer = builder.into_inner().unwrap();

        let tmp = tempfile::TempDir::new().unwrap();
        let rootfs = tmp.path().join("rootfs");
        std::fs::create_dir_all(&rootfs).unwrap();
        apply_to(&rootfs, &layer).unwrap();
        let meta = std::fs::metadata(rootfs.join("file")).unwrap();
        assert_eq!(meta.mtime(), 1_700_000_000);
        assert_eq!(meta.mtime_nsec(), 123_456_789);
    }

    #[test]
    fn pax_mtime_parsing_preserves_fraction_digits() {
        assert_eq!(parse_pax_mtime("1700000000"), Some((1_700_000_000, 0)));
        assert_eq!(
            parse_pax_mtime("1700000000.5"),
            Some((1_700_000_000, 500_000_000))
        );
        assert_eq!(
            parse_pax_mtime("1700000000.1234567899"),
            Some((1_700_000_000, 123_456_789))
        );
        assert_eq!(parse_pax_mtime("soon"), None);
    }

    /// M3: an oversize OCI index is refused by name under the stated
    /// [`MAX_JSON_BYTES`] bound instead of being buffered.
    #[test]
    fn oci_index_over_json_limit_is_refused_by_name() {
        let tmp = tempfile::TempDir::new().unwrap();
        let dir = tmp.path().join("oci");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("oci-layout"), br#"{"imageLayoutVersion":"1.0.0"}"#).unwrap();
        let mut index = b"{}".to_vec();
        index.resize((MAX_JSON_BYTES + 1) as usize, b' ');
        std::fs::write(dir.join("index.json"), index).unwrap();
        let err = match load_oci_metadata(&dir) {
            Ok(_) => panic!("oversize index must be refused"),
            Err(err) => err,
        };
        assert!(
            format!("{err:#}").contains("exceeds"),
            "oversize index must be refused by name: {err:#}"
        );
        assert!(
            format!("{err:#}").contains(&MAX_JSON_BYTES.to_string()),
            "{err:#}"
        );
    }

    /// M3: a gzip layer whose expanded tar passes the quota fails
    /// `diff_id` verification with the quota named (exercised through the
    /// bounded helper with a small limit; production uses
    /// [`MAX_LAYER_EXPANDED_BYTES`]).
    #[test]
    fn gzip_expansion_over_quota_is_refused_by_name() {
        use std::io::Write;
        let tmp = tempfile::TempDir::new().unwrap();
        let expanded = vec![0u8; 2 * 1024 * 1024];
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        encoder.write_all(&expanded).unwrap();
        let gzipped = encoder.finish().unwrap();
        assert!(gzipped.len() < expanded.len() / 4, "fixture must expand");
        let layer_path = tmp.path().join("bomb.tar.gz");
        std::fs::write(&layer_path, gzipped).unwrap();
        let layer = LayerFile {
            path: layer_path,
            compression: Compression::Gzip,
            origin: "test gzip layer".to_string(),
        };
        let err = verify_diff_id_with_limit(&layer, &sha256_hex(&expanded), "layer 0", 1_048_576)
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("quota"),
            "expansion refusal must name the quota: {err:#}"
        );
    }

    /// M3: the expansion quota's boundary, on a plain layer. A tar stream of
    /// exactly the limit verifies (it ends at the limit, so the one-byte
    /// probe reads nothing); one byte more is refused naming the quota and
    /// the limit, before the digest is compared. Exercised through the
    /// bounded helper with a small limit; production uses
    /// [`MAX_LAYER_EXPANDED_BYTES`].
    #[test]
    fn plain_layer_at_quota_verifies_and_one_byte_over_is_refused() {
        const LIMIT: u64 = 1_048_576;
        let tmp = tempfile::TempDir::new().unwrap();
        let plain_layer = |name: &str, bytes: &[u8]| {
            let path = tmp.path().join(name);
            std::fs::write(&path, bytes).unwrap();
            LayerFile {
                path,
                compression: Compression::Plain,
                origin: "test plain layer".to_string(),
            }
        };

        let at_limit = vec![0u8; LIMIT as usize];
        let layer = plain_layer("at-limit.tar", &at_limit);
        verify_diff_id_with_limit(&layer, &sha256_hex(&at_limit), "layer 0", LIMIT)
            .expect("a layer of exactly the quota must verify");

        // The digest is right, so only the quota can refuse this one.
        let over = vec![0u8; LIMIT as usize + 1];
        let layer = plain_layer("over-limit.tar", &over);
        let err =
            verify_diff_id_with_limit(&layer, &sha256_hex(&over), "layer 0", LIMIT).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("quota"), "refusal must name the quota: {msg}");
        assert!(
            msg.contains(&LIMIT.to_string()),
            "refusal must name the limit: {msg}"
        );
    }

    /// The OCI layer check's one read keeps the expansion quota: a gzip
    /// layer whose tar passes the limit is refused naming the quota, and its
    /// blob digest is still judged first (here it is right). Exercised with
    /// a small limit; production uses [`MAX_LAYER_EXPANDED_BYTES`].
    #[test]
    fn oci_layer_expansion_over_quota_is_refused_by_name() {
        let tmp = tempfile::TempDir::new().unwrap();
        let tar = test_tar(&[("zeros", &vec![0u8; 2 * 1024 * 1024])]);
        write_test_oci_layout(
            tmp.path(),
            &[TestOciLayer { tar, gzip: true }],
            TestOciFault::None,
        );
        let meta = load_oci_metadata(tmp.path()).unwrap();
        let mut hashed = LayerHashCount::default();
        let err = match verify_oci_layers(tmp.path(), meta, 1_048_576, &mut hashed) {
            Ok(_) => panic!("a layer over the quota must be refused"),
            Err(err) => format!("{err:#}"),
        };
        assert!(err.contains("quota"), "{err}");
        assert!(err.contains("1048576"), "{err}");
    }

    /// An OCI layer whose stored bytes end with something after the gzip
    /// member still has every stored byte in its blob digest: the check
    /// reads the blob to its end, not just to the end of the gzip stream. The
    /// trailing region is larger than the decoder's read-ahead buffer, so the
    /// explicit drain after decoding, not the read-ahead, must hash it.
    #[test]
    fn oci_layer_blob_digest_covers_bytes_after_the_gzip_member() {
        use std::io::Write;
        // More than the decoder's internal read-ahead buffer.
        const TRAILING: usize = 100_000;
        let tmp = tempfile::TempDir::new().unwrap();
        let layout = write_test_oci_layout(
            tmp.path(),
            &[TestOciLayer {
                tar: test_tar(&[("a", b"a")]),
                gzip: true,
            }],
            TestOciFault::None,
        );
        // Append a trailing region: the blob no longer has the manifest's digest.
        let mut blob = std::fs::OpenOptions::new()
            .append(true)
            .open(&layout.blobs[0])
            .unwrap();
        blob.write_all(&[b'x'; TRAILING]).unwrap();
        drop(blob);
        let meta = load_oci_metadata(tmp.path()).unwrap();
        let mut hashed = LayerHashCount::default();
        let err = match verify_oci_layers(tmp.path(), meta, MAX_LAYER_EXPANDED_BYTES, &mut hashed) {
            Ok(_) => panic!("a blob with a trailing byte must not verify"),
            Err(err) => format!("{err:#}"),
        };
        assert!(err.contains("digest mismatch"), "{err}");
        assert_eq!(hashed.stored, layout.stored_bytes + TRAILING as u64);
    }

    /// The plain-layer expansion quota's boundary on the OCI verifier itself
    /// (the docker-archive path's verifier has its own boundary test): a plain
    /// layer of exactly the limit, with a correct blob digest, declared size and
    /// diff_id, verifies; one byte more is refused naming the quota and the
    /// limit. Exercised with a small limit; production uses
    /// [`MAX_LAYER_EXPANDED_BYTES`].
    #[test]
    fn oci_plain_layer_at_quota_verifies_and_one_byte_over_is_refused() {
        const LIMIT: u64 = 1_048_576;
        let verify = |bytes: Vec<u8>| {
            let tmp = tempfile::TempDir::new().unwrap();
            write_test_oci_layout(
                tmp.path(),
                &[TestOciLayer {
                    tar: bytes,
                    gzip: false,
                }],
                TestOciFault::None,
            );
            let meta = load_oci_metadata(tmp.path()).unwrap();
            let mut hashed = LayerHashCount::default();
            verify_oci_layers(tmp.path(), meta, LIMIT, &mut hashed).map(|_| hashed)
        };

        let hashed = verify(vec![0u8; LIMIT as usize])
            .expect("a plain layer of exactly the quota must verify");
        assert_eq!(hashed.stored, LIMIT);

        // Every digest and the declared size are right, so only the quota can
        // refuse this one.
        let err = match verify(vec![0u8; LIMIT as usize + 1]) {
            Ok(_) => panic!("a plain layer one byte over the quota must be refused"),
            Err(err) => format!("{err:#}"),
        };
        assert!(err.contains("quota"), "refusal must name the quota: {err}");
        assert!(
            err.contains(&LIMIT.to_string()),
            "refusal must name the limit: {err}"
        );
    }

    /// The layer is applied from Hermit's private copy alone. The one read
    /// that verified the image's blob wrote that copy; a change to the
    /// image's own blob afterwards does not change what is applied, because
    /// that blob is not read again. The control: the unchanged image applies
    /// the verified tree. The copies' spool goes with the loaded image.
    #[test]
    fn a_layer_is_applied_from_its_checked_copy_alone() {
        use super::test_support::one_file_layer;
        use super::test_support::write_oci_dir;

        let tmp = tempfile::TempDir::new().unwrap();
        let dir = tmp.path().join("oci");
        let layer = one_file_layer("verified", b"the verified layer");
        write_oci_dir(&dir, &layer, serde_json::json!({}));
        let verified = || {
            open_local_image(LocalImageKind::OciDir, &dir)
                .unwrap()
                .verify(&mut LayerHashCount::default())
                .unwrap()
        };

        let control = tmp.path().join("control");
        std::fs::create_dir_all(&control).unwrap();
        apply_layers(&verified(), &control).unwrap();
        assert_eq!(
            std::fs::read(control.join("verified")).unwrap(),
            b"the verified layer"
        );

        let loaded = verified();
        // After the verification, before the application: the blob at the
        // verified path now holds another valid layer.
        let blob = dir.join("blobs").join("sha256").join(sha256_hex(&layer));
        assert_ne!(
            loaded.layers[0].path, blob,
            "the loaded layer is the image's own blob"
        );
        std::fs::write(&blob, one_file_layer("swapped", b"not the verified layer")).unwrap();
        let rootfs = tmp.path().join("rootfs");
        std::fs::create_dir_all(&rootfs).unwrap();
        apply_layers(&loaded, &rootfs).unwrap();
        assert_eq!(
            std::fs::read(rootfs.join("verified")).unwrap(),
            b"the verified layer"
        );
        assert!(
            !rootfs.join("swapped").exists(),
            "the changed blob was applied"
        );
        let spool = loaded.layers[0].path.parent().unwrap().to_path_buf();
        assert!(spool.is_dir());
        drop(loaded);
        assert!(!spool.exists(), "the layer copies outlived their image");
    }

    /// M3: only manifest-referenced docker-archive layers are spooled; an
    /// unreferenced entry never lands in the spool directory.
    #[test]
    fn docker_archive_spools_only_referenced_layers() {
        let tmp = tempfile::TempDir::new().unwrap();
        let layer = build_layer(&[file_entry("hello.txt", "hi")]);
        let config = serde_json::to_vec(&serde_json::json!({
            "architecture": "amd64",
            "os": "linux",
            "config": {},
            "rootfs": {"type": "layers", "diff_ids": [format!("sha256:{}", sha256_hex(&layer))]},
        }))
        .unwrap();
        let manifest = serde_json::to_vec(&serde_json::json!([{
            "Config": "config.json",
            "RepoTags": ["t:latest"],
            "Layers": ["layer.tar"],
        }]))
        .unwrap();
        let junk = vec![0xa5u8; 256 * 1024];
        let config_text = String::from_utf8(config).unwrap();
        let manifest_text = String::from_utf8(manifest).unwrap();
        let outer = build_layer(&[
            file_entry("config.json", &config_text),
            TestEntry {
                path: "unreferenced.bin".to_string(),
                kind: tar::EntryType::Regular,
                mode: 0o644,
                mtime: 0,
                uid: 0,
                data: junk,
                link: None,
            },
            TestEntry {
                path: "layer.tar".to_string(),
                kind: tar::EntryType::Regular,
                mode: 0o644,
                mtime: 0,
                uid: 0,
                data: layer,
                link: None,
            },
            file_entry("manifest.json", &manifest_text),
        ]);
        let archive = tmp.path().join("image.tar");
        std::fs::write(&archive, outer).unwrap();
        let loaded = load_docker_archive(&archive).unwrap();
        assert_eq!(loaded.layers.len(), 1);
        let spool = loaded._spool.as_ref().expect("docker layers are spooled");
        let spooled: Vec<_> = std::fs::read_dir(spool.path()).unwrap().collect();
        assert_eq!(
            spooled.len(),
            1,
            "only the one referenced layer may be spooled"
        );
    }
}

/// Controls for the layer proof: each one fails where a layer is applied
/// from bytes that were not verified, where its copy outgrows its bound, or
/// where its bytes sit where another user could reach them.
#[cfg(test)]
mod layer_proof_tests {
    use std::os::unix::fs::MetadataExt;
    use std::path::Path;
    use std::path::PathBuf;

    use super::test_seam;
    use super::test_support::one_file_layer;
    use super::test_support::write_oci_dir;
    use super::test_support::write_oci_dir_sized;
    use super::*;

    /// A docker-archive at `dir/image.tar` holding one uncompressed layer.
    fn docker_archive(dir: &Path, layer: &[u8]) -> PathBuf {
        let config = serde_json::to_vec(&serde_json::json!({
            "architecture": "amd64",
            "os": "linux",
            "config": {},
            "rootfs": {"type": "layers", "diff_ids": [format!("sha256:{}", sha256_hex(layer))]},
        }))
        .unwrap();
        let manifest = serde_json::to_vec(&serde_json::json!([{
            "Config": "config.json",
            "RepoTags": ["t:latest"],
            "Layers": ["layer.tar"],
        }]))
        .unwrap();
        let mut builder = tar::Builder::new(Vec::new());
        for (name, data) in [
            ("config.json", &config[..]),
            ("layer.tar", layer),
            ("manifest.json", &manifest[..]),
        ] {
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(tar::EntryType::Regular);
            header.set_mode(0o644);
            header.set_size(data.len() as u64);
            builder.append_data(&mut header, name, data).unwrap();
        }
        let path = dir.join("image.tar");
        std::fs::write(&path, builder.into_inner().unwrap()).unwrap();
        path
    }

    /// Opens the oci-dir image at `dir` and verifies its layers, counting the
    /// bytes hashed.
    fn verify_dir(dir: &Path, hashed: &mut LayerHashCount) -> Result<LoadedImage, Error> {
        open_local_image(LocalImageKind::OciDir, dir)
            .unwrap()
            .verify(hashed)
    }

    /// Control (a): the copy a layer is applied from is mode 0600, and the
    /// directory that holds it is mode 0700, as created, whatever the
    /// default modes (tempfile makes 0777 directories and `create_new` makes
    /// 0666 files, each then masked only by the umask).
    #[test]
    fn the_layer_copy_and_its_directory_are_owner_only() {
        let tmp = tempfile::TempDir::new().unwrap();
        let dir = tmp.path().join("oci");
        write_oci_dir(
            &dir,
            &one_file_layer("verified", b"the verified layer"),
            serde_json::json!({}),
        );
        let loaded = verify_dir(&dir, &mut LayerHashCount::default()).unwrap();
        let copy = &loaded.layers[0].path;
        let file_mode = std::fs::metadata(copy).unwrap().mode() & 0o7777;
        let dir_mode = std::fs::metadata(copy.parent().unwrap()).unwrap().mode() & 0o7777;
        assert_eq!(
            (file_mode, dir_mode),
            (0o600, 0o700),
            "the layer copy (file, directory) must be owner-only"
        );
    }

    /// Control (a), docker-archive: the spool a docker-archive's layers are
    /// written to is mode 0700 and each spooled layer is mode 0600.
    #[test]
    fn the_docker_archive_spool_is_owner_only() {
        let tmp = tempfile::TempDir::new().unwrap();
        let archive = docker_archive(
            tmp.path(),
            &one_file_layer("verified", b"the verified layer"),
        );
        let loaded = load_docker_archive(&archive).unwrap();
        let spool = loaded._spool.as_ref().expect("docker layers are spooled");
        assert_eq!(
            std::fs::metadata(spool.path()).unwrap().mode() & 0o7777,
            0o700,
            "the docker-archive spool must be owner-only"
        );
        assert_eq!(
            std::fs::metadata(&loaded.layers[0].path).unwrap().mode() & 0o7777,
            0o600,
            "a spooled docker-archive layer must be owner-only"
        );
    }

    /// Control (c): a blob that grew past the size its manifest declares is
    /// refused, and its copy never holds a byte past the declared size. The
    /// verifying read still runs to the blob's end, so every stored byte is
    /// hashed and the digest mismatch is named first, as the verifier always
    /// names it.
    #[test]
    fn a_copy_stops_at_the_declared_size() {
        const GROWN: usize = 64 * 1024;
        let tmp = tempfile::TempDir::new().unwrap();
        let dir = tmp.path().join("oci");
        let layer = one_file_layer("verified", b"the verified layer");
        write_oci_dir(&dir, &layer, serde_json::json!({}));
        let blob = dir.join("blobs").join("sha256").join(sha256_hex(&layer));
        let mut grown = layer.clone();
        grown.extend(vec![0u8; GROWN]);
        std::fs::write(&blob, &grown).unwrap();
        let held = std::rc::Rc::new(std::cell::Cell::new(None));
        let record = held.clone();
        let _hook = test_seam::copy_written_hook(move |copy: &Path| {
            record.set(Some(std::fs::metadata(copy).unwrap().len()));
        });
        let mut hashed = LayerHashCount::default();
        let err = match verify_dir(&dir, &mut hashed) {
            Ok(_) => panic!("a blob larger than declared must be refused"),
            Err(err) => format!("{err:#}"),
        };
        let held = held.get().expect("the verifying read wrote a copy");
        assert!(
            held <= layer.len() as u64,
            "the copy held {held} bytes, past the {} its manifest declares",
            layer.len()
        );
        assert!(err.contains("OCI layer 0 digest mismatch"), "{err}");
        assert_eq!(hashed.stored, (layer.len() + GROWN) as u64);
    }

    /// Control (c), no declared size: a layer whose descriptor declares no
    /// size has no bound for its copy, so it is refused by name, and nothing
    /// is read or copied.
    #[test]
    fn a_layer_without_a_declared_size_is_refused() {
        let tmp = tempfile::TempDir::new().unwrap();
        let dir = tmp.path().join("oci");
        let layer = one_file_layer("verified", b"the verified layer");
        write_oci_dir_sized(&dir, &layer, serde_json::json!({}), false);
        let copies = std::rc::Rc::new(std::cell::Cell::new(0u32));
        let record = copies.clone();
        let _hook = test_seam::copy_written_hook(move |_: &Path| record.set(record.get() + 1));
        let mut hashed = LayerHashCount::default();
        let err = match verify_dir(&dir, &mut hashed) {
            Ok(_) => panic!("a layer with no declared size must be refused"),
            Err(err) => format!("{err:#}"),
        };
        assert!(err.contains("declares no size"), "{err}");
        assert_eq!(copies.get(), 0, "nothing may be copied without a bound");
        assert_eq!(hashed, LayerHashCount::default(), "nothing may be read");
    }

    /// Records, at a refusal at a quota, how many bytes the file being
    /// written held (none if it was never created).
    fn held_at_refusal() -> (std::rc::Rc<std::cell::Cell<Option<u64>>>, test_seam::Guard) {
        let held = std::rc::Rc::new(std::cell::Cell::new(None));
        let record = held.clone();
        let guard = test_seam::quota_refused_hook(move |target: &Path| {
            record.set(Some(std::fs::metadata(target).map_or(0, |meta| meta.len())));
        });
        (held, guard)
    }

    /// Control (f), docker-archive: a referenced layer larger than what is
    /// left of the spool quota is refused, by the quota, before any byte past
    /// the quota is written to the spool.
    #[test]
    fn a_docker_archive_layer_past_the_quota_is_refused_before_it_is_spooled() {
        let tmp = tempfile::TempDir::new().unwrap();
        let archive = docker_archive(tmp.path(), &one_file_layer("big", &[0x5a; 8 * 1024]));
        let quota = 1024;
        let _quota = test_seam::total_quota_of(quota);
        let (held, _hook) = held_at_refusal();
        let err = load_docker_archive(&archive)
            .err()
            .expect("a layer past the spool quota must be refused");
        let held = held.get().expect("the refusal must be the spool quota's");
        assert!(
            held <= quota,
            "{held} bytes of the layer were spooled, past the {quota}-byte quota"
        );
        let msg = format!("{err:#}");
        assert!(msg.contains("quota for spooled layer bytes"), "{msg}");
    }

    /// Control (f), OCI: a layer declaring more than what is left of the
    /// spool quota is refused, by the quota, before its copy is created, so
    /// the OCI copies are bounded as the docker-archive spool is.
    #[test]
    fn an_oci_layer_past_the_spool_quota_is_refused_before_it_is_copied() {
        let tmp = tempfile::TempDir::new().unwrap();
        let dir = tmp.path().join("oci");
        write_oci_dir(
            &dir,
            &one_file_layer("big", &[0x5a; 8 * 1024]),
            serde_json::json!({}),
        );
        let quota = 1024;
        let _quota = test_seam::total_quota_of(quota);
        let (held, _hook) = held_at_refusal();
        let mut hashed = LayerHashCount::default();
        let err = match verify_dir(&dir, &mut hashed) {
            Ok(_) => panic!("a layer past the spool quota must be refused"),
            Err(err) => format!("{err:#}"),
        };
        assert_eq!(
            held.get(),
            Some(0),
            "the refusal must be the spool quota's, before the copy exists"
        );
        assert!(err.contains("quota for spooled layer bytes"), "{err}");
        assert_eq!(hashed, LayerHashCount::default(), "nothing may be read");
    }

    /// Control (f), layers: a layer file larger than what is left of the
    /// total quota is refused, by the quota and naming the file, before any
    /// byte past the quota is written into the rootfs.
    #[test]
    fn a_layer_file_past_the_quota_is_refused_before_it_is_written() {
        let tmp = tempfile::TempDir::new().unwrap();
        let dir = tmp.path().join("oci");
        write_oci_dir(
            &dir,
            &one_file_layer("big", &[0x5a; 8 * 1024]),
            serde_json::json!({}),
        );
        let loaded = verify_dir(&dir, &mut LayerHashCount::default()).unwrap();
        let quota = 1024;
        let _quota = test_seam::total_quota_of(quota);
        let (held, _hook) = held_at_refusal();
        let rootfs = tmp.path().join("rootfs");
        std::fs::create_dir_all(&rootfs).unwrap();
        let err = apply_layers(&loaded, &rootfs)
            .expect_err("a layer file past the total quota must be refused");
        let held = held.get().expect("the refusal must be the total quota's");
        assert!(
            held <= quota,
            "{held} bytes of the file were written, past the {quota}-byte quota"
        );
        let msg = format!("{err:#}");
        assert!(
            msg.contains("exceeds the 1024-byte quota at \"big\""),
            "{msg}"
        );
    }
}

/// The private-directory check itself.
#[cfg(test)]
mod private_dir_tests {
    use super::*;

    /// The private-directory check refuses a directory that its group or
    /// others can enter.
    #[test]
    fn a_layer_directory_with_group_or_other_bits_is_refused() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::TempDir::new().unwrap();
        let open = tmp.path().join("open");
        std::fs::create_dir(&open).unwrap();
        std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o750)).unwrap();
        let err = require_private_dir(&open).expect_err("a 0750 directory is not private");
        assert!(format!("{err:#}").contains("is not private"), "{err:#}");
        std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o700)).unwrap();
        require_private_dir(&open).unwrap();
    }
}
