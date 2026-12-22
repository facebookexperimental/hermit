# Copyright (c) Meta Platforms, Inc. and affiliates.
# All rights reserved.
#
# This build configuration is licensed under the BSD-style license found in the
# LICENSE file in the root directory of this source tree.

load("@bazel_skylib//lib:paths.bzl", "paths")
load("@fbcode//hermetic_infra/hermit/fb-only/gated_tests:defs.bzl", "hermit_host_test")
load("@fbcode_macros//build_defs:cpp_binary.bzl", "cpp_binary")
load("@fbcode_macros//build_defs:export_files.bzl", "export_file")
load("@fbcode_macros//build_defs:native_rules.bzl", "buck_sh_test")
load("@fbcode_macros//build_defs:python_binary.bzl", "python_binary")
load("@fbsource//tools/build_defs:rust_binary.bzl", "rust_binary")

def build_test(
    name, bin_target, raw, run, no_sequentialize_threads, no_deterministic_io, record_and_replay, chaos, chaosreplay, tracereplay, tracereplay_chaos
):
    # Used only by shell tests.
    common_env = {
        "HERMIT_BIN": "$(location //hermetic_infra/hermit/hermit-cli:hermit)",
        "PYTHON_SIMPLEST_SERVER": "$(location //hermetic_infra/hermit/tests:simplest_server_py)",
    }

    if raw:
        # # Also run tests without any sort of syscall interception. "raw" mode:
        buck_sh_test(
            # hermit/detcore virtualizes the x86 cpuid instruction; x86-64 only.
            target_compatible_with = ["ovr_config//cpu:x86_64"],
            name = "raw_run__" + name,
            # The guest runs directly here; hermit flags would reach its argv.
            args = [],
            env = common_env,
            test = bin_target,
        )

    if run:
        # Run tests in hermit run mode, default settings:
        # TODO: add determinism-assertion by adding a hermit flag for running twice.
        hermit_host_test(
            name = "hermit_run_default__" + name,
            args = [
                "run",
                "--no-sequentialize-threads",
                "--no-deterministic-io",
                "--env=HERMIT_MODE=default",
                "$(location " + bin_target + ")",
            ],
            env = common_env,
            test = "//hermetic_infra/hermit/hermit-cli:hermit",
        )

    # if strict:
    # Run tests in hermit run mode, strict settings:
    if not (no_deterministic_io or no_sequentialize_threads):
        # Warning: hacky tuning! The max-timeslice here is
        # arbitrary, and is basically selected to be the largest
        # number that we can tolerate while still observing some
        # context switches in the mem_race test.  It needs to be
        # large because the performance of deterministic
        # preemptions is currently quite slow, and frequent
        # preemptions will slow down *all* tests.
        hermit_verify(
            "hermit_run_strict__" + name,
            guest = "$(location " + bin_target + ")",
            guest_args = [],
            args = ["run", "--isolate-workdir"],
            hermit_args = ["--base-env=empty", "--env=HERMIT_MODE=strict", "--max-timeslice=80000000"],
            env = {},
        )

    if tracereplay:
        hermit_verify(
            "hermit_run_tracereplay__" + name,
            guest = "$(location " + bin_target + ")",
            guest_args = [],
            args = ["--verbose", "trace-replay", "--strip-times", "--isolate-workdir"],
            hermit_args = ["--base-env=empty", "--env=HERMIT_MODE=tracereplay"],
            env = common_env,
        )
    if tracereplay_chaos:
        hermit_verify(
            "hermit_run_tracereplay_chaos__" + name,
            guest = "$(location " + bin_target + ")",
            guest_args = [],
            args = ["--verbose", "trace-replay", "--strip-times", "--chaos", "--isolate-workdir"],
            hermit_args = ["--base-env=empty", "--env=HERMIT_MODE=tracereplay_chaos"],
            env = common_env,
        )

    if chaos:
        hermit_run_chaos_test(name, bin_target)
    if chaosreplay:
        # Also run with replay of recorded preemptions.
        hermit_verify(
            "hermit_run_chaosreplay__" + name,
            guest = "$(location " + bin_target + ")",
            guest_args = [],
            args = ["chaos-replay", "--isolate-workdir"],
            hermit_args = ["--chaos", "--base-env=empty", "--env=HERMIT_MODE=chaosreplay"],
            env = common_env,
        )

    if record_and_replay:
        hermit_host_test(
            name = "hermit_record_" + name,
            args = [
                "record",
                "start",
                "--verify",
                "--",
                "$(location " + bin_target + ")",
            ],
            env = dict(
                common_env,
                HERMIT_MODE = "record",
            ),
            test = "//hermetic_infra/hermit/hermit-cli:hermit",
        )

