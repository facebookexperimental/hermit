/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! End-to-end coverage for the local `--image` inputs
//! (`--image=oci-dir:...` and `--image=docker-archive:...`): both formats
//! materialize and run a no-libc guest with identical trees,
//! malformed inputs are refused by name with exit 125 before any guest
//! starts, and the pre-existing podman-store path keeps working (driven by
//! a scripted fake `podman`), while prefixed runs never invoke podman.
//!
//! Fixtures are built in-test from the same layer tars — no network, no
//! real podman. The guest is a no-libc binary (`cc -nostdlib
//! -nodefaultlibs -static`, raw syscalls only), because the image rootfs
//! contains nothing but the fixture and the pinned validation root has
//! no static libc to link a `cc -static` guest against.

#[path = "common/hermit_binary.rs"]
mod hermit_test;

use std::collections::BTreeMap;
use std::io::Write;
use std::os::unix::fs::MetadataExt;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::process::Output;
use std::sync::OnceLock;

const GUEST_MTIME: i64 = 1_650_000_000;
const APPDIR_MTIME: i64 = 1_600_000_123;

static GUEST: OnceLock<PathBuf> = OnceLock::new();

/// The no-libc guest: prints a marker, the image-declared env, and its
/// working directory so tests can prove config application. It uses raw
/// x86_64 syscalls (write, getcwd, exit) from its own `_start` and links
/// with `-nostdlib -nodefaultlibs`, so building it needs no libc at all —
/// the pinned validation root ships no static libc for `cc -static`.
/// Its stdout is byte-for-byte the old libc guest's: the marker line,
/// `TEST_ENV=`/`STORE_ENV=` (or `(unset)`), and `CWD=` when getcwd
/// succeeds.
fn guest_binary() -> &'static Path {
    GUEST.get_or_init(|| {
        let build_root = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join("image-archive-guest")
            .join(std::process::id().to_string());
        std::fs::create_dir_all(&build_root).expect("create guest build dir");
        let source = build_root.join("guest.c");
        std::fs::write(
            &source,
            r#"
/* No-libc guest: raw x86_64 syscalls only (write=1, getcwd=79, exit=60). */
typedef unsigned long u64;
static inline long sys3(long n, long a, long b, long c) {
    long ret;
    __asm__ volatile("syscall" : "=a"(ret)
                     : "a"(n), "D"(a), "S"(b), "d"(c)
                     : "rcx", "r11", "memory");
    return ret;
}
static u64 slen(const char *s) {
    u64 n = 0;
    while (s[n] != '\0') n++;
    return n;
}
static void write_str(const char *s) {
    u64 left = slen(s);
    const char *p = s;
    while (left > 0) {
        long w = sys3(1, 1, (long)p, (long)left);
        if (w <= 0) return;
        p += w;
        left -= (u64)w;
    }
}
static const char *find_env(char **envp, const char *name) {
    u64 nlen = slen(name);
    for (u64 i = 0; envp[i] != 0; i++) {
        const char *e = envp[i];
        u64 j = 0;
        while (j < nlen && e[j] == name[j]) j++;
        if (j == nlen && e[j] == '=') return e + nlen + 1;
    }
    return "(unset)";
}
static char cwd_buf[4096];
static char io_buf[4096];
/* Mount-test operations, one per guest argument after argv[0]:
 * "read:<path>" prints FILE <path>=<contents> (or =ERR<errno>),
 * "write:<path>:<text>" writes and prints WROTE <path> (or ERR<errno>).
 * With no such arguments the guest's output is exactly as before. */
static void write_errno(long r) {
    long e = -r;
    char digits[24];
    int n = 0;
    if (e == 0) digits[n++] = '0';
    while (e > 0) { digits[n++] = (char)('0' + (e % 10)); e /= 10; }
    write_str("ERR");
    while (n > 0) { char c[2] = {digits[--n], '\0'}; write_str(c); }
}
static int has_prefix(const char *s, const char *prefix) {
    while (*prefix != '\0') {
        if (*s++ != *prefix++) return 0;
    }
    return 1;
}
static void guest_ops(char **argv, long argc) {
    for (long i = 1; i < argc; i++) {
        const char *arg = argv[i];
        if (has_prefix(arg, "read:")) {
            const char *path = arg + 5;
            long fd = sys3(2, (long)path, 0, 0);
            write_str("FILE ");
            write_str(path);
            write_str("=");
            if (fd < 0) {
                write_errno(fd);
            } else {
                long n;
                while ((n = sys3(0, fd, (long)io_buf, (long)sizeof(io_buf) - 1)) > 0) {
                    io_buf[n] = '\0';
                    write_str(io_buf);
                }
                if (n < 0) write_errno(n);
                sys3(3, fd, 0, 0);
            }
            write_str("\n");
        } else if (has_prefix(arg, "write:")) {
            const char *rest = arg + 6;
            const char *colon = rest;
            while (*colon != '\0' && *colon != ':') colon++;
            if (*colon != ':') continue;
            /* The path is rest[..colon-rest]; copy it out NUL-terminated. */
            char path[512];
            u64 plen = (u64)(colon - rest);
            if (plen >= sizeof(path)) continue;
            for (u64 j = 0; j < plen; j++) path[j] = rest[j];
            path[plen] = '\0';
            long fd = sys3(2, (long)path, 0x241, 0644);
            write_str("WROTE ");
            write_str(path);
            write_str("=");
            if (fd < 0) {
                write_errno(fd);
            } else {
                const char *text = colon + 1;
                long w = sys3(1, fd, (long)text, (long)slen(text));
                if (w < 0) write_errno(w); else write_str(text);
                sys3(3, fd, 0, 0);
            }
            write_str("\n");
        }
    }
}
void guest_main(long *stack) {
    long argc = stack[0];
    char **argv = (char **)(stack + 1);
    char **envp = argv + argc + 1;
    write_str("GUEST_MARKER=hello-from-image\n");
    guest_ops(argv, argc);
    write_str("TEST_ENV=");
    write_str(find_env(envp, "TEST_ENV"));
    write_str("\n");
    write_str("STORE_ENV=");
    write_str(find_env(envp, "STORE_ENV"));
    write_str("\n");
    long r = sys3(79, (long)cwd_buf, (long)sizeof(cwd_buf), 0);
    if (r > 0) {
        cwd_buf[sizeof(cwd_buf) - 1] = '\0';
        write_str("CWD=");
        write_str(cwd_buf);
        write_str("\n");
    }
}
__asm__(
    ".globl _start\n"
    "_start:\n"
    " mov %rsp, %rdi\n"
    " and $-16, %rsp\n"
    " call guest_main\n"
    " mov $60, %rax\n"
    " xor %edi, %edi\n"
    " syscall\n");
"#,
        )
        .expect("write guest source");
        let guest = build_root.join("guest");
        let output = Command::new("cc")
            .args([
                "-nostdlib",
                "-nodefaultlibs",
                "-ffreestanding",
                "-fno-builtin",
                "-static",
                "-O2",
                "-Wall",
                "-Wextra",
                "-Werror",
                "-o",
            ])
            .arg(&guest)
            .arg(&source)
            .output()
            .expect("failed to run cc for the image guest");
        assert!(
            output.status.success(),
            "image guest compilation failed:\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        guest
    })
}

// ---------------------------------------------------------------------------
// Layer fixture construction (shared verbatim by both image formats)
// ---------------------------------------------------------------------------

struct Entry {
    path: String,
    kind: tar::EntryType,
    mode: u32,
    mtime: u64,
    uid: u64,
    gid: u64,
    data: Vec<u8>,
    link: Option<String>,
}

fn entry(path: &str, kind: tar::EntryType, mode: u32, data: &[u8]) -> Entry {
    Entry {
        path: path.to_string(),
        kind,
        mode,
        mtime: 1_700_000_000,
        uid: 0,
        gid: 0,
        data: data.to_vec(),
        link: None,
    }
}

fn dir_entry(path: &str, mode: u32, mtime: u64) -> Entry {
    let mut e = entry(path, tar::EntryType::Directory, mode, b"");
    e.mtime = mtime;
    e
}

fn build_tar(entries: &[Entry]) -> Vec<u8> {
    let mut builder = tar::Builder::new(Vec::new());
    for e in entries {
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(e.kind);
        header.set_mode(e.mode);
        header.set_mtime(e.mtime);
        header.set_uid(e.uid);
        header.set_gid(e.gid);
        header.set_size(e.data.len() as u64);
        if let Some(link) = &e.link {
            header.set_link_name(link).unwrap();
        }
        if e.kind == tar::EntryType::Char {
            header.set_device_major(5).unwrap();
            header.set_device_minor(1).unwrap();
        }
        builder
            .append_data(&mut header, &e.path, e.data.as_slice())
            .unwrap();
    }
    builder.into_inner().unwrap()
}

/// The two fixture layers (plain tar bytes). Layer 1 carries a directory
/// tree with a guest binary, a hardlink, a symlink, a FIFO, a `/dev`
/// device entry to skip, and files later layers delete; layer 2 edits one
/// file, whiteouts one file, and makes one directory opaque.
fn fixture_layers(
    extra_layer1: &[Entry],
    layer1_patch: Option<(&str, &str)>,
) -> (Vec<u8>, Vec<u8>) {
    let guest = std::fs::read(guest_binary()).unwrap();
    let mut guest_entry = entry("bin/guest", tar::EntryType::Regular, 0o755, &guest);
    guest_entry.mtime = GUEST_MTIME as u64;
    guest_entry.uid = 1234;
    guest_entry.gid = 4321;
    let mut hardlink = entry("bin/guest-hard", tar::EntryType::Link, 0o755, b"");
    hardlink.link = Some("bin/guest".to_string());
    let mut symlink = entry("link.txt", tar::EntryType::Symlink, 0o777, b"");
    symlink.link = Some("etc/marker.txt".to_string());
    let mut layer1 = vec![
        dir_entry("bin", 0o755, 1_600_000_000),
        guest_entry,
        hardlink,
        dir_entry("etc", 0o755, 1_600_000_000),
        entry(
            "etc/marker.txt",
            tar::EntryType::Regular,
            0o640,
            b"hello-layer1\n",
        ),
        entry(
            "etc/to-delete.txt",
            tar::EntryType::Regular,
            0o644,
            b"gone\n",
        ),
        dir_entry("opt", 0o755, 1_600_000_000),
        dir_entry("opt/opaque", 0o755, 1_600_000_000),
        entry(
            "opt/opaque/old.txt",
            tar::EntryType::Regular,
            0o644,
            b"old\n",
        ),
        dir_entry("opt/appdir", 0o750, APPDIR_MTIME as u64),
        entry(
            "opt/appdir/data.txt",
            tar::EntryType::Regular,
            0o600,
            b"data\n",
        ),
        symlink,
        dir_entry("dev", 0o755, 1_600_000_000),
        entry("dev/console", tar::EntryType::Char, 0o600, b""),
        dir_entry("run", 0o755, 1_600_000_000),
        entry("run/myfifo", tar::EntryType::Fifo, 0o644, b""),
    ];
    for extra in extra_layer1 {
        layer1.push(Entry {
            path: extra.path.clone(),
            kind: extra.kind,
            mode: extra.mode,
            mtime: extra.mtime,
            uid: extra.uid,
            gid: extra.gid,
            data: extra.data.clone(),
            link: extra.link.clone(),
        });
    }
    let mut layer1 = build_tar(&layer1);
    if let Some((placeholder, target)) = layer1_patch {
        patch_entry_name(&mut layer1, placeholder, target);
    }
    let layer2 = build_tar(&[
        entry(
            "etc/marker.txt",
            tar::EntryType::Regular,
            0o640,
            b"hello-layer2\n",
        ),
        entry("etc/.wh.to-delete.txt", tar::EntryType::Regular, 0o644, b""),
        entry(
            "opt/opaque/.wh..wh..opq",
            tar::EntryType::Regular,
            0o644,
            b"",
        ),
        entry(
            "opt/opaque/new.txt",
            tar::EntryType::Regular,
            0o644,
            b"new\n",
        ),
    ]);
    (layer1, layer2)
}

/// Rewrite a built tar's placeholder entry name (same length) and fix the
/// header checksum: the tar writer refuses `..`/absolute names, so hostile
/// reader inputs are patched into a valid archive.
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

fn sha256_hex(data: &[u8]) -> String {
    detcore::Digest::new(data).to_string()
}

fn gzip(data: &[u8]) -> Vec<u8> {
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    encoder.write_all(data).unwrap();
    encoder.finish().unwrap()
}

fn config_bytes(diff_ids: &[String]) -> Vec<u8> {
    serde_json::to_vec(&serde_json::json!({
        "architecture": "amd64",
        "os": "linux",
        "created": "2024-01-01T00:00:00Z",
        "config": {
            "Env": ["TEST_ENV=from-image", "PATH=/bin:/usr/bin"],
            "WorkingDir": "/opt/appdir",
            "Cmd": ["/bin/guest"]
        },
        "rootfs": {
            "type": "layers",
            "diff_ids": diff_ids.iter().map(|d| format!("sha256:{d}")).collect::<Vec<_>>()
        }
    }))
    .unwrap()
}

