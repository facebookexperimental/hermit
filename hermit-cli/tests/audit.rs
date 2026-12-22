/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! End-to-end coverage for auditable runs: `hermit run --audit=DIR` writes a
//! record, `hermit reproduce DIR` reruns and checks it, and each check
//! before the rerun refuses a changed record or another hermit.
//!
//! The fixture is an `oci-dir` image built in-test with one layer holding a
//! no-libc guest (`cc -nostdlib -nodefaultlibs -static`, raw syscalls only)
//! whose arguments are operations: `mkdir:P`, `write:P:TEXT`, `link:OLD:NEW`,
//! `symlink:TARGET:NEW`, `out:TEXT`, `err:TEXT`, `urandom:N` (N random bytes
//! from /dev/urandom, printed in hex), `cat:P` (file bytes to stdout, NULs
//! as `\0` text), `splice:P` (file bytes to stdout raw, through splice),
//! `stat:P` (`st_dev st_ino`, or the errno), `lsdir:P` (entry names, one
//! per line), `sleep:N` (nanosleep N seconds), `acl:P` (sets an access ACL
//! on P, silently; `acl-failed` on stderr if it cannot), `cap:P` (sets a
//! file capability on P, silently; `cap-failed` on stderr if it cannot) and
//! `exit:N`. Each test has its own `XDG_CACHE_HOME`, so no test sees
//! another's image trees.
//!
//! Every test but the refusals that come before any guest
//! (`unauditable_options_and_stdin_are_refused_by_name`,
//! `bisect_refuses_audit_by_name`; `hermit analyze` is covered by a unit
//! test) runs an audited guest, which
//! needs CPUID faulting and an exact branch counter: on a host without the
//! counter, `--audit` refuses the run, because the preemption timer would be
//! an input drawn from the host. The validate DAG runs only those two where
//! the hosts have no counter (`test.hermit_integration_on_host`).

#[path = "common/hermit_binary.rs"]
mod hermit_test;

use std::collections::BTreeMap;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::process::Output;
use std::process::Stdio;
use std::sync::OnceLock;

use detcore_model::HERMIT_POLICY_REFUSAL_EXIT;
use hermit_test::test_skip;

static GUEST: OnceLock<PathBuf> = OnceLock::new();

const GUEST_SOURCE: &str = r#"
typedef unsigned long u64;
static inline long sys3(long n, long a, long b, long c) {
    long ret;
    __asm__ volatile("syscall" : "=a"(ret)
                     : "a"(n), "D"(a), "S"(b), "d"(c)
                     : "rcx", "r11", "memory");
    return ret;
}
static inline long sys5(long n, long a, long b, long c, long d, long e) {
    long ret;
    register long r10 __asm__("r10") = d;
    register long r8 __asm__("r8") = e;
    __asm__ volatile("syscall" : "=a"(ret)
                     : "a"(n), "D"(a), "S"(b), "d"(c), "r"(r10), "r"(r8)
                     : "rcx", "r11", "memory");
    return ret;
}
/* An access ACL beyond the mode bits (user:0:r-- and a mask), in the
 * posix_acl_xattr format, version 2: the kernel keeps it as an attribute. */
static const unsigned char acl[44] = {
    2, 0, 0, 0,
    0x01, 0, 6, 0, 0xff, 0xff, 0xff, 0xff,
    0x02, 0, 4, 0, 0, 0, 0, 0,
    0x04, 0, 4, 0, 0xff, 0xff, 0xff, 0xff,
    0x10, 0, 4, 0, 0xff, 0xff, 0xff, 0xff,
    0x20, 0, 4, 0, 0xff, 0xff, 0xff, 0xff,
};
/* A file capability, vfs_cap_data revision 2: cap_net_bind_service (10)
 * permitted, nothing inheritable, not effective. */
static const unsigned char fcap[20] = {
    0, 0, 0, 2,
    0, 4, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0,
};
static u64 slen(const char *s) { u64 n = 0; while (s[n] != '\0') n++; return n; }
static void put(long fd, const char *s, u64 n) {
    while (n > 0) { long w = sys3(1, fd, (long)s, (long)n); if (w <= 0) return; s += w; n -= (u64)w; }
}
static int has_prefix(const char *s, const char *p) {
    while (*p != '\0') { if (*s++ != *p++) return 0; }
    return 1;
}
/* Splits "A:B" at its first colon into two NUL-terminated copies. */
static char first[512], second[512];
static int split(const char *s) {
    u64 i = 0;
    while (s[i] != '\0' && s[i] != ':') { if (i + 1 >= sizeof(first)) return 0; first[i] = s[i]; i++; }
    if (s[i] != ':') return 0;
    first[i] = '\0';
    u64 j = 0;
    i++;
    while (s[i] != '\0') { if (j + 1 >= sizeof(second)) return 0; second[j++] = s[i++]; }
    second[j] = '\0';
    return 1;
}
static long parse(const char *s) { long n = 0; while (*s >= '0' && *s <= '9') n = n * 10 + (*s++ - '0'); return n; }
static void putnum(long v) {
    char buf[32]; int i = 31; buf[i] = 0;
    if (v == 0) { put(1, "0", 1); return; }
    int neg = v < 0; if (neg) v = -v;
    while (v > 0) { buf[--i] = (char)('0' + (v % 10)); v /= 10; }
    if (neg) buf[--i] = '-';
    put(1, buf + i, (u64)(31 - i));
}
static void puterr(long e) { put(1, "ERR ", 4); putnum(e); put(1, "\n", 1); }
static unsigned char io_buf[65536];
static void do_cat(const char *path) {
    long fd = sys3(2, (long)path, 0, 0);
    if (fd < 0) { puterr(-fd); return; }
    long n;
    while ((n = sys3(0, fd, (long)io_buf, (long)sizeof(io_buf))) > 0) {
        for (long i = 0; i < n; i++) {
            if (io_buf[i] == 0) put(1, "\\0", 2); else put(1, (char *)(io_buf + i), 1);
        }
    }
    sys3(3, fd, 0, 0);
}
static long sys6(long n, long a, long b, long c, long d, long e, long f) {
    long ret;
    register long r10 __asm__("r10") = d;
    register long r8 __asm__("r8") = e;
    register long r9 __asm__("r9") = f;
    __asm__ volatile("syscall" : "=a"(ret)
                     : "a"(n), "D"(a), "S"(b), "d"(c), "r"(r10), "r"(r8), "r"(r9)
                     : "rcx", "r11", "memory");
    return ret;
}
static void do_splice(const char *path) {
    long fd = sys3(2, (long)path, 0, 0);
    if (fd < 0) { puterr(-fd); return; }
    int pfd[2];
    long pr = sys3(293, (long)pfd, 0, 0);
    if (pr < 0) { puterr(-pr); sys3(3, fd, 0, 0); return; }
    for (;;) {
        long in = sys6(275, fd, 0, pfd[1], 0, 65536, 0);
        if (in < 0) { puterr(-in); break; }
        if (in == 0) break;
        long left = in;
        while (left > 0) {
            long out = sys6(275, pfd[0], 0, 1, 0, left, 0);
            if (out <= 0) { left = 0; break; }
            left -= out;
        }
    }
    sys3(3, pfd[0], 0, 0);
    sys3(3, pfd[1], 0, 0);
    sys3(3, fd, 0, 0);
}
struct statbuf2 { unsigned long dev, ino; unsigned long nlink; unsigned mode; unsigned uid, gid; int pad; unsigned long rdev; long size; long blksize; long blocks; long atime, atime_nsec, mtime, mtime_nsec, ctime, ctime_nsec; long res[3]; };
static void do_stat(const char *path) {
    struct statbuf2 st;
    long r = sys3(4, (long)path, (long)&st, 0);
    if (r < 0) { puterr(-r); return; }
    putnum((long)st.dev); put(1, " ", 1); putnum((long)st.ino); put(1, "\n", 1);
}
struct dirent64 { unsigned long ino; long off; unsigned short reclen; unsigned char type; char name[]; };
static void do_lsdir(const char *path) {
    long fd = sys3(2, (long)path, 0, 0);
    if (fd < 0) { puterr(-fd); return; }
    long n;
    while ((n = sys3(217, fd, (long)io_buf, (long)sizeof(io_buf))) > 0) {
        long off = 0;
        while (off < n) {
            struct dirent64 *d = (struct dirent64 *)(io_buf + off);
            put(1, d->name, slen(d->name)); put(1, "\n", 1);
            off += d->reclen;
        }
    }
    sys3(3, fd, 0, 0);
}
static void do_sleep(long secs) {
    long req[2] = {secs, 0};
    sys3(35, (long)req, 0, 0);
}
static unsigned char random_buf[256];
void guest_main(long *stack) {
    long argc = stack[0];
    char **argv = (char **)(stack + 1);
    long status = 0;
    for (long i = 1; i < argc; i++) {
        const char *a = argv[i];
        if (has_prefix(a, "mkdir:")) {
            sys3(83, (long)(a + 6), 0755, 0);
        } else if (has_prefix(a, "write:") && split(a + 6)) {
            long fd = sys3(2, (long)first, 0x241, 0644);
            if (fd >= 0) { put(fd, second, slen(second)); sys3(3, fd, 0, 0); }
        } else if (has_prefix(a, "link:") && split(a + 5)) {
            sys3(86, (long)first, (long)second, 0);
        } else if (has_prefix(a, "symlink:") && split(a + 8)) {
            sys3(88, (long)first, (long)second, 0);
        } else if (has_prefix(a, "out:")) {
            put(1, a + 4, slen(a + 4));
        } else if (has_prefix(a, "err:")) {
            put(2, a + 4, slen(a + 4));
        } else if (has_prefix(a, "urandom:")) {
            long n = parse(a + 8);
            if (n > (long)sizeof(random_buf)) n = sizeof(random_buf);
            long fd = sys3(2, (long)"/dev/urandom", 0, 0);
            if (fd >= 0) {
                long r = sys3(0, fd, (long)random_buf, n);
                for (long k = 0; k < r; k++) {
                    char hex[2] = {"0123456789abcdef"[random_buf[k] >> 4], "0123456789abcdef"[random_buf[k] & 15]};
                    put(1, hex, 2);
                }
                put(1, "\n", 1);
                sys3(3, fd, 0, 0);
            }
        } else if (has_prefix(a, "cat:")) {
            do_cat(a + 4);
        } else if (has_prefix(a, "splice:")) {
            do_splice(a + 7);
        } else if (has_prefix(a, "stat:")) {
            do_stat(a + 5);
        } else if (has_prefix(a, "lsdir:")) {
            do_lsdir(a + 6);
        } else if (has_prefix(a, "sleep:")) {
            do_sleep(parse(a + 6));
        } else if (has_prefix(a, "exit:")) {
            status = parse(a + 5);
        } else if (has_prefix(a, "acl:")) {
            /* setxattr(path, "system.posix_acl_access", acl, 44, 0): silent
             * when it works, so that leaving it out changes nothing else. */
            long r = sys5(188, (long)(a + 4), (long)"system.posix_acl_access", (long)acl,
                          (long)sizeof(acl), 0);
            if (r < 0) put(2, "acl-failed\n", 11);
        } else if (has_prefix(a, "cap:")) {
            /* setxattr(path, "security.capability", fcap, 20, 0), silent. */
            long r = sys5(188, (long)(a + 4), (long)"security.capability", (long)fcap,
                          (long)sizeof(fcap), 0);
            if (r < 0) put(2, "cap-failed\n", 11);
        }
    }
    sys3(231, status, 0, 0);
}
__asm__(
    ".globl _start\n"
    "_start:\n"
    " mov %rsp, %rdi\n"
    " and $-16, %rsp\n"
    " call guest_main\n"
    " hlt\n");
