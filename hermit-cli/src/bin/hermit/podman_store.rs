/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Discovery of OCI images already present in the local containers/storage
//! image store, via the `podman` CLI.
//!
//! # Why the CLI and not a library
//!
//! `containers/image` and `containers/storage` — the components that own the
//! image store — are Go libraries. Linking them into this Rust binary means cgo
//! plus a compiled-in pin of one store implementation, while the on-disk format
//! is versioned and can differ per install (libpod state may be sqlite while
//! containers/storage metadata is still JSON). The store's *documented* surface
//! is the `podman` CLI, so that is what this module binds to. Parsing
//! `overlay-images/images.json` or `db.sql` directly would bind hermit to an
//! internal format and is deliberately not done here.
//!
//! # Relationship to [`crate::app::image`]
//!
//! `buildah` (used by [`crate::app::image::materialize_rootfs`]) and `podman` share
//! the same graph root, so `--image` already reads this same store. This module
//! adds the piece that was missing: turning a user-supplied *reference* into a
//! stable image *identity* before anything is cached against it, plus the
//! listing and inspection surface behind `hermit oci`.

use std::collections::BTreeMap;
use std::process::Command;
use std::process::Stdio;

use hermit::Context;
use hermit::Error;
use serde::Deserialize;

/// Program used to talk to the local image store.
const PODMAN: &str = "podman";

/// A resolved local image: the reference the user gave, plus the identity the
/// store assigned it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ResolvedImage {
    /// The reference as the user wrote it (tag, short id, digest, ...).
    pub reference: String,
    /// The store's canonical 64-hex image ID. This — not [`Self::reference`] —
    /// is the identity anything may be cached against.
    pub id: String,
    /// The image's manifest digest (`sha256:...`), when the store records one.
    pub digest: Option<String>,
    /// Fully qualified repo digests naming this image, when the store
    /// records any. A multi-arch reference can pin an index digest while
    /// [`Self::digest`] names the selected platform manifest.
    pub repo_digests: Vec<String>,
}

/// A row of `hermit oci ls`.
#[derive(Debug, Clone, Deserialize)]
pub(crate) struct ImageSummary {
    #[serde(rename = "Id")]
    pub id: String,
    #[serde(rename = "Names", default)]
    pub names: Option<Vec<String>>,
    #[serde(rename = "Size", default)]
    pub size: u64,
}

impl ImageSummary {
    /// The best human-readable name for this image, or `<none>` when the image
    /// is untagged (an intermediate build layer, typically).
    pub fn display_name(&self) -> String {
        self.names
            .as_ref()
            .and_then(|names| names.first().cloned())
            .unwrap_or_else(|| "<none>".to_string())
    }
}

/// A handle to the local image store.
pub(crate) struct PodmanStore {
    /// The store's graph root, as podman reports it. Recorded so error messages
    /// and `hermit oci inspect` can say *which* store was consulted.
    graph_root: String,
}

/// Total WALL budget for waiting out a locked podman database, shared by
/// every podman invocation in this binary. Concurrent validates share one
/// containers/storage store; its database lock is held for milliseconds,
/// so contention is transient — but an unbounded or silent retry would
/// hide a wedged store, so the wait is bounded and counted.
pub(crate) const PODMAN_LOCK_WAIT_BUDGET: std::time::Duration = std::time::Duration::from_secs(120);

/// Whether podman's stderr reports the shared storage database lock.
pub(crate) fn podman_database_locked(stderr: &str) -> bool {
    stderr.contains("database locked")
}

/// Wait once for the podman database lock, counting the attempt out loud.
/// `attempt` is 1-based. Returns false when the budget is exhausted, in
/// which case the caller surfaces the lock failure (never retries past
/// the bound, never silently).
pub(crate) fn wait_for_podman_lock(attempt: u32, started: std::time::Instant) -> bool {
    let elapsed = started.elapsed();
    if elapsed >= PODMAN_LOCK_WAIT_BUDGET {
        return false;
    }
    let delay =
        (std::time::Duration::from_millis(250) * attempt).min(std::time::Duration::from_secs(5));
    eprintln!(
        "hermit: podman database locked; lock wait attempt {attempt} \
         (elapsed {:.1}s of {:.0}s budget)",
        elapsed.as_secs_f64(),
        PODMAN_LOCK_WAIT_BUDGET.as_secs_f64(),
    );
    std::thread::sleep(delay);
    true
}