/// One layer as stored: blob bytes plus its OCI media type.
struct StoredLayer {
    blob: Vec<u8>,
    media_type: &'static str,
}

const MT_TAR: &str = "application/vnd.oci.image.layer.v1.tar";
const MT_TAR_GZIP: &str = "application/vnd.oci.image.layer.v1.tar+gzip";
const MT_TAR_ZSTD: &str = "application/vnd.oci.image.layer.v1.tar+zstd";

fn blob_path(root: &Path, hex: &str) -> PathBuf {
    root.join("blobs").join("sha256").join(hex)
}

fn write_blob(root: &Path, bytes: &[u8]) -> String {
    let hex = sha256_hex(bytes);
    let path = blob_path(root, &hex);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, bytes).unwrap();
    hex
}

/// Write a complete OCI layout directory; returns the manifest digest hex.
fn write_oci_dir(root: &Path, config: &[u8], layers: &[StoredLayer]) -> String {
    std::fs::create_dir_all(root).unwrap();
    std::fs::write(
        root.join("oci-layout"),
        br#"{"imageLayoutVersion":"1.0.0"}"#,
    )
    .unwrap();
    let config_hex = write_blob(root, config);
    let layer_descriptors: Vec<_> = layers
        .iter()
        .map(|layer| {
            let hex = write_blob(root, &layer.blob);
            serde_json::json!({
                "mediaType": layer.media_type,
                "digest": format!("sha256:{hex}"),
                "size": layer.blob.len(),
            })
        })
        .collect();
    let manifest = serde_json::to_vec(&serde_json::json!({
        "schemaVersion": 2,
        "mediaType": "application/vnd.oci.image.manifest.v1+json",
        "config": {
            "mediaType": "application/vnd.oci.image.config.v1+json",
            "digest": format!("sha256:{config_hex}"),
            "size": config.len(),
        },
        "layers": layer_descriptors,
    }))
    .unwrap();
    let manifest_hex = write_blob(root, &manifest);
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
    manifest_hex
}

/// The valid OCI fixture: layer 1 plain, layer 2 gzip (gzip coverage), both
/// verified against diff_ids of the plain tars.
fn write_valid_oci_dir(root: &Path) {
    let (layer1, layer2) = fixture_layers(&[], None);
    let config = config_bytes(&[sha256_hex(&layer1), sha256_hex(&layer2)]);
    write_oci_dir(
        root,
        &config,
        &[
            StoredLayer {
                blob: layer1,
                media_type: MT_TAR,
            },
            StoredLayer {
                blob: gzip(&layer2),
                media_type: MT_TAR_GZIP,
            },
        ],
    );
}

/// Write a docker-archive outer tar from raw entries.
fn write_outer_tar(path: &Path, entries: &[Entry]) {
    std::fs::write(path, build_tar(entries)).unwrap();
}

fn outer_file(path: &str, data: &[u8]) -> Entry {
    entry(path, tar::EntryType::Regular, 0o644, data)
}

/// The valid docker-archive fixture with gzip-compressed layer tars
/// (`diff_id`s still name the plain tars).
fn write_valid_docker_archive_gzip(path: &Path) {
    let (layer1, layer2) = fixture_layers(&[], None);
    let config = config_bytes(&[sha256_hex(&layer1), sha256_hex(&layer2)]);
    let manifest = serde_json::to_vec(&serde_json::json!([{
        "Config": "config.json",
        "RepoTags": ["hermit-test:latest"],
        "Layers": ["layer1/layer.tar", "layer2/layer.tar"],
    }]))
    .unwrap();
    write_outer_tar(
        path,
        &[
            outer_file("config.json", &config),
            outer_file("layer1/layer.tar", &gzip(&layer1)),
            outer_file("layer2/layer.tar", &gzip(&layer2)),
            outer_file("manifest.json", &manifest),
        ],
    );
}

/// The valid docker-archive fixture over the same layers (plain layer tars,
/// the canonical `docker save` shape).
fn write_valid_docker_archive(path: &Path) {
    let (layer1, layer2) = fixture_layers(&[], None);
    let config = config_bytes(&[sha256_hex(&layer1), sha256_hex(&layer2)]);
    let manifest = serde_json::to_vec(&serde_json::json!([{
        "Config": "config.json",
        "RepoTags": ["hermit-test:latest"],
        "Layers": ["layer1/layer.tar", "layer2/layer.tar"],
    }]))
    .unwrap();
    write_outer_tar(
        path,
        &[
            outer_file("config.json", &config),
            outer_file("layer1/layer.tar", &layer1),
            outer_file("layer2/layer.tar", &layer2),
            outer_file("manifest.json", &manifest),
        ],
    );
}

// ---------------------------------------------------------------------------
// Running Hermit and inspecting the materialized cache
// ---------------------------------------------------------------------------

fn run_hermit(cache: &Path, args: &[String]) -> Output {
    let mut command = Command::new(hermit_test::hermit_binary());
    command
        .args(args)
        .env("XDG_CACHE_HOME", cache)
        .stdin(std::process::Stdio::null());
    hermit_test::hermit_output("hermit image run", &mut command)
}

fn run_image(cache: &Path, image: &str) -> Output {
    run_hermit(
        cache,
        &[
            "run".to_string(),
            format!("--image={image}"),
            "--strict".to_string(),
            "--".to_string(),
            "/bin/guest".to_string(),
        ],
    )
}

/// Run the guest with `hermit`'s working directory set, so `./`- and
/// `../`-prefixed local image paths resolve as a user's shell would.
fn run_image_in_dir(cache: &Path, cwd: &Path, image: &str) -> Output {
    let mut command = Command::new(hermit_test::hermit_binary());
    command
        .args([
            "run".to_string(),
            format!("--image={image}"),
            "--strict".to_string(),
            "--".to_string(),
            "/bin/guest".to_string(),
        ])
        .current_dir(cwd)
        .env("XDG_CACHE_HOME", cache)
        .stdin(std::process::Stdio::null());
    hermit_test::hermit_output("hermit image run (relative)", &mut command)
}

fn stdout_of(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr_of(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

/// The single materialized rootfs under a per-test XDG cache. Local images'
/// trees live in their own cache directory, `oci-rootfs-local`.
fn find_rootfs(cache: &Path) -> PathBuf {
    find_rootfs_in(cache, "oci-rootfs-local")
}

/// The single materialized rootfs in one cache directory (`oci-rootfs-local`
/// for local images, `oci-rootfs-store` for store images).
fn find_rootfs_in(cache: &Path, directory: &str) -> PathBuf {
    let base = cache.join("hermit").join(directory);
    let mut rootfs_dirs: Vec<PathBuf> = std::fs::read_dir(&base)
        .unwrap_or_else(|e| panic!("cache base {} unreadable: {e}", base.display()))
        .filter_map(|entry| entry.ok().map(|e| e.path().join("rootfs")))
        .filter(|p| p.is_dir())
        .collect();
    assert_eq!(
        rootfs_dirs.len(),
        1,
        "expected exactly one materialized rootfs under {}, found {rootfs_dirs:?}",
        base.display()
    );
    rootfs_dirs.pop().unwrap()
}

fn assert_guest_ran(output: &Output) {
    assert_eq!(
        output.status.code(),
        Some(0),
        "guest run failed\nstdout:\n{}\nstderr:\n{}",
        stdout_of(output),
        stderr_of(output)
    );
    let stdout = stdout_of(output);
    assert!(stdout.contains("GUEST_MARKER=hello-from-image"), "{stdout}");
    assert!(stdout.contains("TEST_ENV=from-image"), "{stdout}");
    assert!(stdout.contains("CWD=/opt/appdir"), "{stdout}");
}

/// The golden-tree expectations both formats must materialize.
fn assert_golden_tree(rootfs: &Path) {
    let read = |rel: &str| std::fs::read(rootfs.join(rel)).unwrap();
    assert_eq!(read("etc/marker.txt"), b"hello-layer2\n");
    assert_eq!(
        std::fs::metadata(rootfs.join("etc/marker.txt"))
            .unwrap()
            .permissions()
            .mode()
            & 0o7777,
        0o640
    );
    assert!(
        !rootfs.join("etc/to-delete.txt").exists(),
        "whiteout must delete"
    );
    assert!(
        !rootfs.join("opt/opaque/old.txt").exists(),
        "opaque must clear"
    );
    assert_eq!(read("opt/opaque/new.txt"), b"new\n");

    let guest_meta = std::fs::metadata(rootfs.join("bin/guest")).unwrap();
    assert_eq!(read("bin/guest"), std::fs::read(guest_binary()).unwrap());
    assert_eq!(guest_meta.permissions().mode() & 0o7777, 0o755);
    assert_eq!(guest_meta.mtime(), GUEST_MTIME);
    // SAFETY: getuid always succeeds.
    let uid = unsafe { libc::getuid() };
    assert_eq!(
        guest_meta.uid(),
        uid,
        "layer uid/gid flatten to the invoker"
    );

    let hard_meta = std::fs::metadata(rootfs.join("bin/guest-hard")).unwrap();
    assert_eq!(
        hard_meta.ino(),
        guest_meta.ino(),
        "hardlink shares the inode"
    );
    assert_eq!(
        std::fs::read_link(rootfs.join("link.txt")).unwrap(),
        PathBuf::from("etc/marker.txt")
    );

    let appdir_meta = std::fs::metadata(rootfs.join("opt/appdir")).unwrap();
    assert_eq!(appdir_meta.permissions().mode() & 0o7777, 0o750);
    assert_eq!(appdir_meta.mtime(), APPDIR_MTIME, "deferred dir mtime");
    assert_eq!(read("opt/appdir/data.txt"), b"data\n");

    let fifo_meta = std::fs::symlink_metadata(rootfs.join("run/myfifo")).unwrap();
    assert_eq!(
        fifo_meta.mode() & libc::S_IFMT,
        libc::S_IFIFO,
        "FIFO preserved"
    );

    // The device entry under dev/ is skipped; finish provides placeholders
    // for its own bind targets only, so dev/console is deterministically
    // ABSENT (Hermit never binds the host console into an image guest).
    match std::fs::symlink_metadata(rootfs.join("dev/console")) {
        Ok(meta) => panic!(
            "dev/console must be absent (skipped device), found mode {:o}",
            meta.mode()
        ),
        Err(e) => assert_eq!(e.kind(), std::io::ErrorKind::NotFound),
    }

    // finish_materialized_rootfs products, shared with the store path.
    assert_eq!(read("etc/hostname"), b"hermetic-container.local\n");
    assert!(rootfs.join("proc").is_dir() && rootfs.join("sys").is_dir());
    assert!(rootfs.join("dev/null").is_file() && !rootfs.join("dev/null").is_symlink());
    let env = String::from_utf8(read(".hermit-oci-env")).unwrap();
    assert!(env.contains("TEST_ENV=from-image"), "{env}");
    assert_eq!(read(".hermit-oci-workdir"), b"/opt/appdir\n");
    assert_eq!(read(".hermit-oci-cmd"), b"/bin/guest\n");

    // No whiteout markers survive anywhere in the tree.
    fn walk(dir: &Path) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            assert!(
                !entry.file_name().to_string_lossy().starts_with(".wh."),
                "whiteout marker survived at {}",
                entry.path().display()
            );
            if entry.path().is_dir() && !entry.path().is_symlink() {
                walk(&entry.path());
            }
        }
    }
    walk(rootfs);
}