"#;

fn guest_binary() -> &'static Path {
    GUEST.get_or_init(|| {
        let build_root = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join("audit-guest")
            .join(std::process::id().to_string());
        std::fs::create_dir_all(&build_root).unwrap();
        let source = build_root.join("guest.c");
        std::fs::write(&source, GUEST_SOURCE).unwrap();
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
            .expect("failed to run cc for the audit guest");
        assert!(
            output.status.success(),
            "audit guest compilation failed:\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        guest
    })
}

fn sha256_hex(data: &[u8]) -> String {
    detcore::Digest::new(data).to_string()
}

fn write_blob(root: &Path, bytes: &[u8]) -> String {
    let hex = sha256_hex(bytes);
    let path = root.join("blobs").join("sha256").join(&hex);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, bytes).unwrap();
    hex
}

/// An `oci-dir` image whose one layer holds `/bin/guest` and the empty
/// directories `/srv` and, when `outbox` is given, `/outbox` with those
/// files in it. Its config runs `/bin/guest` by default (`Cmd`).
fn write_image(root: &Path, outbox: Option<&[(&str, &[u8])]>) {
    write_image_with_config(
        root,
        outbox,
        serde_json::json!({"Env": ["PATH=/bin"], "Cmd": ["/bin/guest"]}),
    );
}