/// In a test build, podman never runs with the user's home or the host's
/// store: a test must hold its own cache root
/// (`image_source::test_seam::cache_root_at`), and `command` then runs with
/// its home in `<root>/podman-home` and with two configuration files the seam
/// writes there. The storage configuration puts graphroot and runroot inside
/// that home: HOME alone moves only rootless podman, and rootful podman (uid
/// 0, as on CI hosts) takes its store from storage.conf whatever HOME says.
/// The engine override puts podman's temporary directory (its liveness
/// markers, events log and exit files) inside that home too, with file locks
/// kept there, instead of the host's /run/libpod and its shared memory lock
/// table, which concurrent tests with separate stores would otherwise share.
/// The two move together, so a test's podman never pairs its own temporary
/// directory with the host's lock table. The XDG base directories and the
/// environment's CONTAINERS_CONF are removed. A test that reaches podman
/// without a cache root panics here, naming the seam, rather than writing
/// podman's storage into the user's home or the host's. Not compiled outside
/// tests.
#[cfg(test)]
pub(crate) fn isolate_for_test(command: &mut Command) {
    let Some(root) = crate::app::image_source::test_seam::cache_root() else {
        panic!(
            "a test reached podman without its own cache root: hold \
             image_source::test_seam::cache_root_at(<a temporary folder>) for the test, \
             so podman's storage never goes into the user's home"
        );
    };
    let home = root.join("podman-home");
    std::fs::create_dir_all(&home).expect("a test's podman home in its own cache root");
    let storage_conf = test_conf(
        &home,
        "storage.conf",
        &format!(
            "[storage]\ngraphroot = \"{}\"\nrunroot = \"{}\"\n",
            toml_path(&home.join("storage")),
            toml_path(&home.join("run")),
        ),
    );
    let engine_conf = test_conf(
        &home,
        "containers-override.conf",
        &format!(
            "[engine]\ntmp_dir = \"{}\"\nlock_type = \"file\"\n",
            toml_path(&home.join("libpod-tmp")),
        ),
    );
    command
        .env("HOME", home)
        .env("CONTAINERS_STORAGE_CONF", storage_conf)
        .env("CONTAINERS_CONF_OVERRIDE", engine_conf)
        .env_remove("XDG_DATA_HOME")
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("XDG_CACHE_HOME")
        .env_remove("CONTAINERS_CONF");
}

/// `path` as the body of a TOML basic string, refusing what would need escaping.
#[cfg(test)]
fn toml_path(path: &std::path::Path) -> String {
    let text = path
        .to_str()
        .expect("a test's podman home is UTF-8")
        .to_owned();
    assert!(
        !text.contains(['"', '\\', '\n']),
        "a test's podman home {text:?} cannot be written as a TOML string as it is"
    );
    text
}