def hermit_run_chaos_test(name, bin_target, guest_args = []):
    """`hermit_run_chaos__<name>`: hermit-verify runs `bin_target` with
    `guest_args` twice under `hermit run --chaos` and compares the runs. Every
    chaos variant is declared here, so a guest given arguments (tests/BUCK)
    keeps the same flags as the generic ones."""

    # Run tests in hermit run mode, strict settings, chaotic scheduling:

    # Warning: hacky tuning! The max-timeslice here is
    # arbitrary, and is basically selected to be the smallest
    # number that we can tolerate for chaos tests. Smaller numbers
    # create more priority change points, which are deterministic
    # preemptions and thus quite slow. Frequent change points thus
    # slow down *all* tests. The slowest/deadlocking tests have specific
    # disables for chaos mode.
    hermit_verify(
        "hermit_run_chaos__" + name,
        guest = "$(location " + bin_target + ")",
        guest_args = guest_args,
        args = ["run", "--isolate-workdir"],
        hermit_args = ["--chaos", "--base-env=empty", "--env=HERMIT_MODE=chaos", "--max-timeslice=1000000"],
        env = {},
    )

def resolve_target_name(path, kind):
    # Accept a plain path or a label (//...:file.c); the target name comes
    # from the file name either way.
    file_name = path.split(":")[-1]
    basename = paths.replace_extension(paths.basename(file_name), "")
    return "{}bin_{}".format(kind, basename)

def hermit_verify_c_bin(path, name_suffix, guest_args = [], args = [], hermit_args = [], env = {}):
    target = resolve_target_name(path, "c")
    if not native.rule_exists(target):
        cpp_binary(
            # hermit/detcore virtualizes the x86 cpuid instruction; x86-64 only.
            target_compatible_with = ["ovr_config//cpu:x86_64"],
            name = target,
            srcs = [path],
            headers = ["//hermetic_infra/hermit/tests/c:assert.h"],
            deps = [],
        )
    hermit_verify(
        name = "{}_{}".format(target, name_suffix), guest = "$(location :" + target + ")", guest_args = guest_args, env = env, hermit_args = hermit_args, args = args
    )

def hermit_verify(name, guest, guest_args = [], args = [], hermit_args = [], env = {}, labels = []):
    hermit_host_test(
        name = name,
        args = ["--hermit-bin=$(location //hermetic_infra/hermit/hermit-cli:hermit)"]
        + args
        + ["--hermit-arg=" + arg for arg in hermit_args]
        + ["--"]
        + [guest]
        + guest_args,
        env = env,
        labels = labels,
        test = "//hermetic_infra/hermit/hermit-verify:hermit-verify",
    )

def hermit_shell_test(
    path, raw, run, no_sequentialize_threads, no_deterministic_io, chaos, record_and_replay, chaosreplay, tracereplay = False, tracereplay_chaos = False
):
    basename = paths.replace_extension(paths.basename(path), "")
    export_file(name = "shellfile_" + basename, src = path)
    build_test(
        "sh_" + basename,
        ":shellfile_" + basename,
        raw,
        run,
        no_sequentialize_threads,
        no_deterministic_io,
        record_and_replay,
        chaos,
        chaosreplay,
        tracereplay,
        tracereplay_chaos,
    )

def hermit_python_test(
    path,
    module_base,
    raw,
    run,
    no_sequentialize_threads,
    no_deterministic_io,
    chaos,
    record_and_replay,
    chaosreplay = False,
    tracereplay = False,
    tracereplay_chaos = False,
):
    basename = paths.replace_extension(paths.basename(path), "")
    bin_name = "pythonbin_" + basename
    bin_target = ":" + bin_name
    python_binary(
        name = bin_name,
        srcs = [path],
        main_module = module_base + "." + basename,
        deps = [],
        # NOTE: We use par_style = "live" here because it appears as if `/tmp`
        # is owned by UID 65534 due to our usage of a user namespace. Other par
        # styles don't like that and will bail. Since this target is only used
        # for testing purposes, we don't need a self-contained par file.
        par_style = "live",
    )
    build_test(
        "py_" + basename,
        bin_target,
        raw,
        run,
        no_sequentialize_threads,
        no_deterministic_io,
        record_and_replay,
        chaos,
        chaosreplay,
        tracereplay,
        tracereplay_chaos,
    )

