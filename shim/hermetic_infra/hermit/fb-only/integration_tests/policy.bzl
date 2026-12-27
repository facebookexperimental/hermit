# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is dual-licensed under either the MIT license found in the
# LICENSE-MIT file in the root directory of this source tree or the Apache
# License, Version 2.0 found in the LICENSE-APACHE file in the root directory
# of this source tree. You may select, at your option, one of the
# above-listed licenses.

# Open-source stand-in for the internal
# fbcode//hermetic_infra/hermit/fb-only/integration_tests:policy.bzl, which
# hermit-cli/BUCK loads as
# "@fbcode//hermetic_infra/hermit/fb-only/integration_tests:policy.bzl" (the
# fbcode cell is this shim here). Internally a generator writes that file from
# ci/dag/validate.json. Its two lists name the integration cases that need an
# exact branch counter, which the fbsource test runner runs only on a host
# whose counter it has measured; hermit-cli/BUCK takes the audit cases among
# them out of its audit test targets for that reason. This build has no such
# runner, so no case leaves those targets and both lists are empty.

# CPUID-faulting cases that also need an exact branch counter.
PMU_PREMISE_CASES = []

# Cases whose --strict run needs an exact branch counter.
PMU_CASES = []