/// Write `contents` as `<home>/<name>` for a test's podman. Each call writes the
/// same bytes to a file of its own and renames it into place, so a concurrent
/// reader never sees a partial file.
#[cfg(test)]
fn test_conf(home: &std::path::Path, name: &str, contents: &str) -> std::path::PathBuf {
    let conf = home.join(name);
    let staged = home.join(format!(
        ".{name}.{}.{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    std::fs::write(&staged, contents).expect("writing a test's podman configuration");
    std::fs::rename(&staged, &conf).expect("placing a test's podman configuration");
    conf
}

/// Run a podman command and capture stdout, mapping a nonzero exit to an error
/// that includes podman's own stderr (which is where its diagnostics go).
fn podman_output(args: &[&str]) -> Result<String, Error> {
    podman_output_from(PODMAN, args)
}

/// [`podman_output`] from `program`, so a test can name its own fixture
/// instead of depending on whatever podman the host has.
fn podman_output_from(program: &str, args: &[&str]) -> Result<String, Error> {
    let started = std::time::Instant::now();
    let mut attempt = 0;
    loop {
        let mut command = Command::new(program);
        #[cfg(test)]
        isolate_for_test(&mut command);
        let output = command
            .args(args)
            .stdin(Stdio::null())
            .output()
            .with_context(|| {
                format!(
                    "Failed to run `{PODMAN} {}`. `hermit oci` needs a rootless \
                     `{PODMAN}` on PATH.",
                    args.join(" ")
                )
            })?;
        if output.status.success() {
            return Ok(String::from_utf8_lossy(&output.stdout).trim().to_string());
        }
        let stderr = String::from_utf8_lossy(&output.stderr);
        attempt += 1;
        if !podman_database_locked(&stderr) || !wait_for_podman_lock(attempt, started) {
            return Err(Error::msg(format!(
                "`{PODMAN} {}` failed ({}): {}",
                args.join(" "),
                output.status,
                stderr.trim()
            )));
        }
    }
}

impl PodmanStore {
    /// Detect a usable local image store. Returns `Ok(None)` when podman is
    /// absent or reports no store, so callers can fall back rather than fail.
    pub fn probe() -> Result<Option<Self>, Error> {
        Self::probe_from(PODMAN)
    }

    /// [`Self::probe`] from `program`; see [`podman_output_from`].
    fn probe_from(program: &str) -> Result<Option<Self>, Error> {
        match podman_output_from(program, &["info", "--format", "{{.Store.GraphRoot}}"]) {
            Ok(graph_root) if !graph_root.is_empty() => Ok(Some(Self { graph_root })),
            // A podman that exists but cannot report a store is not usable, and
            // neither is a missing podman. Both are "no store here".
            _ => Ok(None),
        }
    }

    pub fn graph_root(&self) -> &str {
        &self.graph_root
    }

    /// List the images in the store. `all` includes untagged intermediates.
    pub fn list(&self, all: bool) -> Result<Vec<ImageSummary>, Error> {
        let mut args = vec!["images", "--format", "json"];
        if all {
            args.push("--all");
        }
        let stdout = podman_output(&args)?;
        if stdout.is_empty() {
            return Ok(Vec::new());
        }
        serde_json::from_str(&stdout)
            .context("Failed to parse `podman images --format json` output")
    }

    /// Resolve a reference to the store's canonical image identity **without
    /// touching the network**.
    ///
    /// `podman pull --policy=never` is the right primitive here: it accepts
    /// every reference form (tag, short id, full id, `name@sha256:...`),
    /// returns the canonical 64-hex ID, and is guaranteed not to contact a
    /// registry. That last property is what makes this safe to call on the
    /// normal `hermit oci run` path — resolution never silently downloads.
    pub fn resolve(&self, reference: &str) -> Result<ResolvedImage, Error> {
        let id = podman_output(&["pull", "--policy=never", reference]).map_err(|e| {
            Error::msg(format!(
                "No local image matches {reference:?} in the store at {}. \
                 Use `hermit oci ls` to see what is available, or \
                 `hermit oci pull {reference}` to download it.\n  ({e})",
                self.graph_root
            ))
        })?;
        self.identify(reference, &id)
    }

    /// Download `reference` into the store, then resolve it. This is the only
    /// method here that contacts a registry.
    pub fn pull(&self, reference: &str) -> Result<ResolvedImage, Error> {
        let id = podman_output(&["pull", reference]).map_err(|e| {
            Error::msg(format!(
                "Failed to pull {reference:?}. If the registry is reachable only \
                 through a proxy, run hermit under that proxy.\n  ({e})"
            ))
        })?;
        self.identify(reference, &id)
    }

    /// Turn a store-reported ID into a [`ResolvedImage`], attaching the
    /// manifest digest when the store records one.
    fn identify(&self, reference: &str, id: &str) -> Result<ResolvedImage, Error> {
        let id = normalize_image_id(id).ok_or_else(|| {
            Error::msg(format!(
                "podman returned an unrecognized image id for {reference:?}: {id:?}"
            ))
        })?;
        // An image built locally has no manifest digest until it is pushed or
        // pulled, so a missing digest is normal and must not be an error.
        let digest = podman_output(&["image", "inspect", &id, "--format", "{{.Digest}}"])
            .ok()
            .filter(|d| d.starts_with("sha256:"));
        let repo_digests =
            podman_output(&["image", "inspect", &id, "--format", "{{json .RepoDigests}}"])
                .ok()
                .and_then(|json| serde_json::from_str(&json).ok())
                .unwrap_or_default();
        Ok(ResolvedImage {
            reference: reference.to_string(),
            id,
            digest,
            repo_digests,
        })
    }

    /// The image's declared `Config.Env` and `Config.WorkingDir`.
    pub fn config(&self, image: &ResolvedImage) -> Result<ImageRunConfig, Error> {
        let stdout = podman_output(&[
            "image",
            "inspect",
            &image.id,
            "--format",
            "{{json .Config}}",
        ])?;
        let raw: RawConfig = serde_json::from_str(&stdout)
            .context("Failed to parse `podman image inspect` config output")?;
        Ok(ImageRunConfig {
            env: raw
                .env
                .unwrap_or_default()
                .iter()
                .filter_map(|entry| entry.split_once('='))
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            workdir: raw.working_dir.filter(|w| !w.is_empty() && w != "/"),
            cmd: raw.cmd.unwrap_or_default(),
            entrypoint: raw.entrypoint.unwrap_or_default(),
        })
    }

    /// The overlay directories backing this image's filesystem, in the order
    /// an `overlay` mount wants them (topmost first).
    ///
    /// This is what makes a future copy-free materialization possible: the
    /// merged rootfs can be mounted directly from the store's own layers inside
    /// hermit's user namespace, instead of being copied out.
    pub fn overlay_dirs(&self, image: &ResolvedImage) -> Result<Vec<String>, Error> {
        let stdout = podman_output(&[
            "image",
            "inspect",
            &image.id,
            "--format",
            "{{json .GraphDriver}}",
        ])?;
        let graph: GraphDriver = serde_json::from_str(&stdout)
            .context("Failed to parse `podman image inspect` GraphDriver output")?;
        if graph.name != "overlay" {
            return Err(Error::msg(format!(
                "image {} uses the {:?} storage driver; only `overlay` exposes \
                 mountable layer directories",
                image.id, graph.name
            )));
        }
        Ok(overlay_layer_order(
            graph.data.get("UpperDir").map(String::as_str),
            graph.data.get("LowerDir").map(String::as_str),
        ))
    }
}

/// The subset of an image's config that affects how hermit runs it.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct ImageRunConfig {
    pub env: Vec<(String, String)>,
    pub workdir: Option<String>,
    pub cmd: Vec<String>,
    pub entrypoint: Vec<String>,
}

#[derive(Deserialize)]
struct RawConfig {
    #[serde(rename = "Env")]
    env: Option<Vec<String>>,
    #[serde(rename = "WorkingDir")]
    working_dir: Option<String>,
    #[serde(rename = "Cmd")]
    cmd: Option<Vec<String>>,
    #[serde(rename = "Entrypoint")]
    entrypoint: Option<Vec<String>>,
}

#[derive(Deserialize)]
struct GraphDriver {
    #[serde(rename = "Name")]
    name: String,
    #[serde(rename = "Data", default)]
    data: BTreeMap<String, String>,
}

/// Assemble the overlay layer list, topmost first.
///
/// podman reports `UpperDir` (the image's own top layer) separately from the
/// colon-separated `LowerDir` chain, and `LowerDir` is absent entirely for a
/// single-layer image. An `overlay` mount wants all of them as `lowerdir` in
/// topmost-first order, because hermit supplies its own writable upper layer.
fn overlay_layer_order(upper: Option<&str>, lower: Option<&str>) -> Vec<String> {
    let mut dirs = Vec::new();
    if let Some(upper) = upper.map(str::trim).filter(|u| !u.is_empty()) {
        dirs.push(upper.to_string());
    }
    if let Some(lower) = lower {
        dirs.extend(
            lower
                .split(':')
                .map(str::trim)
                .filter(|d| !d.is_empty())
                .map(str::to_string),
        );
    }
    dirs
}

/// Accept the forms podman prints for an image id and reduce them to bare
/// 64-hex. `podman pull` prints the bare id; some paths print `sha256:<id>`.
fn normalize_image_id(raw: &str) -> Option<String> {
    let candidate = raw.trim();
    let candidate = candidate.strip_prefix("sha256:").unwrap_or(candidate);
    (candidate.len() == 64 && candidate.chars().all(|c| c.is_ascii_hexdigit()))
        .then(|| candidate.to_ascii_lowercase())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Write an executable fixture that answers podman's two `info`
    /// queries from the configuration the isolation seam gave it, and
    /// refuses anything else.
    ///
    /// The fixture isn't a podman, and it doesn't claim to be: what this
    /// module owns is which home, storage configuration and engine override
    /// every podman command runs with, plus how the probe reads the answer.
    /// The fixture checks that contract from inside the child process (the
    /// configuration lives under `$HOME`, the XDG directories and an
    /// inherited `CONTAINERS_CONF` are gone, locks are files) and reports
    /// the graphroot and runroot the configuration names, marking its
    /// temporary directory as podman does on first use. A host's real podman
    /// can't make those assertions deterministic: it may be absent, or
    /// present but unable to set up a user namespace, and neither fact says
    /// anything about this code.
    fn podman_fixture(dir: &std::path::Path) -> std::path::PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join("podman-fixture");
        std::fs::write(
            &path,
            r##"#!/bin/sh
fail() { echo "podman fixture: $1" >&2; exit 42; }
[ -n "${HOME:-}" ] || fail "HOME is unset"
[ -n "${CONTAINERS_STORAGE_CONF:-}" ] || fail "CONTAINERS_STORAGE_CONF is unset"
[ -n "${CONTAINERS_CONF_OVERRIDE:-}" ] || fail "CONTAINERS_CONF_OVERRIDE is unset"
[ -z "${XDG_DATA_HOME:-}" ] || fail "XDG_DATA_HOME survived"
[ -z "${XDG_CONFIG_HOME:-}" ] || fail "XDG_CONFIG_HOME survived"
[ -z "${XDG_CACHE_HOME:-}" ] || fail "XDG_CACHE_HOME survived"
[ -z "${CONTAINERS_CONF:-}" ] || fail "CONTAINERS_CONF survived"
case "$CONTAINERS_STORAGE_CONF" in "$HOME"/*) ;; *) fail "storage.conf is outside HOME" ;; esac
case "$CONTAINERS_CONF_OVERRIDE" in "$HOME"/*) ;; *) fail "the engine override is outside HOME" ;; esac
value() { sed -n "s/^$2 = \"\([^\"]*\)\"$/\1/p" "$1"; }
graph=$(value "$CONTAINERS_STORAGE_CONF" graphroot)
run=$(value "$CONTAINERS_STORAGE_CONF" runroot)
tmp=$(value "$CONTAINERS_CONF_OVERRIDE" tmp_dir)
[ "$(value "$CONTAINERS_CONF_OVERRIDE" lock_type)" = file ] || fail "locks aren't files"
for path in "$graph" "$run" "$tmp"; do
    case "$path" in "$HOME"/*) ;; *) fail "$path is outside HOME" ;; esac
done
mkdir -p "$tmp/locks" || fail "can't make the temporary directory"
: > "$tmp/alive" || fail "can't mark the temporary directory alive"
case "$*" in
    'info --format {{.Store.GraphRoot}}') printf '%s\n' "$graph" ;;
    'info --format {{.Store.RunRoot}}') printf '%s\n' "$run" ;;
    *) fail "unexpected arguments: $*" ;;
esac
"##,
        )
        .expect("write the podman fixture");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
            .expect("make the podman fixture executable");
        path
    }

    /// With a test's own cache root held, the store podman reports, its
    /// graphroot and its runroot, lies under that root's podman home, never in
    /// the user's home or the host's store, whatever the uid; and podman's
    /// temporary directory and its file locks are there too. Without the
    /// isolation the fixture refuses, because it finds no configuration under
    /// its home. An inherited home, XDG directories and `CONTAINERS_CONF`
    /// don't survive the seam either.
    #[test]
    fn a_held_cache_root_puts_podmans_store_under_it() {
        let root = tempfile::tempdir().expect("a test cache root");
        let fixture_dir = tempfile::tempdir().expect("a fixture directory");
        let fixture = podman_fixture(fixture_dir.path());
        let program = fixture.to_str().expect("a UTF-8 fixture path");
        let _root = crate::app::image_source::test_seam::cache_root_at(root.path());
        let home = root.path().join("podman-home");

        // Poison every variable the seam owns, then let it run: the fixture
        // checks from inside that none of them survived.
        let mut poisoned = Command::new(&fixture);
        poisoned
            .env("HOME", "/nonexistent/poison")
            .env("XDG_DATA_HOME", "/nonexistent/poison")
            .env("XDG_CONFIG_HOME", "/nonexistent/poison")
            .env("XDG_CACHE_HOME", "/nonexistent/poison")
            .env("CONTAINERS_CONF", "/nonexistent/poison.conf");
        isolate_for_test(&mut poisoned);
        let output = poisoned
            .args(["info", "--format", "{{.Store.GraphRoot}}"])
            .stdin(Stdio::null())
            .output()
            .expect("run the fixture under the seam");
        assert!(
            output.status.success(),
            "the fixture refused the isolated environment: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&output.stdout).trim(),
            home.join("storage").to_str().unwrap()
        );

        // The same fixture without the seam refuses, so the assertions above
        // discriminate: they aren't true of any environment.
        let unisolated = Command::new(&fixture)
            .env("HOME", root.path())
            .env_remove("CONTAINERS_STORAGE_CONF")
            .env_remove("CONTAINERS_CONF_OVERRIDE")
            .args(["info", "--format", "{{.Store.GraphRoot}}"])
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert!(
            !unisolated.status.success(),
            "the fixture accepted no isolation"
        );

        let store = PodmanStore::probe_from(program)
            .expect("probing podman under the test's own home")
            .expect("the fixture reports a store, so the probe must find one");
        assert_eq!(store.graph_root(), home.join("storage").to_str().unwrap());
        let run_root = podman_output_from(program, &["info", "--format", "{{.Store.RunRoot}}"])
            .expect("podman reports its run root under the test's own home");
        assert_eq!(run_root.trim(), home.join("run").to_str().unwrap());
        for entry in ["alive", "locks"] {
            let path = home.join("libpod-tmp").join(entry);
            assert!(
                path.exists(),
                "podman did not use the test's own temporary directory: {} is missing",
                path.display()
            );
        }
    }

    /// A podman that can't initialize reports no store, and the error that
    /// says why reaches the caller. The probe's `None` is the product
    /// contract (callers fall back), not a test passing over a failure: the
    /// fixture fails the way rootless podman fails without a user namespace,
    /// and this pins both halves.
    #[test]
    fn a_podman_that_cannot_initialize_reports_no_store_and_keeps_its_error() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().expect("a test cache root");
        let fixture_dir = tempfile::tempdir().expect("a fixture directory");
        let fixture = fixture_dir.path().join("podman-failing");
        std::fs::write(
            &fixture,
            "#!/bin/sh\necho 'Error: cannot set up namespace using \"/usr/bin/newuidmap\": \
             exit status 1' >&2\nexit 125\n",
        )
        .unwrap();
        std::fs::set_permissions(&fixture, std::fs::Permissions::from_mode(0o755)).unwrap();
        let program = fixture.to_str().unwrap();
        let _root = crate::app::image_source::test_seam::cache_root_at(root.path());
        let error = podman_output_from(program, &["info", "--format", "{{.Store.GraphRoot}}"])
            .expect_err("a podman that can't initialize isn't a success");
        let detail = format!("{error:#}");
        assert!(
            detail.contains("failed") && detail.contains("cannot set up namespace"),
            "{detail}"
        );
        assert!(
            PodmanStore::probe_from(program).unwrap().is_none(),
            "an unusable podman reports no store here"
        );
        // A podman that isn't there at all takes the same contract.
        assert!(
            PodmanStore::probe_from("/nonexistent/hermit-no-such-podman")
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn normalize_image_id_accepts_bare_and_prefixed_hex() {
        let id = "1ee23df5e47b5b7331304af929f5461f9f516f5c166c3031832d2adfd22f323c";
        assert_eq!(normalize_image_id(id).as_deref(), Some(id));
        assert_eq!(
            normalize_image_id(&format!("sha256:{id}")).as_deref(),
            Some(id)
        );
        assert_eq!(
            normalize_image_id(&format!("  {id}\n")).as_deref(),
            Some(id)
        );
        assert_eq!(
            normalize_image_id(&id.to_ascii_uppercase()).as_deref(),
            Some(id),
            "podman ids are case-insensitive hex; normalize to lowercase"
        );
    }

    // A short id is a *reference*, not an identity: accepting one here would
    // reintroduce exactly the aliasing that keying on the resolved id removes.
    #[test]
    fn normalize_image_id_rejects_short_ids_and_non_hex() {
        assert_eq!(normalize_image_id("1ee23df5e47b"), None);
        assert_eq!(normalize_image_id(""), None);
        assert_eq!(normalize_image_id("not-an-id"), None);
        // 64 chars but not hex.
        assert_eq!(normalize_image_id(&"z".repeat(64)), None);
    }

    // A single-layer image reports no LowerDir at all; the upper layer alone is
    // the whole filesystem.
    #[test]
    fn overlay_layer_order_handles_single_layer_image() {
        assert_eq!(
            overlay_layer_order(Some("/store/overlay/aaa/diff"), None),
            vec!["/store/overlay/aaa/diff".to_string()]
        );
    }

    // Multi-layer: upper first, then the LowerDir chain in the order podman
    // already gives it (topmost first).
    #[test]
    fn overlay_layer_order_puts_upper_before_the_lower_chain() {
        assert_eq!(
            overlay_layer_order(
                Some("/store/overlay/top/diff"),
                Some("/store/overlay/mid/diff:/store/overlay/base/diff"),
            ),
            vec![
                "/store/overlay/top/diff".to_string(),
                "/store/overlay/mid/diff".to_string(),
                "/store/overlay/base/diff".to_string(),
            ]
        );
    }

    #[test]
    fn overlay_layer_order_skips_empty_components() {
        assert_eq!(
            overlay_layer_order(Some("  "), Some("/a/diff::/b/diff:")),
            vec!["/a/diff".to_string(), "/b/diff".to_string()]
        );
        assert!(overlay_layer_order(None, None).is_empty());
    }

    #[test]
    fn image_summary_display_name_falls_back_for_untagged_images() {
        let untagged = ImageSummary {
            id: "a".repeat(64),
            names: None,
            size: 0,
        };
        assert_eq!(untagged.display_name(), "<none>");

        let named = ImageSummary {
            id: "b".repeat(64),
            names: Some(vec!["localhost/example:1".to_string()]),
            size: 1,
        };
        assert_eq!(named.display_name(), "localhost/example:1");
    }

    #[test]
    fn database_locked_matches_only_the_lock_diagnostic() {
        assert!(podman_database_locked(
            "Error: database locked: timeout waiting for database lock"
        ));
        assert!(!podman_database_locked("Error: no such image"));
        assert!(!podman_database_locked(""));
    }

    #[test]
    fn lock_wait_refuses_once_the_budget_is_spent() {
        let spent = std::time::Instant::now()
            - (PODMAN_LOCK_WAIT_BUDGET + std::time::Duration::from_secs(1));
        assert!(!wait_for_podman_lock(1, spent));
    }
}