def hermit_c_test(
    path, raw, run, no_sequentialize_threads, no_deterministic_io, chaos, record_and_replay, chaosreplay, tracereplay = False, tracereplay_chaos = False
):
    basename = paths.replace_extension(paths.basename(path), "")
    bin_name = "cbin_" + basename
    bin_target = ":" + bin_name
    cpp_binary(
        # hermit/detcore virtualizes the x86 cpuid instruction; x86-64 only.
        target_compatible_with = ["ovr_config//cpu:x86_64"],
        name = bin_name,
        srcs = [path],
        headers = ["//hermetic_infra/hermit/tests/c:assert.h"],
        deps = [],
    )
    build_test(
        "c_" + basename,
        bin_target,
        raw,
        run,
        no_sequentialize_threads,
        no_deterministic_io,
        record_and_replay,
        chaos,
        chaosreplay,
        tracereplay,
        tracereplay_chaos,
    )

# Similar to C/Rust tests but with a prebuilt custom binary.
def hermit_bin_test(
    bin_target, raw, run, no_sequentialize_threads, no_deterministic_io, chaos, record_and_replay, chaosreplay, tracereplay = False, tracereplay_chaos = False
):
    # Accept a fairly limited syntax of targets only:
    basename = bin_target.split(":")[-1]
    build_test(
        "custombin_" + basename,
        bin_target,
        raw,
        run,
        no_sequentialize_threads,
        no_deterministic_io,
        record_and_replay,
        chaos,
        chaosreplay,
        tracereplay,
        tracereplay_chaos,
    )

def hermit_rust_test(
    path, raw, run, no_sequentialize_threads, no_deterministic_io, chaos, record_and_replay, chaosreplay, tracereplay = False, tracereplay_chaos = False, allocator = None
):
    basename = paths.replace_extension(paths.basename(path), "")
    bin_name = "rustbin_" + basename
    bin_target = ":" + bin_name

    # A guest that must stay single-threaded names an allocator without a
    # background thread (see tests/BUCK).
    allocator_args = {"allocator": allocator} if allocator else {}
    rust_binary(
        # hermit/detcore virtualizes the x86 cpuid instruction; x86-64 only.
        target_compatible_with = ["ovr_config//cpu:x86_64"],
        name = bin_name,
        srcs = [path, paths.dirname(path) + "/test_utils/mod.rs"],
        crate_root = path,
        deps = [
            "fbsource//third-party/rust:close-err",
            "fbsource//third-party/rust:libc",
            "fbsource//third-party/rust:nix",
            "fbsource//third-party/rust:tempfile",
        ],
        rustc_flags = [
            "-Aunused-crate-dependencies",
            # The guests keep the unoptimised code generation upstream gives
            # them in every profile ([profile.validate.package.
            # hermetic_infra_hermit_tests] opt-level = 0), whatever the build
            # mode does to Hermit and to the guests' dependencies.
            "-Copt-level=0",
        ],
        unittests = False,
        **allocator_args
    )
    build_test(
        "rs_" + basename,
        bin_target,
        raw,
        run,
        no_sequentialize_threads,
        no_deterministic_io,
        record_and_replay,
        chaos,
        chaosreplay,
        tracereplay,
        tracereplay_chaos,
    )

def hermit_chaos_stress_test(name, bin_target, preempt_interval, max_iterations, chaos_passover_bound = 2):
    # The shipped default of --chaos-passover-bound; stated only when a
    # caller widens it, so existing targets keep their exact command line.
    passover_args = ["--chaos-passover-bound=" + str(chaos_passover_bound)] if chaos_passover_bound != 2 else []
    hermit_verify(
        "hermit_chaos_fail_" + name,
        guest = "$(location " + bin_target + ")",
        guest_args = [],
        args = [
            "chaos-stress",
            "--max-iterations-count=" + str(max_iterations),
            # Iterations are independent Hermit processes; four in flight
            # reduce the search's wall time at the same iteration count
            # and the same total CPU cost (accounted by the heavyweight
            # label below). Dev builds can still exceed the timeout.
            "--jobs=4",
        ],
        # The CPU profile is pinned because these tests test scheduling,
        # not CPU profiles, and chaos-stress starts one Hermit process
        # per iteration: with no profile named, every process would
        # qualify the host for x86-64-v3 (the XINUSE probe), and a
        # probe refusal under CI load is paid again by every iteration
        # (only passes were cached). Today's x86-64-v2 is the psABI
        # table: a smaller feature set than the Broadwell-era table
        # these guests ran before the auto default (f2be519cb0ad),
        # which is now named x86-64-v2-legacy. The pin restores the
        # no-probe per-iteration economics, not that exact pre-split
        # CPU table; these first-party guests run at psABI v2.
        hermit_args = [
            "--chaos",
            "--base-env=minimal",
            "--cpu-profile=x86-64-v2",
            "--max-timeslice=" + str(preempt_interval),
        ] + passover_args,
        env = {},
        # Four Hermit processes in flight: account the target as
        # multiple CPU slots, not one.
        labels = ["heavyweight"],
    )