/// A comparable snapshot of a rootfs tree for OCI/docker parity.
fn tree_snapshot(rootfs: &Path) -> BTreeMap<String, String> {
    fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<String, String>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            let rel = path
                .strip_prefix(root)
                .unwrap()
                .to_string_lossy()
                .into_owned();
            let meta = std::fs::symlink_metadata(&path).unwrap();
            let mode = meta.mode();
            let desc = if meta.file_type().is_symlink() {
                format!("symlink->{}", std::fs::read_link(&path).unwrap().display())
            } else if meta.is_dir() {
                format!("dir mode={:o}", mode & 0o7777)
            } else if mode & libc::S_IFMT == libc::S_IFIFO {
                format!("fifo mode={:o}", mode & 0o7777)
            } else {
                // No mtime here: finish-created files carry the host
                // wall-time of their run. Layer mtimes are asserted
                // exactly in assert_golden_tree for both formats.
                format!(
                    "file mode={:o} sha256={}",
                    mode & 0o7777,
                    sha256_hex(&std::fs::read(&path).unwrap())
                )
            };
            out.insert(rel, desc);
            if meta.is_dir() && !meta.file_type().is_symlink() {
                walk(root, &path, out);
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(rootfs, rootfs, &mut out);
    out
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[test]
fn oci_dir_materializes_runs_and_reuses_cache() {
    let tmp = tempfile::TempDir::new().unwrap();
    let cache = tmp.path().join("cache");
    let image_dir = tmp.path().join("oci-image");
    write_valid_oci_dir(&image_dir);
    let image = format!("oci-dir:{}", image_dir.display());

    assert_guest_ran(&run_image(&cache, &image));
    let rootfs = find_rootfs(&cache);
    assert_golden_tree(&rootfs);

    // A second run reuses the cached tree: a file the layers would
    // rewrite on re-materialization keeps the observer's edit instead.
    std::fs::write(rootfs.join("etc/marker.txt"), b"observer-edit\n").unwrap();
    assert_guest_ran(&run_image(&cache, &image));
    assert_eq!(
        std::fs::read(rootfs.join("etc/marker.txt")).unwrap(),
        b"observer-edit\n",
        "second run must reuse the cached tree, not re-apply layers"
    );
    assert_eq!(find_rootfs(&cache), rootfs, "same cache dir reused");
}

/// `--mount` and `--bind` compose with `--image`: a bind mount, a tmpfs,
/// and a `--bind` work directory land inside the rootfs at their guest
/// targets, a `readonly` bind refuses guest writes, and mounts Hermit
/// cannot install in a rootfs are refused by name before the guest runs.
#[test]
fn oci_dir_composes_with_mount_and_bind() {
    let tmp = tempfile::TempDir::new().unwrap();
    let cache = tmp.path().join("cache");
    let image_dir = tmp.path().join("oci-image");
    write_valid_oci_dir(&image_dir);
    let image = format!("oci-dir:{}", image_dir.display());

    let data = tmp.path().join("data");
    std::fs::create_dir_all(&data).unwrap();
    std::fs::write(data.join("input.txt"), b"from-bind-mount\n").unwrap();
    let work = tmp.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    std::fs::write(work.join("work.txt"), b"from-bind-flag\n").unwrap();

    // /data is not in the fixture image (created as a mountpoint),
    // /opt/appdir is (an existing directory target), /scratch is a
    // fresh tmpfs, and /work comes through --bind.
    let output = run_hermit(
        &cache,
        &[
            "run".to_string(),
            format!("--image={image}"),
            "--strict".to_string(),
            format!(
                "--mount=type=bind,source={},target=/data,readonly",
                data.display()
            ),
            "--mount=type=tmpfs,target=/scratch".to_string(),
            format!("--bind={}:/work", work.display()),
            "--".to_string(),
            "/bin/guest".to_string(),
            "read:/data/input.txt".to_string(),
            "write:/data/input.txt:nope".to_string(),
            "write:/scratch/scratch.txt:from-tmpfs".to_string(),
            "read:/scratch/scratch.txt".to_string(),
            "read:/work/work.txt".to_string(),
            "write:/work/out.txt:guest-output".to_string(),
            "read:/proc/self/mountinfo".to_string(),
        ],
    );
    assert_guest_ran(&output);
    let stdout = stdout_of(&output);
    assert!(
        stdout.contains("FILE /data/input.txt=from-bind-mount"),
        "{stdout}"
    );
    assert!(
        stdout.contains("WROTE /data/input.txt=ERR30"),
        "a readonly bind refuses the guest write with EROFS: {stdout}"
    );
    assert!(
        stdout.contains("WROTE /scratch/scratch.txt=from-tmpfs"),
        "{stdout}"
    );
    assert!(
        stdout.contains("FILE /scratch/scratch.txt=from-tmpfs"),
        "{stdout}"
    );
    assert!(
        stdout.contains("FILE /work/work.txt=from-bind-flag"),
        "{stdout}"
    );
    assert_eq!(
        std::fs::read(work.join("out.txt")).unwrap(),
        b"guest-output",
        "a writable --bind into the rootfs writes through to the host"
    );
    assert_eq!(
        std::fs::read(data.join("input.txt")).unwrap(),
        b"from-bind-mount\n",
        "the readonly bind's host source is unchanged"
    );
    // The guest's mount table shows each bind at its guest target as
    // its root, never the host source subpath (measured before the
    // rewrite: the /data row's root was the host tempdir subpath, and
    // the tmpfs row carried the host uid/gid).
    let mountinfo_row = |mountpoint: &str| {
        stdout
            .lines()
            .find(|line| line.split(' ').nth(4) == Some(mountpoint))
            .unwrap_or_else(|| panic!("no mountinfo row at {mountpoint}:\n{stdout}"))
            .to_string()
    };
    let data_row = mountinfo_row("/data");
    assert_eq!(
        data_row.split(' ').nth(3),
        Some("/data"),
        "the bind row's root is its guest target: {data_row}"
    );
    assert!(
        !stdout.contains(&data.display().to_string()),
        "the host bind source path leaked into the guest mount table:\n{stdout}"
    );
    let scratch_row = mountinfo_row("/scratch");
    assert!(
        !scratch_row.contains("uid=") && !scratch_row.contains("gid="),
        "the tmpfs row carries host ids in its superblock options: {scratch_row}"
    );

    // Determinism: the read-only composition under --verify --verify-strict
    // runs the guest twice and compares the runs; a writable bind would
    // let run one change run two's inputs, so this uses the readonly bind
    // and the (always empty at start) tmpfs only.
    let verified = run_hermit(
        &cache,
        &[
            "run".to_string(),
            format!("--image={image}"),
            "--strict".to_string(),
            "--verify".to_string(),
            "--verify-strict".to_string(),
            format!(
                "--mount=type=bind,source={},target=/data,readonly",
                data.display()
            ),
            "--mount=type=tmpfs,target=/scratch".to_string(),
            "--".to_string(),
            "/bin/guest".to_string(),
            "read:/data/input.txt".to_string(),
            "write:/scratch/scratch.txt:from-tmpfs".to_string(),
            "read:/scratch/scratch.txt".to_string(),
        ],
    );
    assert_eq!(
        verified.status.code(),
        Some(0),
        "verified image+mount run failed\nstdout:\n{}\nstderr:\n{}",
        stdout_of(&verified),
        stderr_of(&verified)
    );
    assert!(
        stdout_of(&verified).contains("FILE /data/input.txt=from-bind-mount"),
        "{}",
        stdout_of(&verified)
    );

    // Targets under /tmp, both spellings: prepared in the private /tmp
    // staging the guest's /tmp is bound from, not in the cached rootfs
    // (where the staging bind would hide the mountpoint).
    let under_tmp = run_hermit(
        &cache,
        &[
            "run".to_string(),
            format!("--image={image}"),
            "--strict".to_string(),
            format!(
                "--mount=type=bind,source={},target=/tmp/data,readonly",
                data.display()
            ),
            format!("--bind={}:/tmp/work", work.display()),
            "--".to_string(),
            "/bin/guest".to_string(),
            "read:/tmp/data/input.txt".to_string(),
            "read:/tmp/work/work.txt".to_string(),
            "write:/tmp/work/tmp-out.txt:from-tmp-bind".to_string(),
        ],
    );
    assert_guest_ran(&under_tmp);
    let stdout = stdout_of(&under_tmp);
    assert!(
        stdout.contains("FILE /tmp/data/input.txt=from-bind-mount"),
        "{stdout}"
    );
    assert!(
        stdout.contains("FILE /tmp/work/work.txt=from-bind-flag"),
        "{stdout}"
    );
    assert_eq!(
        std::fs::read(work.join("tmp-out.txt")).unwrap(),
        b"from-tmp-bind",
        "a --bind below /tmp in an image writes through to the host"
    );

    // Refusals, by name, before any guest runs.
    for (mount, named) in [
        (
            "--mount=type=volume,target=/data",
            "type=volume is not supported",
        ),
        ("--mount=type=tmpfs,target=/proc", "inside /proc"),
        (
            "--mount=type=tmpfs,target=relative",
            "must be an absolute path",
        ),
        ("--mount=target=/data", "bind mount with no source"),
        ("--bind=/srv:/proc", "inside /proc"),
        ("--bind=/srv:/", "would replace the whole OCI rootfs"),
    ] {
        let output = run_hermit(
            &cache,
            &[
                "run".to_string(),
                format!("--image={image}"),
                mount.to_string(),
                "--".to_string(),
                "/bin/guest".to_string(),
            ],
        );
        assert_ne!(output.status.code(), Some(0), "{mount} must refuse");
        let stderr = stderr_of(&output);
        assert!(stderr.contains(named), "{mount}: {stderr}");
        assert!(
            !stdout_of(&output).contains("GUEST_MARKER"),
            "{mount}: the guest must not run"
        );
    }
}

#[test]
fn docker_archive_materializes_runs_with_oci_tree_parity() {
    let tmp = tempfile::TempDir::new().unwrap();
    // OCI side.
    let oci_cache = tmp.path().join("cache-oci");
    let image_dir = tmp.path().join("oci-image");
    write_valid_oci_dir(&image_dir);
    assert_guest_ran(&run_image(
        &oci_cache,
        &format!("oci-dir:{}", image_dir.display()),
    ));
    let oci_rootfs = find_rootfs(&oci_cache);
    assert_golden_tree(&oci_rootfs);

    // Docker-archive side over the same layers.
    let docker_cache = tmp.path().join("cache-docker");
    let archive = tmp.path().join("image.tar");
    write_valid_docker_archive(&archive);
    assert_guest_ran(&run_image(
        &docker_cache,
        &format!("docker-archive:{}", archive.display()),
    ));
    let docker_rootfs = find_rootfs(&docker_cache);
    assert_golden_tree(&docker_rootfs);

    assert_eq!(
        tree_snapshot(&oci_rootfs),
        tree_snapshot(&docker_rootfs),
        "both formats must materialize identical trees"
    );
}

#[test]
fn relative_prefixed_paths_run_oci_and_gzip_docker_archive() {
    let tmp = tempfile::TempDir::new().unwrap();
    // `./` against the OCI layout (whose layer 2 is already gzip).
    let image_dir = tmp.path().join("oci-image");
    write_valid_oci_dir(&image_dir);
    let output = run_image_in_dir(
        &tmp.path().join("cache-rel-oci"),
        tmp.path(),
        "oci-dir:./oci-image",
    );
    assert_guest_ran(&output);
    assert_golden_tree(&find_rootfs(&tmp.path().join("cache-rel-oci")));
    // `../` against a docker-archive whose layer tars are gzip.
    let archive = tmp.path().join("image-gzip.tar");
    write_valid_docker_archive_gzip(&archive);
    let work = tmp.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    let output = run_image_in_dir(
        &tmp.path().join("cache-rel-docker"),
        &work,
        "docker-archive:../image-gzip.tar",
    );
    assert_guest_ran(&output);
    assert_golden_tree(&find_rootfs(&tmp.path().join("cache-rel-docker")));
}

/// H1 end to end: a root-level `.wh...` whiteout targets `..`; the run is
/// refused by name and nothing outside the (never-published) rootfs is
/// removed.
#[test]
fn whiteout_targeting_parent_is_refused_end_to_end() {
    let tmp = tempfile::TempDir::new().unwrap();
    let sentinel = tmp.path().join("host-sentinel.txt");
    std::fs::write(&sentinel, b"host").unwrap();
    let (layer1, layer2) = fixture_layers(
        &[entry(".wh...", tar::EntryType::Regular, 0o644, b"")],
        None,
    );
    let dir = tmp.path().join("whiteout-escape");
    let config = config_bytes(&[sha256_hex(&layer1), sha256_hex(&layer2)]);
    write_oci_dir(
        &dir,
        &config,
        &[
            StoredLayer {
                blob: layer1,
                media_type: MT_TAR,
            },
            StoredLayer {
                blob: layer2,
                media_type: MT_TAR,
            },
        ],
    );
    let output = run_image(
        &tmp.path().join("cache-whiteout"),
        &format!("oci-dir:{}", dir.display()),
    );
    assert_refused_by_name(&output, "whiteout escape", &["refusing whiteout"]);
    assert_eq!(std::fs::read(&sentinel).unwrap(), b"host");
}

/// H3 end to end: a top layer that replaces `etc` with a symlink to a
/// host directory is refused during finishing, and no hostname lands in
/// the host directory.
#[test]
fn symlinked_etc_is_refused_end_to_end_without_touching_host() {
    let tmp = tempfile::TempDir::new().unwrap();
    let outside = tmp.path().join("outside-etc");
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join("sentinel"), b"host").unwrap();
    let (layer1, _) = fixture_layers(&[], None);
    let mut etc_link = entry("etc", tar::EntryType::Symlink, 0o777, b"");
    etc_link.link = Some(outside.to_string_lossy().into_owned());
    let layer2 = build_tar(&[etc_link]);
    let dir = tmp.path().join("symlink-etc");
    let config = config_bytes(&[sha256_hex(&layer1), sha256_hex(&layer2)]);
    write_oci_dir(
        &dir,
        &config,
        &[
            StoredLayer {
                blob: layer1,
                media_type: MT_TAR,
            },
            StoredLayer {
                blob: layer2,
                media_type: MT_TAR,
            },
        ],
    );
    let output = run_image(
        &tmp.path().join("cache-symlink-etc"),
        &format!("oci-dir:{}", dir.display()),
    );
    assert_refused_by_name(&output, "symlinked etc", &["symlink"]);
    assert!(!outside.join("hostname").exists());
    assert_eq!(std::fs::read(outside.join("sentinel")).unwrap(), b"host");
}

/// M2: a partial tree left at the final cache location (marker gone, a
/// layer directory locked read-only) does not block the next run: the
/// retry publishes a fresh tree atomically.
#[test]
fn local_materialization_recovers_from_partial_tree() {
    let tmp = tempfile::TempDir::new().unwrap();
    let cache = tmp.path().join("cache");
    let image_dir = tmp.path().join("oci-image");
    write_valid_oci_dir(&image_dir);
    let image = format!("oci-dir:{}", image_dir.display());
    assert_guest_ran(&run_image(&cache, &image));
    let rootfs = find_rootfs(&cache);
    let cache_entry = rootfs.parent().unwrap().to_path_buf();
    // Simulate an interrupted/legacy partial tree at the final location.
    std::fs::remove_file(cache_entry.join(".hermit-oci-ready")).unwrap();
    std::fs::remove_file(rootfs.join("etc/marker.txt")).unwrap();
    std::fs::set_permissions(rootfs.join("etc"), std::fs::Permissions::from_mode(0o555)).unwrap();
    assert_guest_ran(&run_image(&cache, &image));
    let rootfs = find_rootfs(&cache);
    assert_golden_tree(&rootfs);
}

fn assert_refused_by_name(output: &Output, case: &str, needles: &[&str]) {
    assert_eq!(
        output.status.code(),
        Some(hermit::HERMIT_INTERNAL_FAILURE_EXIT),
        "{case}: expected exit 125, got {:?}\nstdout:\n{}\nstderr:\n{}",
        output.status.code(),
        stdout_of(output),
        stderr_of(output)
    );
    let stderr = stderr_of(output);
    for needle in needles {
        assert!(
            stderr.contains(needle),
            "{case}: stderr must name {needle:?}\nstderr:\n{stderr}"
        );
    }
    assert!(
        !stdout_of(output).contains("GUEST_MARKER"),
        "{case}: the guest must not have run\nstdout:\n{}",
        stdout_of(output)
    );
}

#[test]
fn malformed_local_images_are_refused_by_name() {
    struct Case {
        name: &'static str,
        image: String,
        needles: &'static [&'static str],
    }
    let tmp = tempfile::TempDir::new().unwrap();
    let mut cases: Vec<Case> = Vec::new();
    let mut add = |name: &'static str, image: String, needles: &'static [&'static str]| {
        cases.push(Case {
            name,
            image,
            needles,
        });
    };

    // Missing oci-dir path.
    add(
        "missing oci-dir",
        format!("oci-dir:{}/nope", tmp.path().display()),
        &["does not exist", "oci-dir"],
    );
    // Missing docker-archive path.
    add(
        "missing docker-archive",
        format!("docker-archive:{}/nope.tar", tmp.path().display()),
        &["does not exist", "podman save"],
    );
    // No index.json.
    let no_index = tmp.path().join("no-index");
    write_valid_oci_dir(&no_index);
    std::fs::remove_file(no_index.join("index.json")).unwrap();
    add(
        "no index.json",
        format!("oci-dir:{}", no_index.display()),
        &["no index.json"],
    );
    // Zero linux/amd64 manifests.
    let zero_amd64 = tmp.path().join("zero-amd64");
    write_valid_oci_dir(&zero_amd64);
    let index = std::fs::read_to_string(zero_amd64.join("index.json")).unwrap();
    std::fs::write(
        zero_amd64.join("index.json"),
        index.replace("\"amd64\"", "\"arm64\""),
    )
    .unwrap();
    add(
        "zero amd64",
        format!("oci-dir:{}", zero_amd64.display()),
        &["no linux/amd64 manifest"],
    );
    // Two linux/amd64 manifests.
    let two_amd64 = tmp.path().join("two-amd64");
    write_valid_oci_dir(&two_amd64);
    let mut index: serde_json::Value =
        serde_json::from_slice(&std::fs::read(two_amd64.join("index.json")).unwrap()).unwrap();
    let descriptor = index["manifests"][0].clone();
    index["manifests"].as_array_mut().unwrap().push(descriptor);
    std::fs::write(
        two_amd64.join("index.json"),
        serde_json::to_vec(&index).unwrap(),
    )
    .unwrap();
    add(
        "two amd64",
        format!("oci-dir:{}", two_amd64.display()),
        &["2 linux/amd64 manifests", "ambiguous"],
    );
    // Missing layer blob.
    let missing_blob = tmp.path().join("missing-blob");
    let (layer1, _) = fixture_layers(&[], None);
    write_valid_oci_dir(&missing_blob);
    std::fs::remove_file(blob_path(&missing_blob, &sha256_hex(&layer1))).unwrap();
    add(
        "missing blob",
        format!("oci-dir:{}", missing_blob.display()),
        &["missing blob"],
    );
    // Corrupted manifest blob (digest mismatch).
    let bad_manifest = tmp.path().join("bad-manifest");
    let (l1, l2) = fixture_layers(&[], None);
    let config = config_bytes(&[sha256_hex(&l1), sha256_hex(&l2)]);
    let manifest_hex = write_oci_dir(
        &bad_manifest,
        &config,
        &[
            StoredLayer {
                blob: l1.clone(),
                media_type: MT_TAR,
            },
            StoredLayer {
                blob: l2.clone(),
                media_type: MT_TAR,
            },
        ],
    );
    std::fs::write(blob_path(&bad_manifest, &manifest_hex), b"{}").unwrap();
    add(
        "manifest digest mismatch",
        format!("oci-dir:{}", bad_manifest.display()),
        &["manifest digest mismatch"],
    );
    // diff_id mismatch.
    let bad_diff = tmp.path().join("bad-diff");
    let config = config_bytes(&[sha256_hex(b"bogus"), sha256_hex(&l2)]);
    write_oci_dir(
        &bad_diff,
        &config,
        &[
            StoredLayer {
                blob: l1.clone(),
                media_type: MT_TAR,
            },
            StoredLayer {
                blob: l2.clone(),
                media_type: MT_TAR,
            },
        ],
    );
    add(
        "diff_id mismatch",
        format!("oci-dir:{}", bad_diff.display()),
        &["diff_id mismatch"],
    );
    // zstd layer.
    let zstd_dir = tmp.path().join("zstd");
    let config = config_bytes(&[sha256_hex(&l1), sha256_hex(&l2)]);
    write_oci_dir(
        &zstd_dir,
        &config,
        &[
            StoredLayer {
                blob: l1.clone(),
                media_type: MT_TAR,
            },
            StoredLayer {
                blob: vec![0x28, 0xb5, 0x2f, 0xfd, 0, 0],
                media_type: MT_TAR_ZSTD,
            },
        ],
    );
    add(
        "zstd layer",
        format!("oci-dir:{}", zstd_dir.display()),
        &["zstd", "not supported"],
    );
    // Device entry outside dev/.
    let (dl1, dl2) = fixture_layers(&[entry("usr/tty9", tar::EntryType::Char, 0o600, b"")], None);
    let device_dir = tmp.path().join("device");
    let config = config_bytes(&[sha256_hex(&dl1), sha256_hex(&dl2)]);
    write_oci_dir(
        &device_dir,
        &config,
        &[
            StoredLayer {
                blob: dl1,
                media_type: MT_TAR,
            },
            StoredLayer {
                blob: dl2,
                media_type: MT_TAR,
            },
        ],
    );
    add(
        "device outside dev",
        format!("oci-dir:{}", device_dir.display()),
        &["device entry", "outside /dev"],
    );
    // ../ traversal (patched into a valid tar) is refused. An
    // absolute entry is NOT: since the loader maps absolute layer
    // entries under the image root, it is staged confined there and
    // the guest runs. That case is asserted separately below.
    const TRAVERSAL_NEEDLES: &[&str] = &["path traversal"];
    for (name, placeholder, target, needles) in [
        ("traversal", "zz/evil", "../evil", TRAVERSAL_NEEDLES),
        // An absolute name carrying ".." stays refused end to end:
        // only a leading RootDir is mapped, never a parent component.
        (
            "abs-traversal",
            "za/zz/zz/evil",
            "/a/../../evil",
            TRAVERSAL_NEEDLES,
        ),
    ] {
        let (pl1, pl2) = fixture_layers(
            &[entry(placeholder, tar::EntryType::Regular, 0o644, b"x")],
            Some((placeholder, target)),
        );
        let dir = tmp.path().join(name);
        let config = config_bytes(&[sha256_hex(&pl1), sha256_hex(&pl2)]);
        write_oci_dir(
            &dir,
            &config,
            &[
                StoredLayer {
                    blob: pl1,
                    media_type: MT_TAR,
                },
                StoredLayer {
                    blob: pl2,
                    media_type: MT_TAR,
                },
            ],
        );
        add(
            match name {
                "traversal" => "path traversal",
                _ => "absolute path traversal",
            },
            format!("oci-dir:{}", dir.display()),
            needles,
        );
    }
    // Absolute entry "/abs/evil": staged CONFINED at rootfs/abs/evil
    // and the guest runs. Host confinement is proven falsifiably by
    // the writable-canary case right after: /abs is not writable on a
    // normal host, so it cannot serve as the canary itself.
    {
        let (pl1, pl2) = fixture_layers(
            &[entry("zabs/evil", tar::EntryType::Regular, 0o644, b"x")],
            Some(("zabs/evil", "/abs/evil")),
        );
        let dir = tmp.path().join("absolute");
        let config = config_bytes(&[sha256_hex(&pl1), sha256_hex(&pl2)]);
        write_oci_dir(
            &dir,
            &config,
            &[
                StoredLayer {
                    blob: pl1,
                    media_type: MT_TAR,
                },
                StoredLayer {
                    blob: pl2,
                    media_type: MT_TAR,
                },
            ],
        );
        let cache = tmp.path().join("cache-absolute");
        let output = run_image(&cache, &format!("oci-dir:{}", dir.display()));
        assert_guest_ran(&output);
        let rootfs = find_rootfs(&cache);
        assert_eq!(
            std::fs::read(rootfs.join("abs/evil")).unwrap(),
            b"x",
            "absolute entry must be staged confined under the rootfs"
        );
    }
    // Writable host canary, mirroring the loader unit test
    // applier_absolute_host_path_lands_under_rootfs_not_on_host: the
    // absolute name is a host path this test owns, so a loader that
    // accepts absolute names without confining them would succeed on
    // the host and only these checks catch it. The canary directory
    // is rooted directly under /tmp so the raw name always fits the
    // 100-byte tar name field patch_entry_name requires.
    {
        let canary_tmp = tempfile::Builder::new().tempdir_in("/tmp").unwrap();
        let outside = canary_tmp.path().join("abs-outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("secret"), b"host-secret").unwrap();
        let host_target = outside.join("evil");
        let name = host_target.to_str().unwrap().to_string();
        assert!(name.len() <= 100, "raw name must fit the tar name field");
        let placeholder = format!("z{}", &name[1..]);
        let (pl1, pl2) = fixture_layers(
            &[entry(&placeholder, tar::EntryType::Regular, 0o644, b"x")],
            Some((&placeholder, &name)),
        );
        let dir = tmp.path().join("absolute-canary");
        let config = config_bytes(&[sha256_hex(&pl1), sha256_hex(&pl2)]);
        write_oci_dir(
            &dir,
            &config,
            &[
                StoredLayer {
                    blob: pl1,
                    media_type: MT_TAR,
                },
                StoredLayer {
                    blob: pl2,
                    media_type: MT_TAR,
                },
            ],
        );
        let cache = tmp.path().join("cache-absolute-canary");
        let output = run_image(&cache, &format!("oci-dir:{}", dir.display()));
        assert_guest_ran(&output);
        assert!(!host_target.exists(), "host path written: {name}");
        let rootfs = find_rootfs(&cache);
        let mapped = rootfs.join(host_target.strip_prefix("/").unwrap());
        assert_eq!(
            std::fs::read(&mapped).unwrap(),
            b"x",
            "absolute host path must land confined under the rootfs"
        );
        assert_eq!(
            std::fs::read(outside.join("secret")).unwrap(),
            b"host-secret",
            "canary neighbor must be untouched"
        );
    }
    // Escaping hardlink.
    let mut escape = entry("escape", tar::EntryType::Link, 0o644, b"");
    escape.link = Some("/etc/passwd".to_string());
    let (hl1, hl2) = fixture_layers(&[escape], None);
    let hardlink_dir = tmp.path().join("hardlink");
    let config = config_bytes(&[sha256_hex(&hl1), sha256_hex(&hl2)]);
    write_oci_dir(
        &hardlink_dir,
        &config,
        &[
            StoredLayer {
                blob: hl1,
                media_type: MT_TAR,
            },
            StoredLayer {
                blob: hl2,
                media_type: MT_TAR,
            },
        ],
    );
    add(
        "escaping hardlink",
        format!("oci-dir:{}", hardlink_dir.display()),
        &["escaping hardlink"],
    );
    // Corrupt gzip layer.
    let corrupt_dir = tmp.path().join("corrupt-gzip");
    let (cl1, cl2) = fixture_layers(&[], None);
    let mut corrupt = gzip(&cl2);
    let mid = corrupt.len() / 2;
    corrupt[mid] ^= 0xff;
    corrupt[mid + 1] ^= 0xff;
    corrupt.truncate(corrupt.len() - 4);
    let config = config_bytes(&[sha256_hex(&cl1), sha256_hex(&cl2)]);
    write_oci_dir(
        &corrupt_dir,
        &config,
        &[
            StoredLayer {
                blob: cl1,
                media_type: MT_TAR,
            },
            StoredLayer {
                blob: corrupt,
                media_type: MT_TAR_GZIP,
            },
        ],
    );
    add(
        "corrupt gzip",
        format!("oci-dir:{}", corrupt_dir.display()),
        &["corrupt gzip"],
    );
    // docker-archive without manifest.json.
    let no_manifest = tmp.path().join("no-manifest.tar");
    let (nl1, _) = fixture_layers(&[], None);
    write_outer_tar(&no_manifest, &[outer_file("layer1/layer.tar", &nl1)]);
    add(
        "no manifest.json",
        format!("docker-archive:{}", no_manifest.display()),
        &["no manifest.json"],
    );
    // docker-archive with two images.
    let two_images = tmp.path().join("two-images.tar");
    let config = config_bytes(&[sha256_hex(&l1), sha256_hex(&l2)]);
    let one = serde_json::json!({
        "Config": "config.json",
        "RepoTags": ["a:latest"],
        "Layers": ["layer1/layer.tar", "layer2/layer.tar"],
    });
    let manifest = serde_json::to_vec(&serde_json::json!([one.clone(), one])).unwrap();
    write_outer_tar(
        &two_images,
        &[
            outer_file("config.json", &config),
            outer_file("layer1/layer.tar", &l1),
            outer_file("layer2/layer.tar", &l2),
            outer_file("manifest.json", &manifest),
        ],
    );
    add(
        "two images",
        format!("docker-archive:{}", two_images.display()),
        &["contains 2 images"],
    );
    // Truncated docker-archive.
    let truncated = tmp.path().join("truncated.tar");
    write_valid_docker_archive(&truncated);
    let bytes = std::fs::read(&truncated).unwrap();
    std::fs::write(&truncated, &bytes[..bytes.len() / 2]).unwrap();
    add(
        "truncated archive",
        format!("docker-archive:{}", truncated.display()),
        &["truncated or corrupt"],
    );
    // A plain rootfs tar is not a docker-archive.
    let plain = tmp.path().join("plain-rootfs.tar");
    let (rl1, _) = fixture_layers(&[], None);
    std::fs::write(&plain, &rl1).unwrap();
    add(
        "plain rootfs tar",
        format!("docker-archive:{}", plain.display()),
        &["no manifest.json", "plain rootfs tar"],
    );
    // Bare-relative prefixed path.
    add(
        "bare relative",
        "oci-dir:some-image".to_string(),
        &["bare relative path", "./some-image"],
    );

    for (i, case) in cases.iter().enumerate() {
        let cache = tmp.path().join(format!("cache-{i}"));
        let output = run_image(&cache, &case.image);
        assert_refused_by_name(&output, case.name, case.needles);
    }
}

/// A scripted `podman` that records argv and serves one store image, so the
/// store path is regression-tested without a real podman or network.
#[derive(Clone)]
struct FakePodman {
    bin_dir: PathBuf,
    log: PathBuf,
    graph_root: PathBuf,
    layer: PathBuf,
    /// The `GraphDriver` JSON `image inspect` answers with. One layer by
    /// default; [`FakePodman::serve_layers`] points it at several.
    graph_driver: String,
    /// The image config `image inspect` answers with.
    config: String,
    /// Where it's set, `unshare` refuses with this on stderr, as a
    /// podman that can't enter a user namespace does.
    unshare_failure: Option<String>,
    /// A barrier directory for the concurrent case, with this run's name
    /// in it. The `unshare` arm records every call this run makes there,
    /// and the run named `first` holds its first call open until the
    /// test writes `release`, so the other run is known to arrive while
    /// the first is inside the tree rather than hoped to.
    barrier: Option<(PathBuf, String)>,
}

fn write_fake_podman(tmp: &Path) -> FakePodman {
    let bin_dir = tmp.join("fakebin");
    let layer = tmp.join("store-layer");
    std::fs::create_dir_all(bin_dir.clone()).unwrap();
    std::fs::create_dir_all(layer.join("bin")).unwrap();
    // The image's working directory, as the OCI fixture's layer has it.
    std::fs::create_dir_all(layer.join("opt/appdir")).unwrap();
    let guest = layer.join("bin/guest");
    std::fs::copy(guest_binary(), &guest).unwrap();
    std::fs::set_permissions(&guest, std::fs::Permissions::from_mode(0o755)).unwrap();
    let script = bin_dir.join("podman");
    std::fs::write(
        &script,
        r#"#!/bin/sh
printf '%s\n' "$*" >> "$FAKE_PODMAN_LOG"
case "$1" in
  info)
    printf '%s\n' "$FAKE_PODMAN_GRAPHROOT"
    ;;
  pull)
    printf '%s\n' "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
    ;;
  unshare)
    if [ -n "${FAKE_PODMAN_UNSHARE_FAILURE:-}" ]; then
      echo "$FAKE_PODMAN_UNSHARE_FAILURE" >&2
      exit 42
    fi
    if [ -n "${FAKE_PODMAN_BARRIER:-}" ]; then
      printf '%s\n' "$*" >> "$FAKE_PODMAN_BARRIER/$FAKE_PODMAN_LABEL.unshare"
      if [ "$FAKE_PODMAN_LABEL" = first ] && [ ! -e "$FAKE_PODMAN_BARRIER/first-held" ]; then
        : > "$FAKE_PODMAN_BARRIER/first-held"
        while [ ! -e "$FAKE_PODMAN_BARRIER/release" ]; do sleep 0.01; done
      fi
    fi
    shift
    # A real user namespace, as `podman unshare` gives: layer entries the
    # plain invoking user cannot read (mode 0111 directories, mapped
    # sub-UID owners) are readable here and nowhere else.
    exec unshare -Urm -- "$@"
    ;;
  image)
    case "$*" in
      *RepoDigests*)
        printf '%s\n' '["docker.io/library/store-test@sha256:cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc"]'
        ;;
      *Digest*)
        printf 'sha256:%s\n' "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
        ;;
      *".Config"*)
        printf '%s' "$FAKE_PODMAN_CONFIG"
        ;;
      *GraphDriver*)
        printf '%s' "$FAKE_PODMAN_GRAPHDRIVER"
        ;;
      *)
        echo "unexpected podman args: $*" >&2
        exit 1
        ;;
    esac
    ;;
  *)
    echo "unexpected podman args: $*" >&2
    exit 1
    ;;
