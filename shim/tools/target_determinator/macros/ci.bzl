# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is dual-licensed under either the MIT license found in the
# LICENSE-MIT file in the root directory of this source tree or the Apache
# License, Version 2.0 found in the LICENSE-APACHE file in the root directory
# of this source tree. You may select, at your option, one of the
# above-listed licenses.

# Open-source no-ops for the target-determinator CI label macros.

def _lbl(*_args):
    return ""

def _package(
    *_values,
    # starlark-lint-disable unused-argument
    overwrite = False,
):  # @unused
    pass

def _labels(*args):
    return []

def _replace(_values):
    return ""

def _remove(*_args):
    return ""

def _continuous_only(*_args):
    return ""

ci = struct(
    package = _package,
    linux = _lbl,
    mac = _lbl,
    windows = _lbl,
    skip_test = _lbl,
    skip_target = _lbl,
    aarch64 = _lbl,
    mode = _lbl,
    opt = _lbl,
    labels = _labels,
    modifiers = _lbl,
    dev = _lbl,
    replace = _replace,
    continuous_only = _continuous_only,
    selective_coverage = _lbl,
    remove = _remove,
    # ci.map wraps a label for every platform the target determinator
    # maps; shared BUCK files use ci.labels(ci.map(ci.skip_test())),
    # so the shim needs it even though every label is a no-op here.
    map = _lbl,
)
