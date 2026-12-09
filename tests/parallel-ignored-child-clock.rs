#!/usr/bin/env -S rust-script --force
//! Copyright (c) Meta Platforms, Inc. and affiliates.
//! All rights reserved. Licensed under the BSD-style license in LICENSE.
//!
//! A1 regression: default SIGCHLD during logical-frontier computation.
//! Run inside the official bounded harness; it owns cgroup cleanup and budgets.
//! Required: --repo REPO --hermit CLI --cc CC --output NEW_DIR --guest-bin NEW_BIN.
//! Optional: --pairs-per-width N (default 3, must be positive).
//! No retries or overwrite. Full literal/cross-width parity and perturbed-copy
//! REDs are mandatory. Each retained file is capped at 64 MiB. No timing claim.
//!
//! ```cargo
//! [dependencies]
//! anyhow = "1"
//! clap = { version = "4", features = ["derive"] }
//! serde_json = "1"
//! sha2 = "0.10"
//! libc = "0.2"
//! ```
#[allow(dead_code)]
#[path = "../detcore-model/src/canonical_test_epoch.rs"]
mod canonical_test_epoch;
#[path = "../scripts/lib/rust_script_prelude.rs"]
mod rust_script_prelude;

use std::collections::BTreeMap;
use std::fs;
use std::fs::File;
use std::io::Read;
use std::io::Write;
use std::num::NonZeroUsize;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::process::Stdio;

use anyhow::Context;
use anyhow::Result;
use anyhow::ensure;
use clap::Parser;
use serde_json::Value;
use serde_json::json;
use sha2::Digest;
use sha2::Sha256;

const CAP: u64 = 64 * 1024 * 1024;
const LOG: &str = "info,detcore::scheduler::parallel_runtime=debug,reverie_ptrace::timer=debug";
const FINAL_FIELDS: &str =
    "dettid mm_creator mm_generation absolute_ns user_cpu_ns system_cpu_ns rcbs inherited_ns";
const CFLAGS: &str = "-std=gnu11 -O2 -g0 -Wall -Wextra -Werror -static -nostdlib -no-pie -fno-pie -ffreestanding -fno-builtin -fno-stack-protector -mno-red-zone -fno-asynchronous-unwind-tables -fno-unwind-tables -Wl,--build-id=none -Wl,-e,_start";
const RUN_FLAGS: &str = "--log=info run --strict --base-env=minimal --env=LC_ALL=C --env=TZ=UTC --panic-on-rcb-overshoot --experimental-parallel-policy=logical-frontiers --max-timeslice=1000000 --verify --verify-strict --keep-logs";

#[derive(Parser)]
#[command(about = "A1 strict parity and mandatory perturbed-copy REDs; run in a bounded harness")]
struct Test {
    #[arg(long)]
    repo: PathBuf,
    #[arg(long)]
    hermit: PathBuf,
    #[arg(long)]
    cc: PathBuf,
    #[arg(long = "output")]
    out: PathBuf,
    #[arg(long = "guest-bin")]
    guest: PathBuf,
    #[arg(long = "pairs-per-width", default_value = "3")]
    pairs: NonZeroUsize,
}

fn put(path: &Path, bytes: &[u8]) -> Result<()> {
    File::options()
        .write(true)
        .create_new(true)
        .open(path)?
        .write_all(bytes)?;
    Ok(())
}
fn save(path: &Path, value: Value) -> Result<()> {
    put(path, &serde_json::to_vec_pretty(&value)?)
}
fn read(path: &Path) -> Result<Value> {
    Ok(serde_json::from_slice(&fs::read(path)?)?)
}
fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}
fn hash(path: &Path) -> Result<String> {
    let (mut file, mut sha, mut buf) = (File::open(path)?, Sha256::new(), [0; 65536]);
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            return Ok(format!("{:x}", sha.finalize()));
        }
        sha.update(&buf[..n]);
    }
}
fn fields(actual: &Value, expected: Value) -> Result<()> {
    for (key, value) in expected.as_object().context("expected object")? {
        ensure!(
            actual.get(key) == Some(value),
            "field {key}: {:?}, expected {value}",
            actual.get(key)
        );
    }
    Ok(())
}
fn number(value: &Value, path: &str) -> Result<u64> {
    value
        .pointer(path)
        .and_then(Value::as_u64)
        .with_context(|| format!("missing integer {path}"))
}

