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
//! from /dev/urandom, printed in hex) and `exit:N`. Each test has its own
//! `XDG_CACHE_HOME`, so no test sees another's image trees.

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
        } else if (has_prefix(a, "exit:")) {
            status = parse(a + 5);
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
/// files in it.
fn write_image(root: &Path, outbox: Option<&[(&str, &[u8])]>) {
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
        "config": {"Env": ["PATH=/bin"], "Cmd": ["/bin/guest"]},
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

    let mut command = Command::new(hermit_test::hermit_binary());
    command
        .args([
            "run".to_owned(),
            format!("--image=oci-dir:{}", scratch.image.display()),
            "--cpu-profile=x86-64-v2".to_owned(),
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
        let base = scratch.cache.join("hermit/oci-rootfs");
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

/// The audited command, run without `--audit`, passes at L2 (ptrace
/// backend, default log level, no relaxations): canonical bitwise parity
/// over a nonempty INFO log. The image tree has no `/outbox`, so this run
/// mounts one; its own cache keeps that from reaching any other test.
#[test]
fn the_audited_command_passes_at_l2() {
    let scratch = scratch(None);
    let report = scratch.record.with_file_name("verify.json");
    let mut args = vec![
        "run".to_owned(),
        format!("--image=oci-dir:{}", scratch.image.display()),
        "--cpu-profile=x86-64-v2".to_owned(),
        "--strict".to_owned(),
        "--verify".to_owned(),
        "--verify-strict".to_owned(),
        format!("--verify-json={}", report.display()),
        "--mount=type=tmpfs,target=/outbox".to_owned(),
        "--".to_owned(),
        "/bin/guest".to_owned(),
    ];
    args.extend(
        T1_OPS
            .iter()
            .filter(|op| !op.starts_with("exit:"))
            .map(|op| op.to_string()),
    );
    let output = hermit(&scratch, hermit_test::hermit_binary(), &args);
    assert_eq!(output.status.code(), Some(0), "{}", describe(&output));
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