/// [`write_image`] with `run_config` as the image config's `config`.
fn write_image_with_config(
    root: &Path,
    outbox: Option<&[(&str, &[u8])]>,
    run_config: serde_json::Value,
) {
    let guest = std::fs::read(guest_binary()).unwrap();
    let mut builder = tar::Builder::new(Vec::new());
    let mut add = |path: &str, kind: tar::EntryType, mode: u32, data: &[u8]| {
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(kind);
        header.set_mode(mode);
        header.set_mtime(1_700_000_000);
        header.set_size(data.len() as u64);
        builder.append_data(&mut header, path, data).unwrap();
    };
    add("bin/", tar::EntryType::Directory, 0o755, b"");
    add("bin/guest", tar::EntryType::Regular, 0o755, &guest);
    add("srv/", tar::EntryType::Directory, 0o755, b"");
    if let Some(files) = outbox {
        add("outbox/", tar::EntryType::Directory, 0o755, b"");
        for (name, data) in files {
            add(
                &format!("outbox/{name}"),
                tar::EntryType::Regular,
                0o644,
                data,
            );
        }
    }
    let layer = builder.into_inner().unwrap();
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
        "rootfs": {"type": "layers", "diff_ids": [format!("sha256:{}", sha256_hex(&layer))]},
    }))
    .unwrap();
    let config_hex = write_blob(root, &config);
    let layer_hex = write_blob(root, &layer);
    let manifest = serde_json::to_vec(&serde_json::json!({
        "schemaVersion": 2,
        "mediaType": "application/vnd.oci.image.manifest.v1+json",
        "config": {
            "mediaType": "application/vnd.oci.image.config.v1+json",
            "digest": format!("sha256:{config_hex}"),
            "size": config.len(),
        },
        "layers": [{
            "mediaType": "application/vnd.oci.image.layer.v1.tar",
            "digest": format!("sha256:{layer_hex}"),
            "size": layer.len(),
        }],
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
}

/// A test's scratch: its own cache, image and record directory.
struct Scratch {
    _dir: tempfile::TempDir,
    cache: PathBuf,
    image: PathBuf,
    record: PathBuf,
}

fn scratch(outbox: Option<&[(&str, &[u8])]>) -> Scratch {
    let dir = tempfile::TempDir::new().unwrap();
    let cache = dir.path().join("cache");
    let image = dir.path().join("image");
    write_image(&image, outbox);
    let record = dir.path().join("record");
    Scratch {
        cache,
        image,
        record,
        _dir: dir,
    }
}

fn hermit(scratch: &Scratch, binary: &Path, args: &[String]) -> Output {
    let mut command = Command::new(binary);
    command
        .args(args)
        .env("XDG_CACHE_HOME", &scratch.cache)
        .stdin(Stdio::null());
    hermit_test::hermit_output("hermit audit test", &mut command)
}

/// `hermit run --audit=RECORD [extra] -- /bin/guest OPS...`.
fn audit(scratch: &Scratch, extra: &[&str], ops: &[&str]) -> Output {
    let mut args = vec![
        "run".to_owned(),
        format!("--image=oci-dir:{}", scratch.image.display()),
        "--cpu-profile=x86-64-v2".to_owned(),
        format!("--audit={}", scratch.record.display()),
    ];
    args.extend(extra.iter().map(|arg| arg.to_string()));
    args.push("--".to_owned());
    args.push("/bin/guest".to_owned());
    args.extend(ops.iter().map(|op| op.to_string()));
    hermit(scratch, hermit_test::hermit_binary(), &args)
}

fn reproduce_with(scratch: &Scratch, binary: &Path) -> Output {
    hermit(
        scratch,
        binary,
        &["reproduce".to_owned(), scratch.record.display().to_string()],
    )
}

/// `hermit run --audit=RECORD [extra] -- /bin/guest OPS...` into a chosen
/// record directory of the same scratch, so traced and untraced runs
/// share one image path and one cache.
fn audit_into(scratch: &Scratch, record: &Path, extra: &[String], ops: &[&str]) -> Output {
    let mut args = vec![
        "run".to_owned(),
        format!("--image=oci-dir:{}", scratch.image.display()),
        "--cpu-profile=x86-64-v2".to_owned(),
        format!("--audit={}", record.display()),
    ];
    args.extend(extra.iter().cloned());
    args.push("--".to_owned());
    args.push("/bin/guest".to_owned());
    args.extend(ops.iter().map(|op| op.to_string()));
    hermit(scratch, hermit_test::hermit_binary(), &args)
}

fn reproduce_record(scratch: &Scratch, record: &Path) -> Output {
    hermit(
        scratch,
        hermit_test::hermit_binary(),
        &["reproduce".to_owned(), record.display().to_string()],
    )
}

/// The schedule's global events, through either envelope (as in
/// `tests/common/access_trace.rs`, whose reader this mirrors in small).
fn recorded_global_events(events: &[u8]) -> Vec<serde_json::Value> {
    let value: serde_json::Value = serde_json::from_slice(events).unwrap();
    let mut record = &value;
    if let Some(inner) = record
        .get("rcb_history")
        .and_then(|envelope| envelope.get("recording"))
    {
        record = inner;
    }
    if let Some(inner) = record
        .get("slice_boundary_recording")
        .and_then(|envelope| envelope.get("preemptions"))
    {
        record = inner;
    }
    if let Some(envelope) = record.get("incomplete_preemption_record") {
        record = &envelope["record"];
    }
    record["global"].as_array().expect("global events").clone()
}

/// The rows a schedule stores, through either envelope: a boundary
/// recording's `schedule` (its events and slice boundaries), else a legacy
/// record's `global` events. Two runs of one step record equal rows.
fn recorded_schedule_rows(events: &[u8]) -> serde_json::Value {
    let value: serde_json::Value = serde_json::from_slice(events).unwrap();
    let mut record = &value;
    if let Some(inner) = record
        .get("rcb_history")
        .and_then(|envelope| envelope.get("recording"))
    {
        record = inner;
    }
    if let Some(boundaries) = record.get("slice_boundary_recording") {
        return boundaries["schedule"].clone();
    }
    record["global"].clone()
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn describe(output: &Output) -> String {
    format!(
        "status {:?}\nstdout:\n{}\nstderr:\n{}",
        output.status.code(),
        text(&output.stdout),
        text(&output.stderr)
    )
}

fn read_json(path: &Path) -> serde_json::Value {
    serde_json::from_slice(&std::fs::read(path).unwrap())
        .unwrap_or_else(|error| panic!("{} is not JSON: {error}", path.display()))
}

/// Canonical JSON as hermit writes its records: keys sorted by their bytes,
/// no whitespace.
fn canonical(value: &serde_json::Value) -> String {
    use serde_json::Value;
    match value {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort_by(|a, b| a.as_bytes().cmp(b.as_bytes()));
            let fields: Vec<String> = keys
                .into_iter()
                .map(|key| format!("{}:{}", Value::String(key.clone()), canonical(&map[key])))
                .collect();
            format!("{{{}}}", fields.join(","))
        }
        Value::Array(items) => format!(
            "[{}]",
            items.iter().map(canonical).collect::<Vec<_>>().join(",")
        ),
        scalar => scalar.to_string(),
    }
}

/// Rewrites `step.json` through `edit`, in canonical form, keeping the
/// recorded result.
fn edit_step(record: &Path, edit: impl FnOnce(&mut serde_json::Value)) {
    let path = record.join("step.json");
    let mut step = read_json(&path);
    edit(&mut step);
    std::fs::write(&path, canonical(&step)).unwrap();
}

/// Replaces an object's bytes (objects are written read-only).
fn rewrite_object(record: &Path, sha256: &str, edit: impl FnOnce(&mut Vec<u8>)) {
    let path = record.join("objects/sha256").join(sha256);
    let mut bytes = std::fs::read(&path).unwrap();
    edit(&mut bytes);
    std::fs::remove_file(&path).unwrap();
    std::fs::write(&path, &bytes).unwrap();
}

const T1_OPS: &[&str] = &[
    "mkdir:/tmp/junk",
    "write:/tmp/junk/b:scratch",
    "write:/outbox/a:kept",
    "link:/outbox/a:/outbox/a2",
    "symlink:a:/outbox/s",
    "out:hello",
    "err:oops",
    "exit:3",
];

/// The audited run exits with the guest's status, prints its streams, and
/// writes a record whose step ID is the digest of `step.json`; reproducing
/// it gives REPRODUCED and exit 0.
#[test]
fn an_audited_run_records_its_output_and_reproduces() {
    let scratch = scratch(None);
    let output = audit(&scratch, &[], T1_OPS);
    assert_eq!(output.status.code(), Some(3), "{}", describe(&output));
    assert_eq!(text(&output.stdout), "hello");
    let stderr = text(&output.stderr);
    assert!(stderr.contains("oops"), "{stderr}");
    let step_bytes = std::fs::read(scratch.record.join("step.json")).unwrap();
    let step_id = sha256_hex(&step_bytes);
    assert!(
        stderr.contains(&format!("hermit: step {step_id}  exit 3  kept 2 file(s)")),
        "{stderr}"
    );
    assert_eq!(
        canonical(&read_json(&scratch.record.join("step.json"))),
        text(&step_bytes)
    );

    let step = read_json(&scratch.record.join("step.json"));
    assert_eq!(step["schema"], "hermit-recording-manifest/v5");
    assert_eq!(step["kind"], "audited");
    assert_eq!(step["result"]["exit"]["code"], 3);
    assert_eq!(step["result"]["stdout"]["sha256"], sha256_hex(b"hello"));
    assert_eq!(step["result"]["stderr"]["sha256"], sha256_hex(b"oops"));
    assert_eq!(step["inputs"]["run"]["strict"], true);
    assert_eq!(step["inputs"]["host_drawn"], serde_json::json!({}));
    assert!(step["inputs"]["run"].get("audit").is_none(), "{step}");
    let kept: Vec<&str> = step["result"]["kept"]
        .as_array()
        .unwrap()
        .iter()
        .map(|kept| kept["path"].as_str().unwrap())
        .collect();
    assert_eq!(kept, ["/outbox/a", "/outbox/a2"]);
    let kept_object = scratch
        .record
        .join("objects/sha256")
        .join(sha256_hex(b"kept"));
    assert_eq!(std::fs::read(&kept_object).unwrap(), b"kept");

    let listing_bytes = std::fs::read(scratch.record.join("listing.json")).unwrap();
    assert_eq!(
        step["result"]["listing"]["sha256"],
        sha256_hex(&listing_bytes)
    );
    let listing = read_json(&scratch.record.join("listing.json"));
    let entries = listing["entries"].as_array().unwrap();
    let entry = |path: &str| {
        entries
            .iter()
            .find(|entry| entry["path"] == path)
            .unwrap_or_else(|| panic!("{path} is not listed: {listing}"))
    };
    assert_eq!(entry("/tmp/junk/b")["sha256"], sha256_hex(b"scratch"));
    assert_eq!(entry("/tmp/junk")["kind"], "dir");
    assert_eq!(entry("/outbox/s")["kind"], "symlink");
    assert_eq!(entry("/outbox/s")["target"], "a");
    assert_eq!(entry("/outbox/a")["link"], entry("/outbox/a2")["link"]);
    assert!(entry("/outbox/a")["link"].is_u64(), "{listing}");
    assert_eq!(entry("/outbox/a")["uid"], 0);
    let paths: Vec<&str> = entries
        .iter()
        .map(|e| e["path"].as_str().unwrap())
        .collect();
    let mut sorted = paths.clone();
    sorted.sort_by(|a, b| a.as_bytes().cmp(b.as_bytes()));
    assert_eq!(paths, sorted);

    let execution = read_json(&scratch.record.join("execution.json"));
    assert_eq!(execution["schema"], "hermit-step-execution/v1");
    assert_eq!(execution["step"], step_id);
    // Where the image was is a fact of this execution, never of the shared
    // record, which names the image by content.
    let locator = format!("oci-dir:{}", scratch.image.display());
    assert_eq!(execution["image_locator"], locator.as_str());
    assert!(
        !text(&step_bytes).contains(&scratch.image.display().to_string()),
        "step.json names the image's host path: {}",
        text(&step_bytes)
    );
    assert!(step["inputs"]["run"].get("image").is_none(), "{step}");
    assert_eq!(step["image"]["source"], "oci-dir");
    // The epoch, given here through HERMIT_EPOCH, is recorded and printed in
    // one spelling.
    assert_eq!(step["inputs"]["run"]["epoch"], "2026-01-01T00:00:00Z");
    assert!(
        stderr.contains("epoch 2026-01-01T00:00:00Z (given)"),
        "{stderr}"
    );

    let reproduced = reproduce_with(&scratch, hermit_test::hermit_binary());
    assert_eq!(
        reproduced.status.code(),
        Some(0),
        "{}",
        describe(&reproduced)
    );
    let stdout = text(&reproduced.stdout);
    assert!(
        stdout.starts_with(&format!("REPRODUCED step {step_id}: ")),
        "{stdout}"
    );
    assert!(stdout.contains("/outbox/a equal"), "{stdout}");
    let rerun = read_json(&scratch.record.join("reproductions/1/execution.json"));
    assert_eq!(rerun["reproduction"]["verdict"], "REPRODUCED");
    assert_eq!(rerun["reproduction"]["of"], step_id);
    // The rerun of the same step writes the same step record.
    assert_eq!(
        std::fs::read(scratch.record.join("reproductions/1/step.json")).unwrap(),
        step_bytes
    );
}

/// A traced audited run writes the trace and its implied schedule at
/// the fixed names in the record directory. Recording is a
/// semantic input, so the traced step differs from the untraced
/// step by exactly the `record-preemptions` input; the three
/// spellings of the schedule request bind to the same effective
/// recording inputs and keep one step byte-identical among
/// themselves, with `listing.json` and the result unchanged, and
/// the traced record still reproduces (its inputs carry the
/// recording), with no trace in the reproduction.
#[test]
fn a_traced_audited_run_keeps_the_untraced_step() {
    let scratch = scratch(None);
    let plain_record = scratch._dir.path().join("record-plain");
    let plain = audit_into(&scratch, &plain_record, &[], T1_OPS);
    assert_eq!(plain.status.code(), Some(3), "{}", describe(&plain));
    assert!(
        !plain_record.join("schedule.json").exists(),
        "an untraced run implies no schedule"
    );
    let plain_step = std::fs::read(plain_record.join("step.json")).unwrap();
    let plain_listing = std::fs::read(plain_record.join("listing.json")).unwrap();
    // A recording run's step is the untraced step plus exactly the
    // recording input.
    let mut expected: serde_json::Value = serde_json::from_slice(&plain_step).unwrap();
    expected["inputs"]["run"]["record-preemptions"] = serde_json::Value::Bool(true);
    // Every recording spelling binds the same effective inputs, so their
    // step.json files must agree byte for byte, not only as values.
    let mut recording_steps: Vec<(String, Vec<u8>)> = Vec::new();

    for (name, extra) in [
        (
            "implied",
            vec![format!(
                "--record-access-trace-to={}",
                scratch
                    ._dir
                    .path()
                    .join("record-implied/access-trace.jsonl")
                    .display()
            )],
        ),
        (
            "explicit",
            vec![
                format!(
                    "--record-access-trace-to={}",
                    scratch
                        ._dir
                        .path()
                        .join("record-explicit/access-trace.jsonl")
                        .display()
                ),
                format!(
                    "--record-preemptions-to={}",
                    scratch
                        ._dir
                        .path()
                        .join("record-explicit/schedule.json")
                        .display()
                ),
            ],
        ),
        (
            "bare",
            vec![
                format!(
                    "--record-access-trace-to={}",
                    scratch
                        ._dir
                        .path()
                        .join("record-bare/access-trace.jsonl")
                        .display()
                ),
                "--record-preemptions".to_owned(),
            ],
        ),
    ] {
        let record = scratch._dir.path().join(format!("record-{name}"));
        let output = audit_into(&scratch, &record, &extra, T1_OPS);
        assert_eq!(
            output.status.code(),
            Some(3),
            "{name}: {}",
            describe(&output)
        );
        assert_eq!(output.stdout, plain.stdout, "{name}");
        // The traced step differs from the untraced step by
        // exactly the recording input; every spelling binds the
        // same effective recording, so the traced steps agree.
        let step: serde_json::Value =
            serde_json::from_slice(&std::fs::read(record.join("step.json")).unwrap()).unwrap();
        assert_eq!(
            step, expected,
            "{name}: tracing moved more than the recording input"
        );
        recording_steps.push((
            name.to_owned(),
            std::fs::read(record.join("step.json")).unwrap(),
        ));
        assert_eq!(
            std::fs::read(record.join("listing.json")).unwrap(),
            plain_listing,
            "{name}"
        );
        assert!(record.join("access-trace.jsonl").exists(), "{name}");
        assert!(record.join("schedule.json").exists(), "{name}");
        assert!(
            text(&output.stderr).contains("access trace written to"),
            "{name}: {}",
            describe(&output)
        );
    }

    let traced = scratch._dir.path().join("record-implied");
    let reproduced = reproduce_record(&scratch, &traced);
    assert_eq!(
        reproduced.status.code(),
        Some(0),
        "{}",
        describe(&reproduced)
    );
    assert!(
        text(&reproduced.stdout).starts_with("REPRODUCED step "),
        "{}",
        describe(&reproduced)
    );
    assert_eq!(
        std::fs::read(traced.join("reproductions/1/step.json")).unwrap(),
        std::fs::read(traced.join("step.json")).unwrap(),
        "the reproduction of a recording record keeps its step"
    );
    assert!(!traced.join("reproductions/1/access-trace.jsonl").exists());
    // The reproduction reruns the recording input, so it records the
    // schedule again, inside its own directory, with the same rows.
    let original_rows =
        recorded_schedule_rows(&std::fs::read(traced.join("schedule.json")).unwrap());
    assert!(!original_rows.is_null(), "the schedule stores rows");
    assert_eq!(
        recorded_schedule_rows(
            &std::fs::read(traced.join("reproductions/1/schedule.json")).unwrap()
        ),
        original_rows,
        "the reproduction records the same schedule"
    );

    // A schedule-only audited run binds the same effective recording
    // input as the traced runs, so its step is theirs. Its record, which
    // carries `record-preemptions: true`, reproduces as itself.
    let schedule_only = scratch._dir.path().join("record-schedule-only");
    let output = audit_into(
        &scratch,
        &schedule_only,
        &["--record-preemptions".to_owned()],
        T1_OPS,
    );
    assert_eq!(output.status.code(), Some(3), "{}", describe(&output));
    assert_eq!(output.stdout, plain.stdout);
    let step: serde_json::Value =
        serde_json::from_slice(&std::fs::read(schedule_only.join("step.json")).unwrap()).unwrap();
    assert_eq!(step, expected, "the schedule-only step is the traced step");
    recording_steps.push((
        "schedule-only".to_owned(),
        std::fs::read(schedule_only.join("step.json")).unwrap(),
    ));
    for (name, bytes) in &recording_steps {
        assert_eq!(
            bytes, &recording_steps[0].1,
            "{name}: step.json bytes differ from {}'s",
            recording_steps[0].0
        );
    }
    assert!(schedule_only.join("schedule.json").exists());
    assert!(!schedule_only.join("access-trace.jsonl").exists());
    let reproduced = reproduce_record(&scratch, &schedule_only);
    assert_eq!(
        reproduced.status.code(),
        Some(0),
        "{}",
        describe(&reproduced)
    );
    assert!(
        text(&reproduced.stdout).starts_with("REPRODUCED step "),
        "{}",
        describe(&reproduced)
    );
    assert_eq!(
        std::fs::read(schedule_only.join("reproductions/1/step.json")).unwrap(),
        std::fs::read(schedule_only.join("step.json")).unwrap(),
        "a record carrying record-preemptions reproduces as itself"
    );
}

/// A traced audited run whose trace stops at its cap has no end
/// line, so the record is refused and leaves no record, trace,
/// or schedule behind.
#[test]
fn a_capped_traced_audited_run_is_refused() {
    let scratch = scratch(None);
    let record = scratch._dir.path().join("record-capped");
    let output = audit_into(
        &scratch,
        &record,
        &[
            format!(
                "--record-access-trace-to={}",
                record.join("access-trace.jsonl").display()
            ),
            "--access-trace-max-records=1".to_owned(),
        ],
        T1_OPS,
    );
    assert_eq!(
        output.status.code(),
        Some(HERMIT_POLICY_REFUSAL_EXIT),
        "{}",
        describe(&output)
    );
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("access trace is incomplete"),
        "{}",
        describe(&output)
    );
    assert!(!record.join("step.json").exists(), "no record");
    assert!(!record.join("access-trace.jsonl").exists(), "no trace");
    assert!(!record.join("schedule.json").exists(), "no schedule");
}

/// The guest's own view of a traced image run equals its view
/// untraced: the sinks live on the host, outside the guest's
/// filesystem, so listing / and stating the sink paths answer
/// the same with and without the trace.
#[test]
fn a_traced_guest_sees_the_untraced_filesystem() {
    let scratch = scratch(None);
    let ops = [
        "lsdir:/",
        "stat:/access-trace.jsonl",
        "cat:/access-trace.jsonl",
        "splice:/access-trace.jsonl",
        "stat:/schedule.json",
        "out:done",
    ];
    let plain_record = scratch._dir.path().join("record-plain");
    let plain = audit_into(&scratch, &plain_record, &[], &ops);
    assert_eq!(plain.status.code(), Some(0), "{}", describe(&plain));
    let traced_record = scratch._dir.path().join("record-traced");
    let traced = audit_into(
        &scratch,
        &traced_record,
        &[format!(
            "--record-access-trace-to={}",
            traced_record.join("access-trace.jsonl").display()
        )],
        &ops,
    );
    assert_eq!(traced.status.code(), Some(0), "{}", describe(&traced));
    assert_eq!(traced.stdout, plain.stdout, "the guest's view is unchanged");
    let step: serde_json::Value =
        serde_json::from_slice(&std::fs::read(traced_record.join("step.json")).unwrap()).unwrap();
    let mut expected: serde_json::Value =
        serde_json::from_slice(&std::fs::read(plain_record.join("step.json")).unwrap()).unwrap();
    expected["inputs"]["run"]["record-preemptions"] = serde_json::Value::Bool(true);
    assert_eq!(
        step, expected,
        "the step differs by exactly the recording input"
    );
    assert!(traced_record.join("access-trace.jsonl").exists());
    assert!(traced_record.join("schedule.json").exists());
}

/// The trace of a traced audited run is complete: it parses, ends
/// with its end line, its indices name the run's own schedule
/// events, and its records reach the run's own writes.
#[test]
fn a_traced_audited_runs_trace_names_its_own_events() {
    let scratch = scratch(None);
    let trace_arg = format!(
        "--record-access-trace-to={}",
        scratch.record.join("access-trace.jsonl").display()
    );
    let output = audit(&scratch, &[&trace_arg], T1_OPS);
    assert_eq!(output.status.code(), Some(3), "{}", describe(&output));

    let trace = detcore_model::access_trace::read_access_trace(
        std::fs::read(scratch.record.join("access-trace.jsonl"))
            .unwrap()
            .as_slice(),
    )
    .expect("the trace parses");
    let events =
        recorded_global_events(&std::fs::read(scratch.record.join("schedule.json")).unwrap());
    let end = trace.end.expect("the trace ends whole");
    assert_eq!(end.events as usize, events.len(), "end line event count");
    assert_eq!(end.records as usize, trace.records.len());

    let syscall_event = |index: u64, tid: i32, number: i64, phase: &str| {
        let event = &events[index as usize];
        assert_eq!(event["dettid"], tid, "event {index}: {event}");
        assert_eq!(
            event["op"]["Syscall"],
            serde_json::json!([number, phase]),
            "event {index}: {event}"
        );
    };
    let mut first = true;
    let mut reaches_outbox = false;
    for record in &trace.records {
        let detcore_model::access_trace::TraceRecord::Syscall(call) = record else {
            continue;
        };
        if first {
            first = false;
            assert_eq!(
                (call.sysno.name(), call.nth),
                ("execve", 1),
                "first record: {call:?}"
            );
        }
        syscall_event(call.pre, call.tid.as_raw(), call.sysno as i64, "Prehook");
        if let Some(post) = call.post {
            syscall_event(post, call.tid.as_raw(), call.sysno as i64, "Posthook");
        }
        for access in &call.accesses {
            if let detcore_model::access_trace::Access::Fd {
                op:
                    detcore_model::access_trace::FdOp::Open {
                        path: Some(path), ..
                    },
                ..
            } = access
                && path.contains("/outbox/a")
            {
                reaches_outbox = true;
            }
        }
    }
    assert!(
        reaches_outbox,
        "the trace names the run's own /outbox/a open"
    );
}

/// A plain image run traces to host files: the trace completes, the
/// schedule parses, and the guest's output is the untraced run's. A
/// schedule-only image run likewise leaves a parseable schedule.
#[test]
fn an_image_run_traces_to_host_files() {
    let scratch = scratch(None);
    let run_plain = |extra: &[String]| -> Output {
        let mut args = vec![
            "run".to_owned(),
            format!("--image=oci-dir:{}", scratch.image.display()),
            "--cpu-profile=x86-64-v2".to_owned(),
        ];
        args.extend(extra.iter().cloned());
        args.push("--".to_owned());
        args.push("/bin/guest".to_owned());
        args.extend(
            ["write:/tmp/x:img", "out:hello"]
                .iter()
                .map(|s| s.to_string()),
        );
        hermit(&scratch, hermit_test::hermit_binary(), &args)
    };
    let untraced = run_plain(&[]);
    assert_eq!(untraced.status.code(), Some(0), "{}", describe(&untraced));

    let trace_path = scratch._dir.path().join("trace.jsonl");
    let schedule_path = scratch._dir.path().join("sched.json");
    let traced = run_plain(&[
        format!("--record-preemptions-to={}", schedule_path.display()),
        format!("--record-access-trace-to={}", trace_path.display()),
    ]);
    assert_eq!(traced.status.code(), Some(0), "{}", describe(&traced));
    assert_eq!(traced.stdout, untraced.stdout);
    let trace = detcore_model::access_trace::read_access_trace(
        std::fs::read(&trace_path).unwrap().as_slice(),
    )
    .expect("the trace parses");
    assert!(trace.end.is_some(), "the image trace ends whole");
    let events = recorded_global_events(&std::fs::read(&schedule_path).unwrap());
    assert!(!events.is_empty(), "the schedule names events");

    let schedule_only_path = scratch._dir.path().join("sched-only.json");
    let schedule_only = run_plain(&[format!(
        "--record-preemptions-to={}",
        schedule_only_path.display()
    )]);
    assert_eq!(
        schedule_only.status.code(),
        Some(0),
        "{}",
        describe(&schedule_only)
    );
    assert_eq!(schedule_only.stdout, untraced.stdout);
    let events = recorded_global_events(&std::fs::read(&schedule_only_path).unwrap());
    assert!(!events.is_empty(), "the schedule-only schedule parses");
}

/// A plain image run refused before its sinks are armed creates no sink
/// files: the image's layer blob is corrupted, and the image is refused
/// before `trace_sinks::arm` runs. (The removal of sinks after arming, by
/// the exit class, is tested through `launch_in_container` itself, in
/// `run.rs`'s `a_launch_ending_in_an_internal_failure_removes_its_sinks`.)
#[test]
fn an_image_refused_before_arming_creates_no_sink_files() {
    let scratch = scratch(None);
    let index = read_json(&scratch.image.join("index.json"));
    let blob = |digest: &serde_json::Value| {
        scratch
            .image
            .join("blobs/sha256")
            .join(digest.as_str().unwrap().strip_prefix("sha256:").unwrap())
    };
    let manifest = read_json(&blob(&index["manifests"][0]["digest"]));
    std::fs::write(blob(&manifest["layers"][0]["digest"]), b"corrupt layer").unwrap();
    let trace = scratch._dir.path().join("trace.jsonl");
    let schedule = scratch._dir.path().join("sched.json");
    let output = hermit(
        &scratch,
        hermit_test::hermit_binary(),
        &[
            "run".to_owned(),
            format!("--image=oci-dir:{}", scratch.image.display()),
            "--cpu-profile=x86-64-v2".to_owned(),
            format!("--record-preemptions-to={}", schedule.display()),
            format!("--record-access-trace-to={}", trace.display()),
            "--".to_owned(),
            "/bin/guest".to_owned(),
            "out:never".to_owned(),
        ],
    );
    assert_ne!(output.status.code(), Some(0), "{}", describe(&output));
    assert!(!trace.exists(), "no trace file: {}", describe(&output));
    assert!(
        !schedule.exists(),
        "no schedule file: {}",
        describe(&output)
    );
}

/// An image run's sink under the host's /tmp lands there whatever TMPDIR
/// says: the launcher opens it on the host at the path given, before the
/// image replaces the root (the guest's /tmp is the container's own).
#[test]
fn an_image_run_sink_under_host_tmp_lands_there_whatever_tmpdir_says() {
    let scratch = scratch(None);
    let host_tmp = tempfile::Builder::new()
        .prefix("hermit-audit-sink-")
        .tempdir_in("/tmp")
        .unwrap();
    let other_tmpdir = scratch._dir.path().join("tmpdir");
    std::fs::create_dir(&other_tmpdir).unwrap();
    let trace = host_tmp.path().join("trace.jsonl");
    let schedule = host_tmp.path().join("sched.json");
    let mut command = Command::new(hermit_test::hermit_binary());
    command
        .arg("run")
        .arg(format!("--image=oci-dir:{}", scratch.image.display()))
        .arg("--cpu-profile=x86-64-v2")
        .arg(format!("--record-preemptions-to={}", schedule.display()))
        .arg(format!("--record-access-trace-to={}", trace.display()))
        .args(["--", "/bin/guest", "out:hello"])
        .env("XDG_CACHE_HOME", &scratch.cache)
        .env("TMPDIR", &other_tmpdir)
        .stdin(Stdio::null());
    let output = hermit_test::hermit_output("hermit audit test", &mut command);
    assert_eq!(output.status.code(), Some(0), "{}", describe(&output));
    let parsed =
        detcore_model::access_trace::read_access_trace(std::fs::read(&trace).unwrap().as_slice())
            .expect("the /tmp trace parses");
    assert!(parsed.end.is_some(), "the /tmp trace ends whole");
    assert!(schedule.exists(), "the /tmp schedule was written");
}

/// Audited trace/schedule destinations other than the fixed names
/// refuse by name (exit 122) and write nothing; so do the retained
/// inside-image outputs.
#[test]
fn audited_trace_destinations_outside_the_fixed_names_refuse() {
    let scratch = scratch(None);
    let record = scratch._dir.path().join("record");
    for (extra, named) in [
        (
            vec![format!(
                "--record-access-trace-to={}",
                scratch._dir.path().join("elsewhere.jsonl").display()
            )],
            "--record-access-trace-to",
        ),
        (
            vec![format!(
                "--record-access-trace-to={}",
                record.join("other.jsonl").display()
            )],
            "access-trace.jsonl",
        ),
        (
            vec![format!(
                "--record-preemptions-to={}",
                record.join("other.json").display()
            )],
            "schedule.json",
        ),
        (
            vec![format!(
                "--record-access-trace-to={}",
                record.join("schedule.json").display()
            )],
            "access-trace.jsonl",
        ),
        (
            vec![format!(
                "--record-preemptions-to={}",
                record.join("access-trace.jsonl").display()
            )],
            "schedule.json",
        ),
        (
            vec![format!(
                "--summary-json={}",
                record.join("summary.json").display()
            )],
            "--summary-json",
        ),
    ] {
        let output = audit_into(&scratch, &record, &extra, &["out:hi"]);
        assert_eq!(
            output.status.code(),
            Some(HERMIT_POLICY_REFUSAL_EXIT),
            "{extra:?}: {}",
            describe(&output)
        );
        assert!(
            text(&output.stderr).contains(named),
            "{extra:?}: {}",
            describe(&output)
        );
        assert!(output.stdout.is_empty(), "{extra:?}: the guest ran");
        assert!(!record.join("step.json").exists(), "{extra:?}");
        assert!(!record.join("access-trace.jsonl").exists(), "{extra:?}");
        assert!(!record.join("schedule.json").exists(), "{extra:?}");
    }
    // A plain image trace into a nonexistent directory fails before
    // the guest runs and creates no trace file.
    let trace_path = scratch._dir.path().join("no-such-dir/trace.jsonl");
    let args = vec![
        "run".to_owned(),
        format!("--image=oci-dir:{}", scratch.image.display()),
        "--cpu-profile=x86-64-v2".to_owned(),
        format!(
            "--record-preemptions-to={}",
            scratch._dir.path().join("sched.json").display()
        ),
        format!("--record-access-trace-to={}", trace_path.display()),
        "--".to_owned(),
        "/bin/guest".to_owned(),
        "out:hi".to_owned(),
    ];
    let output = hermit(&scratch, hermit_test::hermit_binary(), &args);
    assert_ne!(output.status.code(), Some(0), "{}", describe(&output));
    assert!(
        output.stdout.is_empty(),
        "the guest ran: {}",
        describe(&output)
    );
    assert!(
        text(&output.stderr).contains("trace.jsonl"),
        "{}",
        describe(&output)
    );
    assert!(!trace_path.exists());
    assert!(!scratch._dir.path().join("sched.json").exists());
}

/// A traced audited run stopped by its virtual timeout leaves no
/// record, trace or schedule; an unaudited image run stopped the
/// same way leaves a complete trace of the partial run (the
/// scheduler ends the run cleanly and the writer finishes it).
#[test]
fn a_timed_out_traced_run_leaves_no_record() {
    let scratch = scratch(None);
    let record = scratch._dir.path().join("record");
    let output = audit_into(
        &scratch,
        &record,
        &[
            format!(
                "--record-access-trace-to={}",
                record.join("access-trace.jsonl").display()
            ),
            "--virtual-timeout=2000000000".to_owned(),
        ],
        &["sleep:60"],
    );
    assert_eq!(output.status.code(), Some(124), "{}", describe(&output));
    assert!(!record.join("step.json").exists());
    assert!(!record.join("access-trace.jsonl").exists());
    assert!(!record.join("schedule.json").exists());

    let trace_path = scratch._dir.path().join("trace.jsonl");
    let output = hermit(
        &scratch,
        hermit_test::hermit_binary(),
        &[
            "run".to_owned(),
            format!("--image=oci-dir:{}", scratch.image.display()),
            "--cpu-profile=x86-64-v2".to_owned(),
            "--virtual-timeout=2000000000".to_owned(),
            format!(
                "--record-preemptions-to={}",
                scratch._dir.path().join("sched.json").display()
            ),
            format!("--record-access-trace-to={}", trace_path.display()),
            "--".to_owned(),
            "/bin/guest".to_owned(),
            "sleep:60".to_owned(),
        ],
    );
    assert_eq!(output.status.code(), Some(124), "{}", describe(&output));
    let trace = detcore_model::access_trace::read_access_trace(
        std::fs::read(&trace_path).unwrap().as_slice(),
    )
    .expect("the partial trace parses");
    let end = trace.end.expect("the partial trace ends whole");
    let events =
        recorded_global_events(&std::fs::read(scratch._dir.path().join("sched.json")).unwrap());
    assert_eq!(end.events as usize, events.len());
    assert_eq!(end.records as usize, trace.records.len());
}

/// One flipped byte in a kept object is refused before any rerun, naming
/// the kept file.
#[test]
fn a_changed_kept_object_is_refused_before_any_rerun() {
    let scratch = scratch(None);
    let output = audit(&scratch, &[], &["write:/outbox/a:kept"]);
    assert_eq!(output.status.code(), Some(0), "{}", describe(&output));
    rewrite_object(&scratch.record, &sha256_hex(b"kept"), |bytes| bytes[0] ^= 1);
    let refused = reproduce_with(&scratch, hermit_test::hermit_binary());
    assert_eq!(
        refused.status.code(),
        Some(HERMIT_POLICY_REFUSAL_EXIT),
        "{}",
        describe(&refused)
    );
    let stderr = text(&refused.stderr);
    assert!(stderr.contains("/outbox/a"), "{stderr}");
    assert!(stderr.contains("HERMIT_POLICY_REFUSAL"), "{stderr}");
    assert!(!scratch.record.join("reproductions/1").exists());
}

/// `--into` naming an existing record, here the record itself, is refused
/// before any rerun, and the record is left exactly as it was: no verdict is
/// written, and a rerun that wrote nothing is never compared.
#[test]
fn reproduce_into_an_existing_record_is_refused_and_writes_no_verdict() {
    let scratch = scratch(None);
    let output = audit(&scratch, &[], &["out:hello"]);
    assert_eq!(output.status.code(), Some(0), "{}", describe(&output));
    let before = snapshot(&scratch.record);
    let record = scratch.record.display().to_string();
    let refused = hermit(
        &scratch,
        hermit_test::hermit_binary(),
        &[
            "reproduce".to_owned(),
            record.clone(),
            format!("--into={record}"),
        ],
    );
    assert_eq!(
        refused.status.code(),
        Some(HERMIT_POLICY_REFUSAL_EXIT),
        "{}",
        describe(&refused)
    );
    let stderr = text(&refused.stderr);
    assert!(stderr.contains("--into"), "{stderr}");
    assert!(stderr.contains("not empty"), "{stderr}");
    assert!(
        !text(&refused.stdout).contains("REPRODUCED"),
        "{}",
        describe(&refused)
    );
    assert_eq!(snapshot(&scratch.record), before);
}

/// A record directory whose `reproductions` is a symbolic link to another
/// directory is refused before any rerun, and the link's target gains
/// nothing: the rerun's record is never written outside the record
/// directory. Control: with the link removed, the same record reproduces into
/// its own `reproductions/1`.
#[test]
fn a_symlinked_reproductions_directory_is_refused_and_its_target_gains_nothing() {
    let scratch = scratch(None);
    let output = audit(&scratch, &[], &["out:hello"]);
    assert_eq!(output.status.code(), Some(0), "{}", describe(&output));
    let elsewhere = scratch.record.parent().unwrap().join("elsewhere");
    std::fs::create_dir(&elsewhere).unwrap();
    std::fs::write(
        elsewhere.join("marker.txt"),
        b"the reproducer's own directory\n",
    )
    .unwrap();
    let link = scratch.record.join("reproductions");
    std::os::unix::fs::symlink(&elsewhere, &link).unwrap();
    let before = snapshot(&elsewhere);
    let refused = reproduce_with(&scratch, hermit_test::hermit_binary());
    assert_eq!(
        refused.status.code(),
        Some(HERMIT_POLICY_REFUSAL_EXIT),
        "{}",
        describe(&refused)
    );
    let stderr = text(&refused.stderr);
    assert!(
        stderr.contains("reproductions is a symbolic link"),
        "{stderr}"
    );
    assert!(stderr.contains("HERMIT_POLICY_REFUSAL"), "{stderr}");
    assert!(
        !text(&refused.stdout).contains("REPRODUCED"),
        "{}",
        describe(&refused)
    );
    assert_eq!(snapshot(&elsewhere), before);

    std::fs::remove_file(&link).unwrap();
    let reproduced = reproduce_with(&scratch, hermit_test::hermit_binary());
    assert_eq!(
        reproduced.status.code(),
        Some(0),
        "{}",
        describe(&reproduced)
    );
    assert!(
        text(&reproduced.stdout).starts_with("REPRODUCED step "),
        "{}",
        describe(&reproduced)
    );
    assert!(scratch.record.join("reproductions/1/step.json").is_file());
    assert_eq!(snapshot(&elsewhere), before);
}

/// `hermit reproduce RECORD` under a WALL backstop of 120 s (`timeout`), so a
/// refusal that regressed into a wait on a FIFO fails its test with exit 124
/// instead of hanging it. A refusal takes well under a second.
fn reproduce_bounded(scratch: &Scratch) -> Output {
    let mut command = Command::new("timeout");
    command
        .args(["-k", "10", "120"])
        .arg(hermit_test::hermit_binary())
        .arg("reproduce")
        .arg(&scratch.record)
        .env("XDG_CACHE_HOME", &scratch.cache)
        .stdin(Stdio::null());
    hermit_test::hermit_output("hermit reproduce, bounded", &mut command)
}

fn mkfifo(path: &Path) {
    let status = Command::new("mkfifo").arg(path).status().unwrap();
    assert!(status.success(), "mkfifo {}: {status}", path.display());
}

/// Each of a record's files, and its objects directory, is read only as a
/// file or directory of the record's own: one replaced by a FIFO is refused
/// at once, by name, never waited on; step.json replaced by a symbolic link
/// to its own bytes is refused too. No reproduction directory is made.
/// Control: restored, the record reproduces.
#[test]
fn record_files_that_are_fifos_or_links_are_refused_promptly() {
    let scratch = scratch(None);
    let output = audit(&scratch, &[], &["out:hello"]);
    assert_eq!(output.status.code(), Some(0), "{}", describe(&output));
    let aside = scratch.record.parent().unwrap().join("aside");
    let refuse = |what: &str, expected: &str| {
        let refused = reproduce_bounded(&scratch);
        assert_eq!(
            refused.status.code(),
            Some(HERMIT_POLICY_REFUSAL_EXIT),
            "{what}: {}",
            describe(&refused)
        );
        let stderr = text(&refused.stderr);
        assert!(stderr.contains(expected), "{what}: {stderr}");
        assert!(
            !scratch.record.join("reproductions").exists(),
            "{what}: {}",
            describe(&refused)
        );
    };
    for (name, expected) in [
        ("step.json", "step.json is not a regular file"),
        ("listing.json", "listing.json is not a regular file"),
        ("execution.json", "execution.json is not a regular file"),
        ("objects/sha256", "objects/sha256 is not a directory"),
    ] {
        let path = scratch.record.join(name);
        std::fs::rename(&path, &aside).unwrap();
        mkfifo(&path);
        refuse(name, expected);
        std::fs::remove_file(&path).unwrap();
        std::fs::rename(&aside, &path).unwrap();
    }
    let step = scratch.record.join("step.json");
    std::fs::rename(&step, &aside).unwrap();
    std::os::unix::fs::symlink(&aside, &step).unwrap();
    refuse("step.json as a link", "step.json is a symbolic link");
    std::fs::remove_file(&step).unwrap();
    std::fs::rename(&aside, &step).unwrap();

    let reproduced = reproduce_with(&scratch, hermit_test::hermit_binary());
    assert_eq!(
        reproduced.status.code(),
        Some(0),
        "{}",
        describe(&reproduced)
    );
}

/// A record whose inputs name output options, which hermit never records,
/// is refused before any rerun, naming each, and nothing is written: no file
/// the options name, an existing one is left as it was, and no reproduction
/// directory appears. First the log ring alone (`--log-ring` with
/// `--log-ring-file`, which hermit opens on the host at startup), pointing
/// at an existing file of the reproducer's; then `--log-file` and
/// `--summary-json` as well.
#[test]
fn reproduce_refuses_a_record_naming_an_output_option_and_writes_nothing() {
    let scratch = scratch(None);
    let output = audit(&scratch, &[], &["out:hello"]);
    assert_eq!(output.status.code(), Some(0), "{}", describe(&output));
    let outside = scratch.record.parent().unwrap();
    let log = outside.join("written.log");
    let summary = outside.join("written-summary.json");
    let precious = outside.join("precious.txt");
    std::fs::write(&precious, b"the reproducer's own file\n").unwrap();
    let refuse = |named: &[&str]| {
        let before = snapshot(&scratch.record);
        let refused = reproduce_with(&scratch, hermit_test::hermit_binary());
        assert_eq!(
            refused.status.code(),
            Some(HERMIT_POLICY_REFUSAL_EXIT),
            "{}",
            describe(&refused)
        );
        let stderr = text(&refused.stderr);
        for option in named {
            assert!(stderr.contains(option), "{option}: {stderr}");
        }
        assert!(!log.exists(), "{}", describe(&refused));
        assert!(!summary.exists(), "{}", describe(&refused));
        assert_eq!(
            std::fs::read(&precious).unwrap(),
            b"the reproducer's own file\n",
            "{}",
            describe(&refused)
        );
        assert_eq!(snapshot(&scratch.record), before);
    };
    edit_step(&scratch.record, |step| {
        step["inputs"]["global"]["log-ring"] = serde_json::json!("64K");
        step["inputs"]["global"]["log-ring-file"] =
            serde_json::json!(precious.display().to_string());
    });
    refuse(&["--log-ring-file"]);
    edit_step(&scratch.record, |step| {
        step["inputs"]["global"]["log-file"] = serde_json::json!(log.display().to_string());
        step["inputs"]["run"]["summary-json"] = serde_json::json!(summary.display().to_string());
    });
    refuse(&["--log-file", "--log-ring-file", "--summary-json"]);
}

/// An audited run whose stdout is a closed pipe keeps its record and exits
/// with the guest's status. The record is complete before hermit prints the
/// guest's streams, so a failure to print them (here EPIPE) is reported and
/// removes nothing.
#[test]
fn an_audited_run_keeps_its_record_when_its_output_cannot_be_printed() {
    let scratch = scratch(None);
    let args = [
        "run".to_owned(),
        format!("--image=oci-dir:{}", scratch.image.display()),
        "--cpu-profile=x86-64-v2".to_owned(),
        format!("--audit={}", scratch.record.display()),
        "--".to_owned(),
        "/bin/guest".to_owned(),
        "out:hello".to_owned(),
        "exit:3".to_owned(),
    ];
    let (output, ()) =
        hermit_test::hermit_output_with("hermit run --audit (closed stdout)", || {
            let mut command = Command::new(hermit_test::hermit_binary());
            command
                .args(&args)
                .env("XDG_CACHE_HOME", &scratch.cache)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            hermit_test::pin_canonical_epoch(&mut command);
            let mut child = command
                .spawn()
                .unwrap_or_else(|error| panic!("cannot start {command:?}: {error}"));
            // The read end closes before hermit prints anything.
            drop(child.stdout.take());
            (child.wait_with_output().unwrap(), ())
        });
    assert_eq!(output.status.code(), Some(3), "{}", describe(&output));
    let stderr = text(&output.stderr);
    assert!(
        stderr.contains("cannot print the guest's stdout"),
        "{stderr}"
    );
    for file in ["step.json", "listing.json", "execution.json"] {
        assert!(
            scratch.record.join(file).is_file(),
            "{file}: {}",
            describe(&output)
        );
    }
    let step_bytes = std::fs::read(scratch.record.join("step.json")).unwrap();
    assert!(
        stderr.contains(&format!("hermit: step {}  exit 3", sha256_hex(&step_bytes))),
        "{stderr}"
    );
}

/// Editing what runs while keeping the recorded result gives DIFFERENT and
/// the first difference, which shows the comparison is not vacuous: an
/// argument changes stdout at a byte offset, and so does the seed for a
/// guest that prints random bytes.
#[test]
fn an_edited_invocation_with_the_old_result_is_different() {
    let edited = scratch(None);
    let output = audit(&edited, &[], &["out:hello"]);
    assert_eq!(output.status.code(), Some(0), "{}", describe(&output));
    edit_step(&edited.record, |step| {
        step["command"]["args"] = serde_json::json!(["out:hellp"]);
    });
    let different = reproduce_with(&edited, hermit_test::hermit_binary());
    // EXIT-CLASS: hermit. reproduce's DIFFERENT verdict (HERMIT_VERIFICATION_DIVERGENCE_EXIT).
    assert_eq!(different.status.code(), Some(1), "{}", describe(&different));
    let stdout = text(&different.stdout);
    assert!(stdout.starts_with("DIFFERENT step "), "{stdout}");
    assert!(
        stdout.contains("first difference: stdout at byte 4"),
        "{stdout}"
    );
    assert!(
        text(&different.stderr).contains("HERMIT_REPRODUCE_DIFFERENT"),
        "{}",
        describe(&different)
    );

    let seeded = scratch(None);
    let output = audit(&seeded, &[], &["urandom:8"]);
    assert_eq!(output.status.code(), Some(0), "{}", describe(&output));
    edit_step(&seeded.record, |step| {
        step["inputs"]["run"]["seed"] = serde_json::json!(7);
    });
    let different = reproduce_with(&seeded, hermit_test::hermit_binary());
    // EXIT-CLASS: hermit. reproduce's DIFFERENT verdict (HERMIT_VERIFICATION_DIVERGENCE_EXIT).
    assert_eq!(different.status.code(), Some(1), "{}", describe(&different));
    assert!(
        text(&different.stdout).contains("first difference: stdout at byte"),
        "{}",
        describe(&different)
    );
}

/// The refusals that need no guest: each names what it refuses, exits 122,
/// and leaves no record directory.
#[test]
fn unauditable_options_and_stdin_are_refused_by_name() {
    let scratch = scratch(None);
    let output = audit(&scratch, &["--bind=/etc"], &["out:x"]);
    assert_eq!(
        output.status.code(),
        Some(HERMIT_POLICY_REFUSAL_EXIT),
        "{}",
        describe(&output)
    );
    assert!(
        text(&output.stderr).contains("--audit refuses --bind"),
        "{}",
        describe(&output)
    );
    assert!(!scratch.record.exists());

    // `--max-timeslice=disabled` names the timer setting, so that on a host
    // without an exact branch counter the run reaches the stdin check rather
    // than being refused for an input drawn from the host.
    let mut command = Command::new(hermit_test::hermit_binary());
    command
        .args([
            "run".to_owned(),
            format!("--image=oci-dir:{}", scratch.image.display()),
            "--cpu-profile=x86-64-v2".to_owned(),
            "--max-timeslice=disabled".to_owned(),
            format!("--audit={}", scratch.record.display()),
            "--".to_owned(),
            "/bin/guest".to_owned(),
        ])
        .env("XDG_CACHE_HOME", &scratch.cache)
        .stdin(Stdio::piped());
    let output = hermit_test::hermit_output("hermit audit test", &mut command);
    assert_eq!(
        output.status.code(),
        Some(HERMIT_POLICY_REFUSAL_EXIT),
        "{}",
        describe(&output)
    );
    assert!(
        text(&output.stderr).contains("a pipe"),
        "{}",
        describe(&output)
    );
    assert!(!scratch.record.exists());
}

/// `hermit bisect`, whose trials apply none of `--audit`, refuses it by name
/// before reading anything, as it refuses `--verify`.
#[test]
fn bisect_refuses_audit_by_name() {
    let scratch = scratch(None);
    let output = hermit(
        &scratch,
        hermit_test::hermit_binary(),
        &[
            "bisect".to_owned(),
            "--good=/nonexistent/good.json".to_owned(),
            "--bad=/nonexistent/bad.json".to_owned(),
            "--".to_owned(),
            format!("--audit={}", scratch.record.display()),
            format!("--image=oci-dir:{}", scratch.image.display()),
            "/bin/guest".to_owned(),
        ],
    );
    assert_eq!(
        output.status.code(),
        Some(HERMIT_POLICY_REFUSAL_EXIT),
        "{}",
        describe(&output)
    );
    assert!(
        text(&output.stderr).contains("--audit"),
        "{}",
        describe(&output)
    );
    assert!(!scratch.record.exists());
}

/// With neither `--epoch` nor `HERMIT_EPOCH`, an audited run's clock starts
/// at the documented default, which the record holds and the summary line
/// prints as the default.
#[test]
fn the_default_epoch_is_recorded_and_printed() {
    let scratch = scratch(None);
    let mut command = Command::new(hermit_test::hermit_binary());
    command
        .args([
            "run".to_owned(),
            format!("--image=oci-dir:{}", scratch.image.display()),
            "--cpu-profile=x86-64-v2".to_owned(),
            format!("--audit={}", scratch.record.display()),
            "--".to_owned(),
            "/bin/guest".to_owned(),
            "out:x".to_owned(),
        ])
        .env("XDG_CACHE_HOME", &scratch.cache)
        // Removed by the command itself, so the test helpers keep it removed.
        .env_remove("HERMIT_EPOCH")
        .stdin(Stdio::null());
    let output = hermit_test::hermit_output("hermit run --audit (default epoch)", &mut command);
    assert_eq!(output.status.code(), Some(0), "{}", describe(&output));
    let step = read_json(&scratch.record.join("step.json"));
    assert_eq!(step["inputs"]["run"]["epoch"], "2026-01-01T00:00:00Z");
    let stderr = text(&output.stderr);
    assert!(
        stderr.contains("epoch 2026-01-01T00:00:00Z (the --audit default)"),
        "{stderr}"
    );
}

/// The listing holds the access ACL a guest sets, so a rerun that loses it
/// is DIFFERENT, with the ACL as the first difference: the guest's output
/// is otherwise identical.
#[test]
fn an_acl_difference_makes_the_result_different() {
    const TEST: &str = "an_acl_difference_makes_the_result_different";
    let scratch = scratch(None);
    let output = audit(&scratch, &[], &["write:/outbox/a:kept", "acl:/outbox/a"]);
    assert_eq!(output.status.code(), Some(0), "{}", describe(&output));
    if text(&output.stderr).contains("acl-failed") {
        test_skip::record_test_skip(
            TEST,
            "this host's tmpfs refuses POSIX ACLs (setxattr system.posix_acl_access)",
        );
        return;
    }
    let listing = read_json(&scratch.record.join("listing.json"));
    let entry = listing["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["path"] == "/outbox/a")
        .unwrap();
    assert_eq!(
        entry["xattrs"][0][0], "system.posix_acl_access",
        "{listing}"
    );
    edit_step(&scratch.record, |step| {
        step["command"]["args"] = serde_json::json!(["write:/outbox/a:kept"]);
    });
    let different = reproduce_with(&scratch, hermit_test::hermit_binary());
    // EXIT-CLASS: hermit. reproduce's DIFFERENT verdict (HERMIT_VERIFICATION_DIVERGENCE_EXIT).
    assert_eq!(different.status.code(), Some(1), "{}", describe(&different));
    let stdout = text(&different.stdout);
    assert!(
        stdout.contains("first difference: /outbox/a: xattrs is"),
        "{stdout}"
    );
}

/// The listing holds the file capability a guest sets, so a rerun that loses
/// it is DIFFERENT, with the capability as the first difference.
#[test]
fn a_file_capability_difference_makes_the_result_different() {
    const TEST: &str = "a_file_capability_difference_makes_the_result_different";
    let scratch = scratch(None);
    let output = audit(&scratch, &[], &["write:/outbox/b:kept", "cap:/outbox/b"]);
    assert_eq!(output.status.code(), Some(0), "{}", describe(&output));
    if text(&output.stderr).contains("cap-failed") {
        test_skip::record_test_skip(
            TEST,
            "this host refuses file capabilities on the guest's tmpfs (setxattr \
             security.capability)",
        );
        return;
    }
    let listing = read_json(&scratch.record.join("listing.json"));
    let entry = listing["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["path"] == "/outbox/b")
        .unwrap();
    assert_eq!(entry["xattrs"][0][0], "security.capability", "{listing}");
    edit_step(&scratch.record, |step| {
        step["command"]["args"] = serde_json::json!(["write:/outbox/b:kept"]);
    });
    let different = reproduce_with(&scratch, hermit_test::hermit_binary());
    // EXIT-CLASS: hermit. reproduce's DIFFERENT verdict (HERMIT_VERIFICATION_DIVERGENCE_EXIT).
    assert_eq!(different.status.code(), Some(1), "{}", describe(&different));
    let stdout = text(&different.stdout);
    assert!(
        stdout.contains("first difference: /outbox/b: xattrs is"),
        "{stdout}"
    );
}

/// A changed image is refused before any rerun, naming the image and both
/// identities, never reported as DIFFERENT; `--image` naming the recorded
/// content reproduces.
#[test]
fn a_changed_image_is_refused_before_any_rerun() {
    let scratch = scratch(None);
    let output = audit(&scratch, &[], &["out:x"]);
    assert_eq!(output.status.code(), Some(0), "{}", describe(&output));
    // Keep the recorded image elsewhere, then change the one at its path.
    let kept = scratch.image.with_file_name("image-as-recorded");
    write_image(&kept, None);
    std::fs::remove_dir_all(&scratch.image).unwrap();
    write_image(&scratch.image, Some(&[]));
    let refused = reproduce_with(&scratch, hermit_test::hermit_binary());
    assert_eq!(
        refused.status.code(),
        Some(HERMIT_POLICY_REFUSAL_EXIT),
        "{}",
        describe(&refused)
    );
    let stderr = text(&refused.stderr);
    assert!(
        stderr.contains("the image at oci-dir:") && stderr.contains("changed"),
        "{stderr}"
    );
    assert!(!stderr.contains("HERMIT_REPRODUCE_DIFFERENT"), "{stderr}");
    assert!(!scratch.record.join("reproductions/1").exists());
    // The same content found elsewhere reproduces.
    let reproduced = hermit(
        &scratch,
        hermit_test::hermit_binary(),
        &[
            "reproduce".to_owned(),
            scratch.record.display().to_string(),
            format!("--image=oci-dir:{}", kept.display()),
        ],
    );
    assert_eq!(
        reproduced.status.code(),
        Some(0),
        "{}",
        describe(&reproduced)
    );
    assert!(text(&reproduced.stdout).starts_with("REPRODUCED step "));
}

/// An image swapped between `hermit reproduce`'s check and its rerun is
/// refused by the rerun, naming both identities, before the image is
/// materialized or the guest starts, and no record is written. The rerun is
/// launched as `hermit reproduce` launches it, expecting the recorded image
/// (`--audit-expect-image`), while the checked locator now holds other
/// content: the state after such a swap.
#[test]
fn an_image_swapped_after_the_check_is_refused_by_the_rerun() {
    let scratch = scratch(None);
    let recorded = audit(&scratch, &[], &["out:x"]);
    assert_eq!(recorded.status.code(), Some(0), "{}", describe(&recorded));
    let image = read_json(&scratch.record.join("step.json"))["image"].clone();
    let expected = image["identity"].as_str().unwrap().to_owned();
    // The swap: the locator the check approved now holds other content.
    std::fs::remove_dir_all(&scratch.image).unwrap();
    write_image(&scratch.image, Some(&[]));
    let rerun = scratch.record.with_file_name("rerun");
    let output = hermit(
        &scratch,
        hermit_test::hermit_binary(),
        &[
            "run".to_owned(),
            format!("--image=oci-dir:{}", scratch.image.display()),
            "--cpu-profile=x86-64-v2".to_owned(),
            format!("--audit={}", rerun.display()),
            format!("--audit-expect-image={image}"),
            "--".to_owned(),
            "/bin/guest".to_owned(),
            "out:the-swapped-guest-ran".to_owned(),
        ],
    );
    assert_eq!(
        output.status.code(),
        Some(HERMIT_POLICY_REFUSAL_EXIT),
        "{}",
        describe(&output)
    );
    let stderr = text(&output.stderr);
    assert!(
        stderr.contains("the image at oci-dir:")
            && stderr.contains(&format!(
                "this rerun expects oci-dir manifest sha256 {expected}, the content"
            ))
            && stderr.contains("the image changed after that check"),
        "{stderr}"
    );
    let found = stderr
        .split(" is oci-dir manifest sha256 ")
        .nth(1)
        .and_then(|rest| rest.split(',').next())
        .unwrap_or_else(|| panic!("the refusal names no found identity: {stderr}"));
    assert_ne!(found, expected, "{stderr}");
    assert!(
        !text(&output.stdout).contains("the-swapped-guest-ran"),
        "the guest ran: {}",
        describe(&output)
    );
    assert!(
        !rerun.exists(),
        "the refused rerun left {}",
        rerun.display()
    );
}

/// An image whose `Entrypoint` wraps the command. The guest runs the
/// Entrypoint and then the command, each exactly once; the record holds the
/// command as given; and `hermit reproduce` reruns that same argument
/// vector (the Entrypoint applied once more, not twice) and reports
/// REPRODUCED.
#[test]
fn an_entrypoint_image_reproduces_its_exact_command() {
    let dir = tempfile::TempDir::new().unwrap();
    let scratch = Scratch {
        cache: dir.path().join("cache"),
        image: dir.path().join("image"),
        record: dir.path().join("record"),
        _dir: dir,
    };
    write_image_with_config(
        &scratch.image,
        None,
        serde_json::json!({"Env": ["PATH=/bin"], "Entrypoint": ["/bin/guest", "out:[entrypoint]"]}),
    );
    let output = hermit(
        &scratch,
        hermit_test::hermit_binary(),
        &[
            "run".to_owned(),
            format!("--image=oci-dir:{}", scratch.image.display()),
            "--cpu-profile=x86-64-v2".to_owned(),
            format!("--audit={}", scratch.record.display()),
            "--".to_owned(),
            "out:[program]".to_owned(),
            "out:[argument]".to_owned(),
        ],
    );
    assert_eq!(output.status.code(), Some(0), "{}", describe(&output));
    let argv = "[entrypoint][program][argument]";
    assert_eq!(text(&output.stdout), argv);
    let step = read_json(&scratch.record.join("step.json"));
    assert_eq!(step["command"]["program"], "out:[program]", "{step}");
    assert_eq!(
        step["command"]["args"],
        serde_json::json!(["out:[argument]"]),
        "{step}"
    );

    let reproduced = reproduce_with(&scratch, hermit_test::hermit_binary());
    assert_eq!(
        reproduced.status.code(),
        Some(0),
        "{}",
        describe(&reproduced)
    );
    assert!(
        text(&reproduced.stdout).starts_with("REPRODUCED step "),
        "{}",
        describe(&reproduced)
    );
    let rerun = read_json(&scratch.record.join("reproductions/1/step.json"));
    assert_eq!(
        rerun["result"]["stdout"]["sha256"],
        sha256_hex(argv.as_bytes())
    );
    assert_eq!(rerun["command"], step["command"]);
}

/// An audited run leaves the image's cached trees as they were, never
/// creates a missing `--mount` target in them, and the plain tree never
/// gains `/outbox`.
#[test]
fn an_audited_run_leaves_the_cached_trees_untouched() {
    let scratch = scratch(None);
    let plain = hermit(
        &scratch,
        hermit_test::hermit_binary(),
        &[
            "run".to_owned(),
            format!("--image=oci-dir:{}", scratch.image.display()),
            "--cpu-profile=x86-64-v2".to_owned(),
            "--strict".to_owned(),
            "--".to_owned(),
            "/bin/guest".to_owned(),
        ],
    );
    assert_eq!(plain.status.code(), Some(0), "{}", describe(&plain));
    let first = audit(&scratch, &[], &["write:/outbox/a:kept"]);
    assert_eq!(first.status.code(), Some(0), "{}", describe(&first));
    let trees = || -> BTreeMap<String, BTreeMap<String, String>> {
        let base = scratch.cache.join("hermit/oci-rootfs-local");
        std::fs::read_dir(&base)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.join("rootfs").is_dir())
            .map(|path| {
                (
                    path.file_name().unwrap().to_string_lossy().into_owned(),
                    snapshot(&path.join("rootfs")),
                )
            })
            .collect()
    };
    let before = trees();
    assert_eq!(before.len(), 2, "a plain and an audited tree: {before:#?}");
    let with_outbox: Vec<bool> = before
        .values()
        .map(|tree| tree.contains_key("outbox"))
        .collect();
    assert_eq!(
        with_outbox.iter().filter(|has| **has).count(),
        1,
        "{before:#?}"
    );

    let record_two = scratch.record.with_file_name("record-two");
    let mut args = vec![
        "run".to_owned(),
        format!("--image=oci-dir:{}", scratch.image.display()),
        "--cpu-profile=x86-64-v2".to_owned(),
        format!("--audit={}", record_two.display()),
        "--mount=type=tmpfs,target=/tmp/scratch".to_owned(),
        "--mount=type=tmpfs,target=/srv".to_owned(),
        "--".to_owned(),
        "/bin/guest".to_owned(),
    ];
    args.extend([
        "write:/srv/x:y".to_owned(),
        "write:/tmp/scratch/z:w".to_owned(),
    ]);
    let second = hermit(&scratch, hermit_test::hermit_binary(), &args);
    assert_eq!(second.status.code(), Some(0), "{}", describe(&second));
    assert_eq!(trees(), before);
    let listing = read_json(&record_two.join("listing.json"));
    let listed: Vec<&str> = listing["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["path"].as_str().unwrap())
        .collect();
    assert!(
        listed.contains(&"/srv/x") && listed.contains(&"/tmp/scratch/z"),
        "{listing}"
    );

    let record_three = scratch.record.with_file_name("record-three");
    let missing = hermit(
        &scratch,
        hermit_test::hermit_binary(),
        &[
            "run".to_owned(),
            format!("--image=oci-dir:{}", scratch.image.display()),
            "--cpu-profile=x86-64-v2".to_owned(),
            format!("--audit={}", record_three.display()),
            "--mount=type=tmpfs,target=/data".to_owned(),
            "--".to_owned(),
            "/bin/guest".to_owned(),
        ],
    );
    assert_eq!(
        missing.status.code(),
        Some(HERMIT_POLICY_REFUSAL_EXIT),
        "{}",
        describe(&missing)
    );
    assert!(
        text(&missing.stderr).contains("/data"),
        "{}",
        describe(&missing)
    );
    assert_eq!(trees(), before);
    assert!(!record_three.exists());
}

/// An image whose own `/outbox` holds files is refused: the run could not
/// give the guest an empty one.
#[test]
fn an_image_with_files_in_its_outbox_is_refused() {
    let scratch = scratch(Some(&[("shipped", b"by the image")]));
    let output = audit(&scratch, &[], &["out:x"]);
    assert_eq!(
        output.status.code(),
        Some(HERMIT_POLICY_REFUSAL_EXIT),
        "{}",
        describe(&output)
    );
    assert!(
        text(&output.stderr).contains("a directory with files in it"),
        "{}",
        describe(&output)
    );
    assert!(!scratch.record.join("step.json").exists());
}

/// A hermit whose executable differs from the recorded one is refused
/// before any rerun, naming both digests.
#[test]
fn reproduce_with_another_hermit_is_refused_before_any_rerun() {
    let scratch = scratch(None);
    let output = audit(&scratch, &[], &["out:x"]);
    assert_eq!(output.status.code(), Some(0), "{}", describe(&output));
    let other = scratch.record.with_file_name("other-hermit");
    // The altered copy is made by a child process, which exits before the
    // copy is executed. This process never holds a descriptor open for
    // writing to it, so no sibling test's fork can inherit one and make the
    // exec below fail with ETXTBSY (a fork's child keeps its parent's
    // descriptors until its own exec).
    let made = Command::new("sh")
        .args(["-c", r#"cp "$1" "$2" && printf '\000' >> "$2""#, "sh"])
        .arg(hermit_test::hermit_binary())
        .arg(&other)
        .status()
        .unwrap();
    assert!(made.success(), "making the altered copy failed: {made}");
    assert_eq!(
        std::fs::metadata(&other).unwrap().len(),
        std::fs::metadata(hermit_test::hermit_binary())
            .unwrap()
            .len()
            + 1,
        "the altered copy is the hermit binary plus one byte"
    );
    let refused = reproduce_with(&scratch, &other);
    assert_eq!(
        refused.status.code(),
        Some(HERMIT_POLICY_REFUSAL_EXIT),
        "{}",
        describe(&refused)
    );
    let stderr = text(&refused.stderr);
    assert!(stderr.contains("SHA-256"), "{stderr}");
    assert!(!scratch.record.join("reproductions/1").exists());
}

/// The audited command passes at L2 (ptrace backend, default log level, no
/// relaxations): `--audit` with `--verify --verify-strict` runs the T1 guest
/// command, `exit:3` included (`--verify-allow=failure`), twice on the
/// audited image tree with its `/outbox`, and gives canonical bitwise parity
/// over a nonempty INFO log. It writes no record.
#[test]
fn the_audited_command_passes_at_l2() {
    let scratch = scratch(None);
    let report = scratch.record.with_file_name("verify.json");
    let mut args = vec![
        "run".to_owned(),
        format!("--image=oci-dir:{}", scratch.image.display()),
        "--cpu-profile=x86-64-v2".to_owned(),
        format!("--audit={}", scratch.record.display()),
        "--verify".to_owned(),
        "--verify-strict".to_owned(),
        "--verify-allow=failure".to_owned(),
        format!("--verify-json={}", report.display()),
        "--".to_owned(),
        "/bin/guest".to_owned(),
    ];
    args.extend(T1_OPS.iter().map(|op| op.to_string()));
    let output = hermit(&scratch, hermit_test::hermit_binary(), &args);
    assert_eq!(output.status.code(), Some(3), "{}", describe(&output));
    assert!(
        text(&output.stderr).contains("writes no record"),
        "{}",
        describe(&output)
    );
    assert!(
        !scratch.record.exists(),
        "--audit with --verify wrote a record"
    );
    // The pair ran on the audited tree: the only tree in this test's cache,
    // and it has the audit mount point.
    let base = scratch.cache.join("hermit/oci-rootfs-local");
    let trees: Vec<PathBuf> = std::fs::read_dir(&base)
        .unwrap()
        .map(|entry| entry.unwrap().path().join("rootfs"))
        .filter(|rootfs| rootfs.is_dir())
        .collect();
    assert_eq!(trees.len(), 1, "{trees:?}");
    assert!(trees[0].join("outbox").is_dir(), "{trees:?}");
    let report = read_json(&report);
    let compared = |side: &str| report["compared_log_messages"][side].as_u64().unwrap_or(0);
    assert!(
        report["verdict"] == "matched"
            && report["bitwise_parity"] == true
            && report["comparison"]["strictness"] == "canonical"
            && compared("left") > 0
            && compared("left") == compared("right"),
        "not canonical bitwise parity over a nonempty log: {report}"
    );
}

/// `--audit` with `--verify` leaves the record directory exactly as it
/// was, here one that holds an earlier record.
#[test]
fn audit_with_verify_leaves_the_record_directory_unchanged() {
    let scratch = scratch(None);
    let output = audit(&scratch, &[], &["write:/outbox/a:kept", "out:x"]);
    assert_eq!(output.status.code(), Some(0), "{}", describe(&output));
    let before = snapshot(&scratch.record);
    let verified = audit(&scratch, &["--verify"], &["write:/outbox/a:kept", "out:x"]);
    assert_eq!(verified.status.code(), Some(0), "{}", describe(&verified));
    assert!(
        text(&verified.stderr).contains("writes no record"),
        "{}",
        describe(&verified)
    );
    assert_eq!(snapshot(&scratch.record), before);
}

/// Every entry of a tree, with its kind, mode and content digest.
fn snapshot(root: &Path) -> BTreeMap<String, String> {
    fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<String, String>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            let relative = path
                .strip_prefix(root)
                .unwrap()
                .to_string_lossy()
                .into_owned();
            let meta = std::fs::symlink_metadata(&path).unwrap();
            let description = if meta.file_type().is_symlink() {
                format!("symlink->{}", std::fs::read_link(&path).unwrap().display())
            } else if meta.is_dir() {
                format!("dir {:o}", meta.mode() & 0o7777)
            } else {
                format!(
                    "file {:o} {}",
                    meta.mode() & 0o7777,
                    sha256_hex(&std::fs::read(&path).unwrap_or_default())
                )
            };
            out.insert(relative, description);
            if meta.is_dir() && !meta.file_type().is_symlink() {
                walk(root, &path, out);
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(root, root, &mut out);
    out
}