fn paths(dir: &Path) -> Result<Vec<PathBuf>> {
    fs::read_dir(dir)?.map(|entry| Ok(entry?.path())).collect()
}

fn limit_files() -> Result<()> {
    let mut limit = libc::rlimit {
        rlim_cur: CAP,
        rlim_max: CAP,
    };
    // SAFETY: normal process context and valid stack storage. The hard limit is
    // inherited by every command; outer cgroup limits/cleanup remain separate.
    unsafe {
        ensure!(
            libc::setrlimit(libc::RLIMIT_FSIZE, &limit) == 0,
            "setrlimit: {}",
            std::io::Error::last_os_error()
        );
        ensure!(
            libc::getrlimit(libc::RLIMIT_FSIZE, &mut limit) == 0,
            "getrlimit: {}",
            std::io::Error::last_os_error()
        );
    }
    ensure!(
        limit.rlim_cur == CAP && limit.rlim_max == CAP,
        "RLIMIT_FSIZE readback"
    );
    Ok(())
}

impl Test {
    fn command(&self, name: &str, exe: &Path, args: Vec<String>, expected: i32) -> Result<PathBuf> {
        let cell = self.out.join(name);
        fs::create_dir(&cell)?;
        for part in ["tmp", "logs", "state"] {
            fs::create_dir(cell.join(part))?;
        }
        let mut env = BTreeMap::from([
            ("PATH", "/usr/bin:/bin".to_owned()),
            ("LC_ALL", "C".into()),
            ("TZ", "UTC".into()),
            ("RUST_LOG", LOG.into()),
        ]);
        for key in ["TMPDIR", "HERMIT_VERIFY_TMPDIR", "FB_PAR_UNPACK_BASEDIR"] {
            env.insert(key, cell.join("tmp").display().to_string());
        }
        env.insert("XDG_STATE_HOME", cell.join("state").display().to_string());
        save(
            &cell.join("command.json"),
            json!({"program":exe,"args":args,"cwd":self.repo,"env_clear":true,"env":env,"expected_exit":expected,"RLIMIT_FSIZE_soft_and_hard":CAP}),
        )?;
        let mut command = Command::new(exe);
        command
            .args(args)
            .current_dir(&self.repo)
            .env_clear()
            .envs(env)
            .stdin(Stdio::null())
            .stdout(File::create(cell.join("stdout"))?)
            .stderr(File::create(cell.join("stderr"))?);
        let outcome = command.status();
        put(&cell.join("exit.txt"), format!("{outcome:?}\n").as_bytes())?;
        ensure!(
            outcome?.code() == Some(expected),
            "{name}: unexpected exit; see exit.txt"
        );
        Ok(cell)
    }

    fn compare(&self, name: &str, a: &Path, b: &Path, count: u64, matched: bool) -> Result<()> {
        let report = self.out.join(name).join("comparison.json");
        let args = vec![
            "log-diff".into(),
            "--canonical-info".into(),
            "--record-envelope=all-records-v1".into(),
            "--json".into(),
            report.display().to_string(),
            a.display().to_string(),
            b.display().to_string(),
        ];
        self.command(name, &self.hermit, args, if matched { 0 } else { 1 })?;
        let v = read(&report)?;
        fields(
            &v,
            json!({"schema":2,"verdict":if matched {"matched"} else {"diverged"},"selected_messages":{"left":count,"right":count},"comparison":{
            "stream":"info","record_envelope":"all_records_v1","unsafe_strip_lines":false,"canonicalize_host_addresses":true,"require_structured_events":false,"ignored_line_substrings":[],"skip_commit":false,"skip_detlog":false,"included_detlog_kinds":["syscall","syscall_result","other"],"git_diff":false}}),
        )?;
        ensure!(count > 0, "nonzero INFO comparison");
        fields(&v["records"], json!({"withheld_incomplete_tail":false}))?;
        ensure!(
            v["refusal"].is_null() && v["follow_stopped_because"].is_null(),
            "comparison refused/stopped"
        );
        if matched {
            ensure!(
                number(&v, "/matched_prefix_records")? == count,
                "incomplete INFO match"
            );
        } else {
            ensure!(
                number(&v, "/first_divergent_record")? > 0
                    && number(&v, "/matched_prefix_records")? < count,
                "RED location"
            );
            for side in ["left", "right"] {
                ensure!(
                    v[format!("first_divergent_{side}_message")]
                        .as_str()
                        .is_some_and(|s| s.contains("FINAL_CLOCK ")),
                    "RED must identify final clock"
                );
            }
        }
        Ok(())
    }
}

