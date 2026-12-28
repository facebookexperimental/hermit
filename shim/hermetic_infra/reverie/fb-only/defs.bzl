# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is dual-licensed under either the MIT license found in the
# LICENSE-MIT file in the root directory of this source tree or the Apache
# License, Version 2.0 found in the LICENSE-APACHE file in the root directory
# of this source tree. You may select, at your option, one of the
# above-listed licenses.

# Open-source stand-in for the internal
# fbcode//hermetic_infra/reverie/fb-only:defs.bzl, which Reverie's BUCK files
# load as "@fbcode//hermetic_infra/reverie/fb-only:defs.bzl" (the fbcode cell
# is this shim here). Internally these names hold what Reverie's build needs
# from the tree around it: Hermit's gated test runner, the import check,
# exports of the Reverie sources Hermit's integration tests include, and where
# Reverie's sources are. In the open-source build:
# - gated_test, excluded_paths_test and downstream_source_exports define
#   nothing, and run_gated_only adds no label: the original test target is the
#   test here;
# - DOWNSTREAM_TEST_VISIBILITY is public, as every target of this shim is;
# - REVERIE_SOURCE_ROOT is the reverie submodule's path in the Hermit checkout;
# - REVERIE_ONCALL is the downstream oncall, as internally;
# - RPC_TOOL_LIBCRYPTO_* are empty: no declared libcrypto here, so the
#   rpc_tool test searches the system paths, as under Cargo.

DOWNSTREAM_TEST_VISIBILITY = ["PUBLIC"]

# Reverie's source tree, relative to the directory tests run in: buck2 runs
# them from the project root, the Hermit checkout. A test that finds its crate's
# files through a relative CARGO_MANIFEST_DIR (reverie-linuxemu-unittest) builds
# that path from this root.
REVERIE_SOURCE_ROOT = "reverie"

# The oncall every Reverie BUCK file names: oncall(REVERIE_ONCALL).
REVERIE_ONCALL = "hermit"

# No declared libcrypto in this tree; see the internal defs.bzl. The
# rpc_tool test then searches the system paths, where the guest and
# the library share the host libc.
RPC_TOOL_LIBCRYPTO_RESOURCES = []
RPC_TOOL_LIBCRYPTO_ENV = {}

def run_gated_only():
    return []

def gated_test(
    name,
    test,
    env = {},
    labels = [],
    native_abi_probe = False,
    counted_retries = 0,
    gates = None,
    only_cases = [],
    guest_clock_probe = False,
    pmu_probe = False,
    run_ignored_cases = [],
    require_gates = False,
):
    _unused = (
        name,
        test,
        env,
        labels,
        native_abi_probe,
        counted_retries,
        gates,
        only_cases,
        guest_clock_probe,
        pmu_probe,
        run_ignored_cases,
        require_gates,
    )  # @unused

def tracing_sh_test(name, test, slots = 1):
    # No slot pool here: the open-source build runs the test as it is.
    native.sh_test(name = name, args = [], test = test, deps = [test])

def excluded_paths_test(name = "excluded-paths-test"):
    _unused = (name,)  # @unused

def downstream_source_exports():
    pass