esac
"#,
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let graph_driver = serde_json::json!({
        "Name": "overlay",
        "Data": {"UpperDir": layer},
    })
    .to_string();
    FakePodman {
        bin_dir,
        log: tmp.join("podman.log"),
        graph_root: tmp.join("graphroot"),
        layer,
        graph_driver,
        config: r#"{"Env":["TEST_ENV=from-image","STORE_ENV=from-store","PATH=/bin"],"WorkingDir":"/opt/appdir","Cmd":["/bin/guest"],"Entrypoint":null}"#
            .to_string(),
        unshare_failure: None,
        barrier: None,
    }
}

impl FakePodman {
    /// Serve `layers` (base first) as the image's overlay diffs, in the
    /// shape podman reports them: the topmost layer as `UpperDir` and the
    /// rest colon-joined, topmost first, as `LowerDir`.
    fn serve_layers(&mut self, layers: &[PathBuf]) {
        let (upper, lower) = layers.split_last().expect("at least one layer");
        let lower: Vec<String> = lower
            .iter()
            .rev()
            .map(|layer| layer.display().to_string())
            .collect();
        self.graph_driver = serde_json::json!({
            "Name": "overlay",
            "Data": {"UpperDir": upper, "LowerDir": lower.join(":")},
        })
        .to_string();
    }