fn literal(v: &Value, stdout: &[u8]) -> Result<(u64, u64)> {
    fields(
        v,
        json!({"verified":true,"bitwise_parity":true,"verdict":"matched","guest_exit_code":0,"guest_signal":null,"infrastructure_error":null,"no_result_reason":null,"startup_unmonitored":false,"comparison":{
        "strictness":"canonical","display_name":"BitwiseInfoV1","compare_logs":true,"compare_io_buffers":true,"log_scope":"info","record_envelope":"all_records_v1","virtualize_time":true,"strip_lines":false,"canonicalize_addresses":true,"full_trace":true,"exact_remainder":true,"stripped_prefixes":["real-wall-clock-prefix/v1"],"canonicalizations":["host-address-to-first-appearance-ordinal/v1"],"ignore_lines":false,"skip_commit":false,"skip_detlog":false}}),
    )?;
    fields(&v["exact_branch_counter"], json!({"present":true}))?;
    let count = number(v, "/compared_log_messages/left")?;
    ensure!(
        count > 0 && count == number(v, "/compared_log_messages/right")?,
        "nonzero full INFO counts"
    );
    let output = json!({"exit_code":0,"signal":null,"stdout_sha256":digest(stdout),"stdout_bytes":stdout.len(),"stderr_sha256":digest(b""),"stderr_bytes":0});
    fields(
        &v["compared_outputs"],
        json!({"left":output,"right":output}),
    )?;
    for leg in ["run1", "run2"] {
        fields(&v["runtime"][leg]["dispatch"], json!({"backend":"ptrace"}))?;
        fields(
            &v["runtime"][leg]["dispatch"]["counters"],
            json!({"refusals":0}),
        )?;
    }
    let elapsed = number(v, "/runtime/run1/virtual_nanoseconds")?;
    ensure!(
        elapsed == number(v, "/runtime/run2/virtual_nanoseconds")?,
        "global time within pair"
    );
    Ok((count, elapsed))
}

fn clocks(stdout: &[u8]) -> Result<Vec<u64>> {
    let text = std::str::from_utf8(stdout)?;
    let rows: Vec<_> = text.lines().collect();
    ensure!(
        text.ends_with('\n') && rows.len() == 5,
        "complete four samples and joined row"
    );
    let mut checksum = 0x1020_3040_5060_7080_u64;
    let mut clocks = Vec::new();
    for (i, row) in rows.iter().enumerate() {
        let prefix = if let Some(n) = [10_000_000_u64, 101, 1009, 17].get(i) {
            let p = n / 2;
            checksum = checksum.wrapping_add(8 * p * p + 13 * p + (n & 1) * (10 * p + 11));
            format!("a1 parent sample={i} iterations={n} checksum={checksum:016x}")
        } else {
            format!("a1 parent joined child_status=0 checksum={checksum:016x}")
        };
        let (actual, rest) = row.split_once(" mono_ns=").context("clock output schema")?;
        ensure!(actual == prefix, "native checksum/sample/reap oracle");
        let (mono, real) = rest.split_once(" real_ns=").context("clock pair")?;
        let (mono, real): (u64, u64) = (mono.parse()?, real.parse()?);
        ensure!(
            mono > 0
                && real > 0
                && (i == 0 || (mono > clocks[2 * i - 2] && real > clocks[2 * i - 1])),
            "clock did not advance"
        );
        clocks.extend([mono, real]);
    }
    Ok(clocks)
}

fn owners(log: &str) -> Result<Vec<String>> {
    let mut owners = BTreeMap::new();
    for row in log
        .lines()
        .filter_map(|s| s.split_once("FINAL_CLOCK ").map(|(_, r)| r))
    {
        let words: Vec<_> = row.split_whitespace().collect();
        ensure!(words.len() == 8, "complete owner fields");
        for (word, key) in words.iter().zip(FINAL_FIELDS.split_whitespace()) {
            let (name, value) = word.split_once('=').context("owner field")?;
            ensure!(name == key && value.parse::<u64>().is_ok(), "owner column");
        }
        ensure!(
            owners
                .insert(words[..3].join(" "), row.to_owned())
                .is_none(),
            "duplicate owner"
        );
    }
    ensure!(owners.len() == 2, "complete parent/child owners");
    Ok(owners.into_values().collect())
}

fn same(a: &Value, b: &Value) -> Result<()> {
    ensure!(a["stdout"] == b["stdout"], "complete guest stdout differs");
    fields(a, b.clone()) // Exact ten clocks, all owner fields, global time and INFO count.
}

fn plus_one(text: &str, field: &str) -> Result<String> {
    let start = text.find(field).context("RED field absent")? + field.len();
    let end = start + text[start..].bytes().take_while(u8::is_ascii_digit).count();
    let value: u64 = text[start..end].parse()?;
    let mut copy = text.to_owned();
    copy.replace_range(
        start..end,
        &value.checked_add(1).context("RED overflow")?.to_string(),
    );
    Ok(copy)
}
fn reds(test: &Test, golden: &Value, golden_log: &Path) -> Result<()> {
    let dir = test.out.join("negative-controls");
    fs::create_dir(&dir)?;
    let log = fs::read_to_string(golden_log)?;
    let unchanged = dir.join("unchanged.log");
    put(&unchanged, log.as_bytes())?;
    let info = number(golden, "/INFO")?;
    test.compare("red-positive", golden_log, &unchanged, info, true)?;
    same(golden, golden)?;
    let start = log.find("FINAL_CLOCK ").context("no final owner")?;
    let changed = format!(
        "{}{}",
        &log[..start],
        plus_one(&log[start..], "absolute_ns=")?
    );
    let red = dir.join("final-clock-plus-one.log");
    put(&red, changed.as_bytes())?;
    test.compare("red-final-clock", golden_log, &red, info, false)?;
    let mut owner = golden.clone();
    owner["owners"] = json!(owners(&changed)?);
    let mut output = golden.clone();
    let changed_stdout = plus_one(golden["stdout"].as_str().context("stdout")?, "mono_ns=")?;
    output["clocks"] = json!(clocks(changed_stdout.as_bytes())?);
    output["stdout"] = json!(changed_stdout);
    put(&dir.join("stdout-plus-one"), changed_stdout.as_bytes())?;
    for (copy, reason) in [
        (&owner, "field owners:"),
        (&output, "complete guest stdout differs"),
    ] {
        let error = same(golden, copy)
            .err()
            .context("perturbed copy accepted")?;
        ensure!(
            error.to_string().starts_with(reason),
            "wrong RED reason: {error}"
        );
    }
    save(
        &dir.join("RESULT.json"),
        json!({"status":"PASS","positive":"matched","production_plus_one":"diverged","owner_and_stdout":"rejected by unchanged observation checks"}),
    )
}