    fn command(&self, cache: &Path, args: &[String]) -> Output {
        let fake_path = format!(
            "{}:{}",
            self.bin_dir.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let mut command = Command::new(hermit_test::hermit_binary());
        command
            .args(args)
            .env("XDG_CACHE_HOME", cache)
            .env("PATH", fake_path)
            .env("FAKE_PODMAN_LOG", &self.log)
            .env("FAKE_PODMAN_GRAPHROOT", &self.graph_root)
            .env("FAKE_PODMAN_GRAPHDRIVER", &self.graph_driver)
            .env("FAKE_PODMAN_CONFIG", &self.config)
            .stdin(std::process::Stdio::null());
        match &self.unshare_failure {
            Some(failure) => command.env("FAKE_PODMAN_UNSHARE_FAILURE", failure),
            None => command.env_remove("FAKE_PODMAN_UNSHARE_FAILURE"),
        };
        match &self.barrier {
            Some((dir, label)) => command
                .env("FAKE_PODMAN_BARRIER", dir)
                .env("FAKE_PODMAN_LABEL", label),
            None => command
                .env_remove("FAKE_PODMAN_BARRIER")
                .env_remove("FAKE_PODMAN_LABEL"),
        };
        hermit_test::hermit_output("hermit fake-podman run", &mut command)
    }

    /// Run the image's guest under `--strict`, with `guest_args` after
    /// its name.
    fn run_guest(&self, cache: &Path, guest_args: &[&str]) -> Output {
        let mut args: Vec<String> = [
            "run",
            "--image=store-test:latest",
            "--strict",
            "--",
            "/bin/guest",
        ]
        .iter()
        .map(|arg| arg.to_string())
        .collect();
        args.extend(guest_args.iter().map(|arg| arg.to_string()));
        self.command(cache, &args)
    }

    fn recorded(&self) -> String {
        std::fs::read_to_string(&self.log).unwrap_or_default()
    }
}

#[test]
fn store_reference_still_materializes_via_podman_store() {
    let tmp = tempfile::TempDir::new().unwrap();
    let fake = write_fake_podman(tmp.path());
    let output = fake.command(
        &tmp.path().join("cache"),
        &[
            "run".to_string(),
            "--image=store-test:latest".to_string(),
            "--strict".to_string(),
            "--".to_string(),
            "/bin/guest".to_string(),
        ],
    );
    assert_eq!(
        output.status.code(),
        Some(0),
        "store run failed\nstdout:\n{}\nstderr:\n{}",
        stdout_of(&output),
        stderr_of(&output)
    );
    let stdout = stdout_of(&output);
    assert!(stdout.contains("GUEST_MARKER=hello-from-image"), "{stdout}");
    assert!(stdout.contains("STORE_ENV=from-store"), "{stdout}");
    let recorded = fake.recorded();
    for needle in [
        "info --format",
        "pull --policy=never store-test:latest",
        "image inspect",
        "__hermit-apply-overlay-layer",
    ] {
        assert!(
            recorded.contains(needle),
            "fake podman must record {needle:?}\nrecorded:\n{recorded}"
        );
    }
}

/// One overlayfs whiteout on disk: a character device 0:0, mode 0000,
/// carrying the deleted entry's own name. Only a user namespace may create
/// one unprivileged, which is also where podman created the real thing.
fn write_whiteout(path: &Path) {
    let output = Command::new("unshare")
        .args(["-Urm", "--", "mknod", "-m", "0000"])
        .arg(path)
        .args(["c", "0", "0"])
        .output()
        .expect("run unshare to create a whiteout node");
    assert!(
        output.status.success(),
        "creating whiteout {} failed: {}",
        path.display(),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn write_fifo(path: &Path) {
    use std::os::unix::ffi::OsStrExt;
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let path_c = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
    // SAFETY: the string is NUL-terminated and outlives the call.
    let rc = unsafe { libc::mkfifo(path_c.as_ptr(), 0o644) };
    assert_eq!(
        rc,
        0,
        "mkfifo {}: {}",
        path.display(),
        std::io::Error::last_os_error()
    );
}

/// Where the store cache's readiness marker lives for the one tree in
/// `cache`, so a case can show a failure wrote none.
fn store_ready_marker(cache: &Path) -> PathBuf {
    find_rootfs_in(cache, "oci-rootfs-store")
        .parent()
        .unwrap()
        .join(".hermit-oci-ready")
}

fn set_xattr(path: &Path, name: &str, value: &[u8]) {
    use std::os::unix::ffi::OsStrExt;
    let path_c = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
    let name_c = std::ffi::CString::new(name).unwrap();
    // SAFETY: both strings are NUL-terminated and the value outlives the call.
    let rc = unsafe {
        libc::lsetxattr(
            path_c.as_ptr(),
            name_c.as_ptr(),
            value.as_ptr().cast(),
            value.len(),
            0,
        )
    };
    assert_eq!(
        rc,
        0,
        "lsetxattr {} {name}: {}",
        path.display(),
        std::io::Error::last_os_error()
    );
}

fn xattr(path: &Path, name: &str) -> Option<Vec<u8>> {
    use std::os::unix::ffi::OsStrExt;
    let path_c = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
    let name_c = std::ffi::CString::new(name).unwrap();
    let mut buffer = vec![0u8; 64];
    // SAFETY: both strings are NUL-terminated and the buffer is writable.
    let rc = unsafe {
        libc::lgetxattr(
            path_c.as_ptr(),
            name_c.as_ptr(),
            buffer.as_mut_ptr().cast(),
            buffer.len(),
        )
    };
    (rc >= 0).then(|| {
        buffer.truncate(rc as usize);
        buffer
    })
}

/// The store path honours what overlay storage actually writes, which
/// isn't what a tar layer writes. A deletion is a same-name character
/// device 0:0 rather than a `.wh.` marker, and an opaque directory
/// carries `user.overlay.opaque=y`, so a materializer looking only for
/// marker names resurrects deleted files — loudly when a later layer
/// re-adds the path and meets the device node, quietly otherwise.
///
/// The layers here are the diffs a real isolated podman store writes
/// for an equivalent archive, rebuilt by hand so the test needs no
/// podman. They also cover the neighbouring merge rules a plain
/// `cp -a` gets wrong. The copy settles nothing at its destination: it
/// writes a regular file through a symlink standing there, absolute
/// ones included, blocks forever on a FIFO, and refuses a dangling
/// symlink, so a lower layer could choose a host path and a later
/// layer its new contents. Those payload shapes are planted here,
/// beside a directory the invoking user
/// can't read, file/directory changes, hardlinks in both directions,
/// an opaque attribute that isn't `y`, a tar opaque marker, and
/// overlay bookkeeping on a file.
#[test]
fn store_layers_honour_overlay_whiteouts_and_opaque_directories() {
    let tmp = tempfile::TempDir::new().unwrap();
    let mut fake = write_fake_podman(tmp.path());
    let base = fake.layer.clone();
    let write = |path: PathBuf, bytes: &[u8]| {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, bytes).unwrap();
    };

    // A host file outside the cache entirely. A lower-layer symlink
    // points at it and the upper layer puts a regular file at that
    // name, so an unsettled copy overwrites it.
    let sentinel = tmp.path().join("host-sentinel.txt");
    std::fs::write(&sentinel, b"host\n").unwrap();

    // Layer 1: everything the next layer deletes, hides or replaces.
    write(base.join("data/helper.deb"), b"v1\n");
    write(base.join("keep.txt"), b"keep\n");
    write(base.join("gone.txt"), b"gone\n");
    write(base.join("legacy.txt"), b"legacy\n");
    std::os::unix::fs::symlink("keep.txt", base.join("link.txt")).unwrap();
    std::fs::hard_link(base.join("keep.txt"), base.join("hard.txt")).unwrap();
    write(base.join("d/old.txt"), b"old\n");
    write(base.join("d/sub/x"), b"x\n");
    write(base.join("secret/gone2.txt"), b"g2\n");
    write(base.join("f2d"), b"file\n");
    write(base.join("d2f/x"), b"x\n");
    // The destinations a plain copy mishandles: a live symlink to an
    // in-tree victim, an absolute one to the host sentinel, a dangling
    // one, and a FIFO, with a regular file going the other way.
    write(base.join("victim.txt"), b"victim\n");
    std::os::unix::fs::symlink("victim.txt", base.join("s2f")).unwrap();
    std::os::unix::fs::symlink(&sentinel, base.join("escape.txt")).unwrap();
    std::os::unix::fs::symlink("no-such-target", base.join("dangling.txt")).unwrap();
    write_fifo(&base.join("fifo2f"));
    write(base.join("f2fifo"), b"file\n");
    // A tar marker's own name as a symlink to the sentinel. Sequential
    // layers can't actually leave that name standing for the upper
    // marker to meet, because this layer's marker is itself classified
    // as a whiteout and taken off after its copy, so what's pinned
    // here is the deletion. The production rule settles marker names
    // anyway, since a partial tree or a concurrent run can leave one
    // standing and a copy writes through it exactly as through a file's
    // destination.
    write(base.join("marked.txt"), b"marked\n");
    std::os::unix::fs::symlink(&sentinel, base.join(".wh.marked.txt")).unwrap();
    // Opaque in name only, a tar opaque marker's directory, and
    // hardlinks both ways round.
    write(base.join("n/keep-n.txt"), b"keep-n\n");
    write(base.join("m/old-m.txt"), b"old-m\n");
    write(base.join("hl-a"), b"a-old\n");
    write(base.join("hl-b"), b"b-old\n");
    write(base.join("pair-a"), b"pair\n");
    std::fs::hard_link(base.join("pair-a"), base.join("pair-b")).unwrap();

    // Layer 2: the whiteouts, the opaque directory and the type changes.
    let upper = tmp.path().join("store-layer-2");
    for rel in [
        "gone.txt",
        "link.txt",
        "hard.txt",
        "data/helper.deb",
        "secret/gone2.txt",
    ] {
        let path = upper.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        write_whiteout(&path);
    }
    // A store diff shouldn't carry tar markers, but one that does must
    // still mean what it meant before.
    write(upper.join(".wh.legacy.txt"), b"");
    write(upper.join(".wh.marked.txt"), b"pwned-marker\n");
    write(upper.join("d/new.txt"), b"new\n");
    set_xattr(&upper.join("d"), "user.overlay.opaque", b"y");
    write(upper.join("f2d/y"), b"y\n");
    write(upper.join("d2f"), b"now-file\n");
    write(upper.join("s2f"), b"s2f-upper\n");
    write(upper.join("escape.txt"), b"escape-upper\n");
    write(upper.join("dangling.txt"), b"dangling-upper\n");
    write(upper.join("fifo2f"), b"fifo2f-upper\n");
    write_fifo(&upper.join("f2fifo"));
    // Exactly "y" hides the lower contents, and this isn't it, so
    // podman's own merged view keeps keep-n.txt and Hermit must too.
    write(upper.join("n/new-n.txt"), b"new-n\n");
    set_xattr(&upper.join("n"), "user.overlay.opaque", b"n");
    write(upper.join("m/.wh..wh..opq"), b"");
    write(upper.join("m/new-m.txt"), b"new-m\n");
    write(upper.join("hl-a"), b"hl-upper\n");
    std::fs::hard_link(upper.join("hl-a"), upper.join("hl-b")).unwrap();
    std::os::unix::fs::symlink("victim.txt", upper.join("pair-a")).unwrap();
    // Bookkeeping a file can carry, as a container's upper layer writes
    // it and as storage keeps a planted one.
    write(upper.join("origin.txt"), b"origin\n");
    set_xattr(&upper.join("origin.txt"), "user.overlay.origin", b"fh=1");
    set_xattr(&upper.join("origin.txt"), "user.overlay.impure", b"y");
    // The invoking user can't list this directory, so only a scan inside
    // the user namespace finds the whiteout in it.
    std::fs::set_permissions(upper.join("secret"), std::fs::Permissions::from_mode(0o111)).unwrap();

    // Layer 3: the deleted file comes back with new contents. This is
    // the run that used to die in `cp` before the guest started.
    let top = tmp.path().join("store-layer-3");
    write(top.join("data/helper.deb"), b"v3\n");
    fake.serve_layers(&[base, upper, top]);

    let cache = tmp.path().join("cache");
    let output = fake.command(
        &cache,
        &[
            "run".to_string(),
            "--image=store-test:latest".to_string(),
            "--strict".to_string(),
            "--".to_string(),
            "/bin/guest".to_string(),
            "read:/data/helper.deb".to_string(),
            "read:/d/new.txt".to_string(),
            "read:/gone.txt".to_string(),
        ],
    );
    assert_eq!(
        output.status.code(),
        Some(0),
        "store run failed\nstdout:\n{}\nstderr:\n{}",
        stdout_of(&output),
        stderr_of(&output)
    );
    let stdout = stdout_of(&output);
    assert!(stdout.contains("FILE /data/helper.deb=v3\n"), "{stdout}");
    assert!(stdout.contains("FILE /d/new.txt=new\n"), "{stdout}");
    assert!(stdout.contains("FILE /gone.txt=ERR2"), "{stdout}");

    let rootfs = find_rootfs_in(&cache, "oci-rootfs-store");
    let absent = |rel: &str| {
        assert!(
            std::fs::symlink_metadata(rootfs.join(rel)).is_err(),
            "{rel} must not survive materialization"
        );
    };
    // Deleted file, symlink and hardlink alike; the unreadable
    // directory's whiteout counts too.
    for rel in [
        "gone.txt",
        "link.txt",
        "hard.txt",
        "legacy.txt",
        "secret/gone2.txt",
        "d/old.txt",
        "d/sub",
        "d2f/x",
    ] {
        absent(rel);
    }
    // Deleting a hardlink removes that name, not the file.
    assert_eq!(std::fs::read(rootfs.join("keep.txt")).unwrap(), b"keep\n");
    assert_eq!(
        std::fs::metadata(rootfs.join("keep.txt")).unwrap().nlink(),
        1,
        "the surviving hardlink name stands alone"
    );
    assert_eq!(std::fs::read(rootfs.join("d/new.txt")).unwrap(), b"new\n");
    assert_eq!(
        xattr(&rootfs.join("d"), "user.overlay.opaque"),
        None,
        "overlay bookkeeping isn't part of the guest's filesystem"
    );
    assert_eq!(std::fs::read(rootfs.join("f2d/y")).unwrap(), b"y\n");
    assert_eq!(std::fs::read(rootfs.join("d2f")).unwrap(), b"now-file\n");

    use std::os::unix::fs::FileTypeExt;
    // The assertion that can't pass by accident: nothing reached the
    // host file the lower layer's symlink pointed at.
    assert_eq!(
        std::fs::read(&sentinel).unwrap(),
        b"host\n",
        "the merge must not write through a symlink to a host path"
    );
    // Each planted destination became the upper layer's entry whole,
    // and the symlink's victim kept its own contents.
    for (rel, contents) in [
        ("s2f", &b"s2f-upper\n"[..]),
        ("escape.txt", b"escape-upper\n"),
        ("dangling.txt", b"dangling-upper\n"),
        ("fifo2f", b"fifo2f-upper\n"),
        ("victim.txt", b"victim\n"),
    ] {
        let meta = std::fs::symlink_metadata(rootfs.join(rel)).unwrap();
        assert!(
            meta.is_file() && !meta.file_type().is_symlink(),
            "{rel} must be the upper layer's regular file, not {meta:?}"
        );
        assert_eq!(std::fs::read(rootfs.join(rel)).unwrap(), contents, "{rel}");
    }
    assert!(
        std::fs::symlink_metadata(rootfs.join("f2fifo"))
            .unwrap()
            .file_type()
            .is_fifo(),
        "a file the upper layer replaces with a FIFO becomes one"
    );
    // The marker deleted its target and left nothing of itself.
    absent("marked.txt");
    absent(".wh.marked.txt");
    // Opaque is a value: "n" keeps the lower contents, the tar marker
    // hides them, and neither spelling survives into the guest's tree.
    assert_eq!(
        std::fs::read(rootfs.join("n/keep-n.txt")).unwrap(),
        b"keep-n\n"
    );
    assert_eq!(
        std::fs::read(rootfs.join("n/new-n.txt")).unwrap(),
        b"new-n\n"
    );
    assert_eq!(xattr(&rootfs.join("n"), "user.overlay.opaque"), None);
    absent("m/old-m.txt");
    absent("m/.wh..wh..opq");
    assert_eq!(
        std::fs::read(rootfs.join("m/new-m.txt")).unwrap(),
        b"new-m\n"
    );
    // A pair in the upper layer arrives as a pair, and replacing one
    // name of a lower pair leaves the other name its own file.
    let hl_a = std::fs::metadata(rootfs.join("hl-a")).unwrap();
    let hl_b = std::fs::metadata(rootfs.join("hl-b")).unwrap();
    assert_eq!(
        (hl_a.ino(), hl_a.nlink()),
        (hl_b.ino(), 2),
        "the upper pair"
    );
    assert_eq!(std::fs::read(rootfs.join("hl-b")).unwrap(), b"hl-upper\n");
    assert!(
        std::fs::symlink_metadata(rootfs.join("pair-a"))
            .unwrap()
            .file_type()
            .is_symlink(),
        "the replaced name is the upper layer's symlink"
    );
    let pair_b = std::fs::symlink_metadata(rootfs.join("pair-b")).unwrap();
    assert!(
        pair_b.is_file() && pair_b.nlink() == 1,
        "the other name stays a regular file of its own: {pair_b:?}"
    );
    assert_eq!(std::fs::read(rootfs.join("pair-b")).unwrap(), b"pair\n");
    // Bookkeeping comes off a file too, not only off directories.
    assert_eq!(
        std::fs::read(rootfs.join("origin.txt")).unwrap(),
        b"origin\n"
    );
    for name in ["user.overlay.origin", "user.overlay.impure"] {
        assert_eq!(
            xattr(&rootfs.join("origin.txt"), name),
            None,
            "{name} isn't part of the guest's filesystem"
        );
    }
}

/// An opaque root hides the whole lower tree, which the scan has to see
/// because it starts at the layer's own root rather than at its
/// children. The upper layer here carries a runnable image of its own,
/// since nothing below it survives.
#[test]
fn store_opaque_root_hides_the_lower_tree() {
    let tmp = tempfile::TempDir::new().unwrap();
    let mut fake = write_fake_podman(tmp.path());
    let base = fake.layer.clone();
    std::fs::write(base.join("lower-only.txt"), b"lower\n").unwrap();
    std::fs::create_dir_all(base.join("lower-dir")).unwrap();
    std::fs::write(base.join("lower-dir/x"), b"x\n").unwrap();

    let upper = tmp.path().join("store-layer-2");
    std::fs::create_dir_all(upper.join("bin")).unwrap();
    std::fs::create_dir_all(upper.join("opt/appdir")).unwrap();
    std::fs::copy(guest_binary(), upper.join("bin/guest")).unwrap();
    std::fs::set_permissions(
        upper.join("bin/guest"),
        std::fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    std::fs::write(upper.join("upper.txt"), b"upper\n").unwrap();
    set_xattr(&upper, "user.overlay.opaque", b"y");
    fake.serve_layers(&[base, upper]);

    let cache = tmp.path().join("cache");
    let output = fake.run_guest(&cache, &["read:/upper.txt", "read:/lower-only.txt"]);
    assert_eq!(
        output.status.code(),
        Some(0),
        "store run failed\nstdout:\n{}\nstderr:\n{}",
        stdout_of(&output),
        stderr_of(&output)
    );
    let stdout = stdout_of(&output);
    assert!(stdout.contains("FILE /upper.txt=upper\n"), "{stdout}");
    assert!(stdout.contains("FILE /lower-only.txt=ERR2"), "{stdout}");
    let rootfs = find_rootfs_in(&cache, "oci-rootfs-store");
    for rel in ["lower-only.txt", "lower-dir"] {
        assert!(
            std::fs::symlink_metadata(rootfs.join(rel)).is_err(),
            "{rel} must not survive an opaque root"
        );
    }
    assert_eq!(
        xattr(&rootfs, "user.overlay.opaque"),
        None,
        "the root's bookkeeping comes off too"
    );
}

/// A store tree an interrupted run left unready doesn't poison its
/// cache entry. The planted state is what that run leaves behind: a
/// whiteout node the copy hadn't taken off again, a stale file the
/// image doesn't name, a directory the plain invoking user can't list,
/// and a stale symlink to a host file, with no readiness marker.
/// Applying onto it either failed every retry at the node or kept the
/// stale entries in the guest's tree.
#[test]
fn store_materialization_recovers_from_partial_tree() {
    let tmp = tempfile::TempDir::new().unwrap();
    let fake = write_fake_podman(tmp.path());
    std::fs::write(fake.layer.join("data.txt"), b"data\n").unwrap();
    let cache = tmp.path().join("cache");
    let output = fake.run_guest(&cache, &["read:/data.txt"]);
    assert_eq!(
        output.status.code(),
        Some(0),
        "the first run failed\nstdout:\n{}\nstderr:\n{}",
        stdout_of(&output),
        stderr_of(&output)
    );

    let sentinel = tmp.path().join("host-sentinel.txt");
    std::fs::write(&sentinel, b"host\n").unwrap();
    let rootfs = find_rootfs_in(&cache, "oci-rootfs-store");
    std::fs::remove_file(store_ready_marker(&cache)).unwrap();
    write_whiteout(&rootfs.join("leftover-node"));
    std::fs::write(rootfs.join("stale.txt"), b"stale\n").unwrap();
    std::fs::create_dir_all(rootfs.join("locked")).unwrap();
    std::fs::write(rootfs.join("locked/x"), b"x\n").unwrap();
    std::fs::set_permissions(
        rootfs.join("locked"),
        std::fs::Permissions::from_mode(0o111),
    )
    .unwrap();
    std::os::unix::fs::symlink(&sentinel, rootfs.join("stale-link")).unwrap();
    // The image's own file is gone too, so a run that reused the tree
    // as it stands couldn't pass this either.
    std::fs::remove_file(rootfs.join("data.txt")).unwrap();

    let output = fake.run_guest(&cache, &["read:/data.txt", "read:/stale.txt"]);
    assert_eq!(
        output.status.code(),
        Some(0),
        "the recovering run failed\nstdout:\n{}\nstderr:\n{}",
        stdout_of(&output),
        stderr_of(&output)
    );
    let stdout = stdout_of(&output);
    assert!(stdout.contains("FILE /data.txt=data\n"), "{stdout}");
    assert!(stdout.contains("FILE /stale.txt=ERR2"), "{stdout}");
    let rootfs = find_rootfs_in(&cache, "oci-rootfs-store");
    for rel in ["leftover-node", "stale.txt", "locked", "stale-link"] {
        assert!(
            std::fs::symlink_metadata(rootfs.join(rel)).is_err(),
            "{rel} must not survive into the rebuilt tree"
        );
    }
    assert_eq!(
        std::fs::read(&sentinel).unwrap(),
        b"host\n",
        "clearing unlinks a stale symlink rather than emptying its target"
    );
    assert!(
        store_ready_marker(&cache).exists(),
        "the rebuilt tree is ready"
    );
    assert!(
        fake.recorded().contains("__hermit-clear-overlay-rootfs"),
        "the clear went through podman's namespace:\n{}",
        fake.recorded()
    );
}

/// The merge's refusals, planted one at a time, because an ordinary
/// image never reaches any of them. A metacopy or redirect attribute
/// says an entry's data lives outside its layer, so copying the layer
/// would build a tree that's quietly missing it; a podman that can't
/// enter a user namespace has no fallback to copying as the plain
/// user, which would skip what that user can't read. Each case starts
/// no guest and writes no readiness marker, so a later run isn't
/// handed the tree that failed.
#[test]
fn store_merge_refuses_planted_attributes_and_a_failing_unshare() {
    let tmp = tempfile::TempDir::new().unwrap();
    let mut fake = write_fake_podman(tmp.path());

    // One image per planted attribute, in a layer of its own over the
    // runnable base, and a cache of its own.
    for (case, rel, attribute, value) in [
        ("metacopy", "data.txt", "user.overlay.metacopy", &b"y"[..]),
        ("redirect", "moved", "user.overlay.redirect", b"elsewhere"),
    ] {
        let upper = tmp.path().join(format!("store-layer-{case}"));
        std::fs::create_dir_all(upper.join("moved")).unwrap();
        std::fs::write(upper.join("data.txt"), b"data\n").unwrap();
        set_xattr(&upper.join(rel), attribute, value);
        fake.serve_layers(&[fake.layer.clone(), upper]);
        let cache = tmp.path().join(format!("cache-{case}"));
        let output = fake.run_guest(&cache, &[]);
        assert_refused_by_name(&output, case, &[attribute, rel, "Re-export the image"]);
        assert!(
            !store_ready_marker(&cache).exists(),
            "{case}: a refused merge writes no readiness marker"
        );
    }

    // Podman is present and holds the image, and it can't enter a user
    // namespace. The clear is the first work that needs the namespace,
    // so that's where the failure lands, with podman's own stderr kept.
    fake.serve_layers(&[fake.layer.clone()]);
    fake.unshare_failure = Some("podman unshare exploded: no user namespace here".to_string());
    let cache = tmp.path().join("cache-unshare");
    let output = fake.run_guest(&cache, &[]);
    assert_refused_by_name(
        &output,
        "failing unshare",
        &[
            "clearing the unready rootfs",
            "podman unshare exploded",
            "exit status: 42",
        ],
    );
    assert!(
        !store_ready_marker(&cache).exists(),
        "a failing unshare writes no readiness marker"
    );
    assert!(
        std::fs::read_dir(find_rootfs_in(&cache, "oci-rootfs-store"))
            .unwrap()
            .next()
            .is_none(),
        "nothing was copied as the plain user instead"
    );
}

/// Parallel runs of one uncached image against a shared cache, which
/// is an ordinary thing to do on these hosts. The barrier holds the
/// first run inside its clear, and the test then waits for the kernel
/// to say the second run is blocked on the cache entry's lock — a
/// waiter line in `/proc/locks` for that directory's inode — before it
/// lets the first go. Nothing here sleeps and hopes: without the lock
/// no waiter ever appears, because the second run walks straight into
/// the same tree, and that's the failure this case reports. With it,
/// the second run rechecks the marker once the first has written it
/// and reuses the finished tree, which its empty `unshare` record
/// shows rather than only its exit status.
#[test]
fn concurrent_store_runs_materialize_one_image_once() {
    let tmp = tempfile::TempDir::new().unwrap();
    let mut fake = write_fake_podman(tmp.path());
    let sentinel = tmp.path().join("host-sentinel.txt");
    std::fs::write(&sentinel, b"host\n").unwrap();
    // The escape and the hang, so an interleaved copy that recreated a
    // settled destination would have something to write through.
    std::fs::write(fake.layer.join("victim.txt"), b"victim\n").unwrap();
    std::os::unix::fs::symlink(&sentinel, fake.layer.join("escape.txt")).unwrap();
    write_fifo(&fake.layer.join("fifo2f"));
    let upper = tmp.path().join("store-layer-2");
    std::fs::create_dir_all(&upper).unwrap();
    std::fs::write(upper.join("escape.txt"), b"escape-upper\n").unwrap();
    std::fs::write(upper.join("fifo2f"), b"fifo2f-upper\n").unwrap();
    fake.serve_layers(&[fake.layer.clone(), upper]);

    let barrier = tmp.path().join("barrier");
    std::fs::create_dir_all(&barrier).unwrap();
    let cache = tmp.path().join("cache");
    let run = |label: &str| {
        let mut fake = fake.clone();
        fake.barrier = Some((barrier.clone(), label.to_string()));
        let cache = cache.clone();
        std::thread::spawn(move || fake.run_guest(&cache, &["read:/escape.txt", "read:/fifo2f"]))
    };
    // Wait for observable state, with a bound only to stop a broken run
    // from hanging the binary. The bound is wall time and generous,
    // because these hosts run hot and Hermit's startup isn't what the
    // case measures.
    let wait_for = |what: &str, mut ready: Box<dyn FnMut() -> bool>| {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(180);
        while std::time::Instant::now() < deadline {
            if ready() {
                return true;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        eprintln!("timed out waiting for {what}");
        false
    };

    let first = run("first");
    let held = barrier.join("first-held");
    assert!(
        wait_for(
            "the first run to hold the tree",
            Box::new(move || held.exists())
        ),
        "the first run never reached its clear"
    );
    let entry = find_rootfs_in(&cache, "oci-rootfs-store")
        .parent()
        .unwrap()
        .to_path_buf();
    let inode = std::fs::metadata(&entry).unwrap().ino();
    let second = run("second");
    // A blocked flock waiter reads `2288: -> FLOCK ADVISORY WRITE <pid>
    // 00:8c:<inode> 0 EOF` in /proc/locks. The second run reaching
    // `unshare` instead is the unlocked outcome, and it ends the wait
    // just as definitively, so a regression fails at once rather than
    // at the bound.
    let blocked = move || {
        std::fs::read_to_string("/proc/locks").is_ok_and(|locks| {
            locks
                .lines()
                .any(|line| line.contains(" -> ") && line.contains(&format!(":{inode} ")))
        })
    };
    let entered = barrier.join("second.unshare");
    let arrived = wait_for(
        "the second run to block on the cache entry's lock",
        Box::new(move || blocked() || entered.exists()),
    );
    let second_entered = barrier.join("second.unshare").exists();
    let waiter = arrived && !second_entered;
    // Let the first run finish whatever the wait found, so a failure
    // reports the runs rather than leaving one held in the barrier.
    std::fs::write(barrier.join("release"), b"").unwrap();
    let first = first.join().unwrap();
    let second = second.join().unwrap();

    assert!(
        waiter && !second_entered,
        "the second run must wait on the entry's lock instead of entering the tree \
         (waiter seen: {waiter}, unshare reached: {second_entered})"
    );
    for (label, output) in [("first", &first), ("second", &second)] {
        assert_eq!(
            output.status.code(),
            Some(0),
            "the {label} run failed\nstdout:\n{}\nstderr:\n{}",
            stdout_of(output),
            stderr_of(output)
        );
        let stdout = stdout_of(output);
        assert!(
            stdout.contains("FILE /escape.txt=escape-upper\n"),
            "{label}: {stdout}"
        );
        assert!(
            stdout.contains("FILE /fifo2f=fifo2f-upper\n"),
            "{label}: {stdout}"
        );
    }
    assert_eq!(
        std::fs::read(&sentinel).unwrap(),
        b"host\n",
        "no interleaved copy wrote through the lower layer's symlink"
    );
    // One materialization, not two: the first run cleared and applied
    // both layers, and the second never entered the namespace at all.
    let first_calls = std::fs::read_to_string(barrier.join("first.unshare")).unwrap();
    assert_eq!(
        first_calls.lines().count(),
        3,
        "a clear and two layers:\n{first_calls}"
    );
    assert!(
        first_calls.contains("__hermit-clear-overlay-rootfs"),
        "{first_calls}"
    );
    assert!(
        !barrier.join("second.unshare").exists(),
        "the second run reused the finished tree"
    );
    assert!(store_ready_marker(&cache).exists(), "the tree is ready");
}

/// `--entrypoint` follows podman's flag for the shapes that mean
/// something: an empty value or `[]` clears the Entrypoint, a plain
/// value is one program, a JSON array is a program with arguments, and
/// touching it resets the image's Cmd. A value podman would misparse
/// refuses by name instead. Without the flag the composition is
/// unchanged, which
/// the first run pins — a builder image's entrypoint still wraps
/// whatever Cmd or program the run gives it.
#[test]
fn entrypoint_override_clears_replaces_and_resets_cmd() {
    let tmp = tempfile::TempDir::new().unwrap();
    let mut fake = write_fake_podman(tmp.path());
    for (name, contents) in [
        ("marker-entry", "from-entrypoint\n"),
        ("marker-cmd", "from-cmd\n"),
        ("marker-explicit", "from-explicit\n"),
        ("marker-json", "from-json\n"),
        ("marker-arg", "from-arg\n"),
    ] {
        std::fs::write(fake.layer.join(name), contents).unwrap();
    }
    fake.config = serde_json::json!({
        "Env": ["TEST_ENV=from-image", "STORE_ENV=from-store", "PATH=/bin"],
        "WorkingDir": "/opt/appdir",
        "Entrypoint": ["/bin/guest", "read:/marker-entry"],
        "Cmd": ["/bin/guest", "read:/marker-cmd"],
    })
    .to_string();
    let cache = tmp.path().join("cache");
    let run = |extra: &[&str]| {
        let mut args: Vec<String> = ["run", "--image=store-test:latest", "--strict"]
            .iter()
            .map(|arg| arg.to_string())
            .collect();
        args.extend(extra.iter().map(|arg| arg.to_string()));
        fake.command(&cache, &args)
    };
    let ran = |extra: &[&str]| {
        let output = run(extra);
        assert_eq!(
            output.status.code(),
            Some(0),
            "{extra:?} failed\nstdout:\n{}\nstderr:\n{}",
            stdout_of(&output),
            stderr_of(&output)
        );
        stdout_of(&output)
    };

    // No flag: Entrypoint wraps Cmd, exactly as before.
    let stdout = ran(&[]);
    assert!(stdout.contains("from-entrypoint"), "{stdout}");
    assert!(stdout.contains("from-cmd"), "{stdout}");

    // Cleared: the explicit program runs as itself. This is the run a
    // builder image needs.
    let stdout = ran(&["--entrypoint=", "--", "/bin/guest", "read:/marker-explicit"]);
    assert!(stdout.contains("from-explicit"), "{stdout}");
    assert!(!stdout.contains("from-entrypoint"), "{stdout}");
    assert!(!stdout.contains("from-cmd"), "{stdout}");

    // The other spelling of cleared, which podman accepts too.
    let stdout = ran(&[
        "--entrypoint=[]",
        "--",
        "/bin/guest",
        "read:/marker-explicit",
    ]);
    assert!(stdout.contains("from-explicit"), "{stdout}");
    assert!(!stdout.contains("from-entrypoint"), "{stdout}");
    assert!(!stdout.contains("from-cmd"), "{stdout}");

    // Replaced with no program: the new entrypoint stands alone,
    // because changing it reset Cmd.
    let stdout = ran(&["--entrypoint=/bin/guest"]);
    assert!(stdout.contains("GUEST_MARKER=hello-from-image"), "{stdout}");
    assert!(!stdout.contains("from-entrypoint"), "{stdout}");
    assert!(!stdout.contains("from-cmd"), "{stdout}");

    // A JSON array carries arguments, and the program after `--`
    // becomes more of them.
    let stdout = ran(&[
        r#"--entrypoint=["/bin/guest","read:/marker-json"]"#,
        "--",
        "read:/marker-arg",
    ]);
    assert!(stdout.contains("from-json"), "{stdout}");
    assert!(stdout.contains("from-arg"), "{stdout}");
    assert!(!stdout.contains("from-cmd"), "{stdout}");

    // The refusals name the problem and start no guest.
    for (extra, needle) in [
        (vec!["--entrypoint="], "no guest program"),
        (vec![r#"--entrypoint=["/bin/guest""#], "--entrypoint"),
        (vec!["--entrypoint=[]"], "no guest program"),
        (vec![r#"--entrypoint=[""]"#], "--entrypoint"),
        (vec!["--entrypoint=[null]"], "--entrypoint"),
        (vec![r#"--entrypoint=["/bin/guest",7]"#], "--entrypoint"),
    ] {
        let output = run(&extra);
        assert_ne!(
            output.status.code(),
            Some(0),
            "{extra:?} must refuse\nstdout:\n{}\nstderr:\n{}",
            stdout_of(&output),
            stderr_of(&output)
        );
        assert!(
            stderr_of(&output).contains(needle),
            "{extra:?} must name {needle:?}: {}",
            stderr_of(&output)
        );
        assert!(!stdout_of(&output).contains("GUEST_MARKER"), "{extra:?}");
    }
}

fn find_manifest(cache: &Path) -> serde_json::Value {
    fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
        for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let path = entry.path();
            // Do not follow symlinks: a materialized rootfs contains
            // dev/fd -> /proc/self/fd, so following it recurses into the
            // walker's own fd directory forever (mirrors the guard in
            // tree_snapshot above).
            if path.is_dir() && !path.is_symlink() {
                walk(&path, out);
            } else if path.file_name().is_some_and(|name| name == "manifest.json") {
                out.push(path);
            }
        }
    }
    let mut found = Vec::new();
    walk(&cache.join("hermit"), &mut found);
    assert_eq!(
        found.len(),
        1,
        "manifests under {}: {found:?}",
        cache.display()
    );
    serde_json::from_slice(&std::fs::read(&found[0]).unwrap()).unwrap()
}

#[test]
fn find_manifest_does_not_follow_symlinked_directories() {
    // A materialized rootfs links dev/fd at /proc/self/fd; a walk that
    // follows directory symlinks recurses into its own fd table forever.
    let tmp = tempfile::TempDir::new().unwrap();
    let cache = tmp.path().join("cache");
    let recording = cache.join("hermit").join("recording");
    std::fs::create_dir_all(&recording).unwrap();
    std::fs::write(recording.join("manifest.json"), b"{}").unwrap();
    std::os::unix::fs::symlink(cache.join("hermit"), recording.join("loop")).unwrap();
    let manifest = find_manifest(&cache);
    assert!(manifest.is_object(), "{manifest}");
}

#[test]
fn image_runs_record_resolved_identity_in_v3_manifest() {
    let tmp = tempfile::TempDir::new().unwrap();

    // Store path: the supplied tag is preserved while IDs come from the
    // store resolution that also selected the layer to materialize.
    let fake = write_fake_podman(tmp.path());
    let store_cache = tmp.path().join("cache-store");
    let output = fake.command(
        &store_cache,
        &[
            "run".to_string(),
            "--image=store-test:latest".to_string(),
            "--strict".to_string(),
            "--manifest=always".to_string(),
            "--".to_string(),
            "/bin/guest".to_string(),
        ],
    );
    assert_guest_ran(&output);
    let manifest = find_manifest(&store_cache);
    assert_eq!(manifest["schema"], "hermit-recording-manifest/v3");
    assert_eq!(manifest["image"]["source"], "podman-store");
    assert_eq!(
        manifest["image"]["reference"], "store-test:latest",
        "supplied reference must survive canonicalization: {manifest}"
    );
    assert_eq!(manifest["image"]["identity"], "a".repeat(64));
    assert_eq!(manifest["image"]["image_id"], "a".repeat(64));
    assert_eq!(
        manifest["image"]["manifest_digest"],
        format!("sha256:{}", "b".repeat(64))
    );

    // Local OCI path: the manifest identity is the verified OCI manifest
    // digest named by the fixture index, with no host path in `reference`.
    let oci_cache = tmp.path().join("cache-oci");
    let image_dir = tmp.path().join("oci-image");
    write_valid_oci_dir(&image_dir);
    let index: serde_json::Value =
        serde_json::from_slice(&std::fs::read(image_dir.join("index.json")).unwrap()).unwrap();
    let expected_digest = index["manifests"][0]["digest"].as_str().unwrap();
    let output = run_hermit(
        &oci_cache,
        &[
            "run".to_string(),
            format!("--image=oci-dir:{}", image_dir.display()),
            "--strict".to_string(),
            "--manifest=always".to_string(),
            "--".to_string(),
            "/bin/guest".to_string(),
        ],
    );
    assert_guest_ran(&output);
    let manifest = find_manifest(&oci_cache);
    assert_eq!(manifest["schema"], "hermit-recording-manifest/v3");
    assert_eq!(manifest["image"]["source"], "oci-dir");
    assert!(manifest["image"].get("reference").is_none(), "{manifest}");
    assert_eq!(manifest["image"]["manifest_digest"], expected_digest);
    assert_eq!(
        manifest["image"]["identity"],
        expected_digest.strip_prefix("sha256:").unwrap()
    );

    // Docker archive: identity is the verified config digest.
    let docker_cache = tmp.path().join("cache-docker");
    let archive = tmp.path().join("image.tar");
    write_valid_docker_archive(&archive);
    let output = run_hermit(
        &docker_cache,
        &[
            "run".to_string(),
            format!("--image=docker-archive:{}", archive.display()),
            "--strict".to_string(),
            "--manifest=always".to_string(),
            "--".to_string(),
            "/bin/guest".to_string(),
        ],
    );
    assert_guest_ran(&output);
    let manifest = find_manifest(&docker_cache);
    assert_eq!(manifest["image"]["source"], "docker-archive");
    assert!(manifest["image"].get("reference").is_none(), "{manifest}");
    assert!(
        manifest["image"].get("manifest_digest").is_none(),
        "{manifest}"
    );
    assert_eq!(manifest["image"]["identity"], manifest["image"]["image_id"]);
}

#[test]
fn prefixed_runs_never_invoke_podman() {
    let tmp = tempfile::TempDir::new().unwrap();
    let fake = write_fake_podman(tmp.path());
    let image_dir = tmp.path().join("oci-image");
    write_valid_oci_dir(&image_dir);
    let output = fake.command(
        &tmp.path().join("cache"),
        &[
            "run".to_string(),
            format!("--image=oci-dir:{}", image_dir.display()),
            "--strict".to_string(),
            "--".to_string(),
            "/bin/guest".to_string(),
        ],
    );
    assert_guest_ran(&output);
    assert!(
        !fake.log.exists(),
        "prefixed runs must never invoke podman; recorded:\n{}",
        fake.recorded()
    );
}

#[test]
fn oci_run_refuses_prefixed_images_with_hermit_run_remedy() {
    let tmp = tempfile::TempDir::new().unwrap();
    let fake = write_fake_podman(tmp.path());
    let output = fake.command(
        &tmp.path().join("cache"),
        &[
            "oci".to_string(),
            "run".to_string(),
            "oci-dir:/definitely/not/used".to_string(),
            "--strict".to_string(),
            "--".to_string(),
            "/bin/guest".to_string(),
        ],
    );
    assert_refused_by_name(
        &output,
        "oci run prefixed",
        &[
            "hermit oci run",
            "hermit run --image=oci-dir:/definitely/not/used",
        ],
    );
    assert!(
        !fake.log.exists(),
        "the prefixed refusal must precede any podman access; recorded:\n{}",
        fake.recorded()
    );
}

#[test]
fn run_help_documents_local_image_forms_without_buildah() {
    let output = Command::new(hermit_test::hermit_binary())
        .args(["run", "--help"])
        .output()
        .expect("run hermit for help");
    assert_eq!(output.status.code(), Some(0));
    let help = stdout_of(&output);
    assert!(help.contains("oci-dir:"), "{help}");
    assert!(help.contains("docker-archive:"), "{help}");
    assert!(help.contains("flattened to the invoking user"), "{help}");
    let flat = help.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(flat.contains("no manifest blob digest"), "{help}");
    assert!(flat.contains("config hash and layer diff_ids"), "{help}");
    assert!(
        flat.contains("unspecified os/architecture is accepted"),
        "{help}"
    );
    assert!(flat.contains("subsecond mtimes"), "{help}");
    assert!(
        !help.contains("buildah"),
        "help must not claim buildah materialization:\n{help}"
    );
    assert!(
        !help.contains("PROTOTYPE"),
        "image mode is supported, not a prototype:\n{help}"
    );
    assert!(
        flat.contains("compose with it"),
        "help must state that --mount/--bind compose with --image:\n{help}"
    );
}