fn run(test: &Test, owned_output: &mut bool) -> Result<()> {
    ensure!(
        !test.out.exists() && !test.guest.exists(),
        "refusing overwrite/retry"
    );
    limit_files()?; // Abort before output creation/any command if apply or readback fails.
    fs::create_dir(&test.out)?;
    *owned_output = true;
    fs::create_dir_all(test.guest.parent().context("guest parent")?)?;
    let source = test.repo.join("tests/c/parallel_ignored_child_clock.c");
    let runner = test.repo.join("tests/parallel-ignored-child-clock.rs");
    let inputs = [&source, &runner, &test.cc, &test.hermit];
    let before = inputs
        .iter()
        .map(|p| Ok((p.display().to_string(), hash(p)?)))
        .collect::<Result<BTreeMap<_, _>>>()?;
    save(
        &test.out.join("binding.json"),
        json!({"sha256":before,"pairs_per_width":test.pairs.get(),"widths":[1,2],"quantum_ns":1000000,"epoch":crate::canonical_test_epoch!(),"bounded_caller_owns_load_box_and_cleanup":true}),
    )?;
    let mut args: Vec<String> = CFLAGS.split_whitespace().map(str::to_owned).collect();
    args.extend([
        source.display().to_string(),
        "-o".into(),
        test.guest.display().to_string(),
    ]);
    test.command("compile", &test.cc, args, 0)?;
    let guest_hash = hash(&test.guest)?;
    save(
        &test.out.join("guest.json"),
        json!({"path":test.guest,"sha256":guest_hash}),
    )?;
    let native = test.command("native", &test.guest, vec!["run".into()], 0)?;
    clocks(&fs::read(native.join("stdout"))?)?;
    ensure!(fs::read(native.join("stderr"))?.is_empty(), "native stderr");
    let mut golden: Option<(Value, PathBuf)> = None;
    for (repeat, width) in (1..=test.pairs.get()).flat_map(|r| [(r, 1), (r, 2)]) {
        let name = format!("verify-r{repeat}-w{width}");
        let cell = test.out.join(&name);
        let mut args: Vec<String> = RUN_FLAGS.split_whitespace().map(str::to_owned).collect();
        args.extend([
            format!("--epoch={}", crate::canonical_test_epoch!()),
            format!("--experimental-parallel-processes={width}"),
            format!("--verify-json={}", cell.join("verify.json").display()),
            format!("--summary-json={}", cell.join("summary.json").display()),
            format!("--verify-log-dir={}", cell.join("logs").display()),
            "--".into(),
            test.guest.display().to_string(),
            "run".into(),
        ]);
        test.command(&name, &test.hermit, args, 0)?;
        let stdout = fs::read(cell.join("stdout"))?;
        let (info, elapsed) = literal(&read(&cell.join("verify.json"))?, &stdout)?;
        let summary = read(&cell.join("summary.json"))?;
        fields(
            &summary,
            json!({"skid_overshoots":0,"skid_overshoot_reports":0,"determinism_loss":null,"virttime_elapsed":elapsed}),
        )?;
        fields(
            &summary["preemption"],
            json!({"max_timeslice_ns":1000000,"timer_enabled":true}),
        )?;
        let logs: Vec<_> = paths(&cell.join("logs"))?
            .into_iter()
            .filter(|p| {
                p.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with("run1_log_")
            })
            .collect();
        ensure!(logs.len() == 1, "retained run1 missing/ambiguous");
        let log = fs::read_to_string(&logs[0])?;
        let checkpoint = log.find("[logical-checkpoint]").context("no checkpoint")?;
        let exit = log
            .find("using resources {Exit ")
            .context("no child Exit")?;
        ensure!(
            checkpoint < exit,
            "checkpoint before child Exit not exercised"
        );
        let actual = json!({"stdout":std::str::from_utf8(&stdout)?,"clocks":clocks(&stdout)?,
            "owners":owners(&log)?,"global":number(&summary,"/virttime_final")?,"INFO":info});
        if let Some((reference, reference_log)) = &golden {
            same(reference, &actual)?;
            test.compare(
                &format!("compare-{name}"),
                reference_log,
                &logs[0],
                info,
                true,
            )?;
        } else {
            reds(test, &actual, &logs[0])?;
            golden = Some((actual.clone(), logs[0].clone()));
        }
        save(&cell.join("accepted.json"), actual)?;
        println!("PASS {name}: {info} INFO messages per leg");
    }
    for path in inputs {
        ensure!(
            hash(path)? == before[&path.display().to_string()],
            "input changed"
        );
    }
    ensure!(hash(&test.guest)? == guest_hash, "guest changed");
    save(
        &test.out.join("RESULT.json"),
        json!({"status":"PASS","backend":"ptrace","L2_scope":"this fixture, widths1/2 only","log":LOG,"relaxations":"none","literal_pairs":test.pairs.get()*2,"mandatory_reds":"PASS","retries":0,"performance":"NOT_MEASURED"}),
    )
}

fn main() {
    rust_script_prelude::init();
    let mut test = Test::parse(); // NonZeroUsize rejects zero before creating any output.
    let mut owned_output = false;
    let result = (|| -> Result<()> {
        test.repo = test.repo.canonicalize()?;
        test.hermit = test.hermit.canonicalize()?;
        test.cc = test.cc.canonicalize()?;
        test.out = std::path::absolute(&test.out)?;
        test.guest = std::path::absolute(&test.guest)?;
        run(&test, &mut owned_output)
    })();
    if let Err(error) = result {
        if owned_output {
            let failure = json!({"error":format!("{error:#}"),"remaining":"UNRUN; no retry"});
            let _ = save(&test.out.join("FAILED.json"), failure);
        }
        eprintln!("parallel-ignored-child-clock: {error:#}");
        std::process::exit(1);
    }
}
