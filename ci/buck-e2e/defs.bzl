"""Hermit e2e manifest cells as Buck tests, run by Tpx locally or on Meta RE.

One test per cell of ci/expected-e2e-plan.json. Each runs `test-harness run` for exactly
that cell (cell.sh) and reports one Tpx HPHP-JSON result with the cell's evidence (the
harness rows, verify report and both DETLOGs) as Tpx artifacts. The Hermit test-harness owns retries in both modes (owner policy, 2026-10-30):
cells run the harness without --no-retry, Tpx retries are off (do not pass
`buck2 test ... -- --retry`), and the ingester keeps "passed only on rerun" visible.

Routing (per cell, first match wins; see _route):
  local: kvm backend, privileged lane, a host-capability requirement (every kvm cell names
         kvm, and every liteinst and in-guest-trap cell names cpuid-faulting, which the
         in-guest LiteInst runtime needs and RE workers may lack), a `requires` tool RE
         workers lack, the LOCAL_TESTS deny-list, a test measured to fail only on RE
         (re_exclusions.json), a verify cell on a backend whose strictness follows its
         host (HOST_LEVEL_BACKENDS: RE workers would run it relaxed), a PMU-armed cell
         unless -c hermit_e2e.pmu_on_re=true (default false: RE guarantees no exact
         retired-branch counter), or
         the ptrace verify cell of a test whose kvm, liteinst or in-guest-trap verify cell
         runs locally (its parity reference).
         A sabre or dbt verify cell also runs locally whenever its test's ptrace verify
         cell (its parity reference) does, so the pair always shares a route.
  re:    everything else.
`-c hermit_e2e.cpuid_on_re=true` (default false: the routing above, unchanged) lifts
only the host-capability gate for a liteinst or in-guest-trap verify cell needing
cpuid-faulting alone: it then faces every later local rule and, on RE, requests a
worker advertising the platform property cpuid_faulting=true. Those cells arm no
preemption timer, so pmu_armed does not count them and pmu_on_re does not hold them
back. No ptrace cell moves
under it (ptrace replay, chaos and verify need an exact retired-branch counter RE
does not guarantee) and no kvm cell moves (RE has no /dev/kvm). A moved cell's ptrace
reference stays local (HOST_LEVEL_BACKENDS), so that pair loses clean parity credit
(ci/manifest-plan/src/parity.rs shares_route) until an exact-counter RE guarantee exists.
`-c hermit_e2e.routing=local` runs every cell locally (the buck-local test mode).

Container (per local cell; see _container): a privileged-lane cell and a pinned-root-only
cell run inside ci/hermetic/run-in-pinned-root.sh, the privileged podman
container the cargo flow runs every e2e node in. Other local cells run on the host.

RE-routed cells support Buck's test execution caching: when the bundle (hermit, harness,
fixtures, sources) and the cell are unchanged, Buck answers from the RE action cache
instead of re-running. Local executions are never cached by Buck, and `--stress-runs`
disables caching.
"""

load("@fbcode_macros//build_defs:native_rules.bzl", "buck_sh_test")

RE_PLATFORM = {"platform": "linux-remote-execution"}

# Guest tools a cell may run that RE workers (CentOS Stream 9) do not have, measured
# 2026-10-01/02.
RE_MISSING_TOOLS = ["clang", "cmake", "gdb", "git", "lua5.4", "node", "ruby", "rustc", "tclsh"]

# Cells that must run locally for reasons `requires` does not express.
LOCAL_TESTS = {
    "c-programs/environment-and-workdir": "asserts a fresh tmpfs workdir at /test, which RE cannot create",
    "compat/cargo": "runs the host rustup toolchain through compat fixtures",
    "compat/clang": "runs clang, missing on RE, without declaring it",
    "compat/cmake": "runs cmake, missing on RE, without declaring it",
    "compat/git": "runs git, missing on RE, without declaring it",
    "compat/lua": "runs /usr/bin/lua, missing on RE, without declaring it",
    "compat/ruby": "runs /usr/bin/ruby, missing on RE, without declaring it",
    "compat/tcl": "runs tclsh, missing on RE, without declaring it",
}

# Cells that pass only inside the pinned-root container the cargo flow uses: neither a
# buck-local host nor an RE worker provides that identity, so they run locally inside
# that container (_container).
PINNED_ROOT_ONLY = {
    "c-programs/environment-and-workdir/custom": "asserts HOSTNAME=hermetic-container.local, the pinned-root PATH and /results paths, which only the pinned-root container provides",
    "c-programs/environment-and-workdir/verify": "asserts a fresh tmpfs workdir at /test, which cell.sh gives only pinned-root cells (elsewhere the workdir is the bound /tmp/test)",
    "c-programs/environment-and-workdir/replay": "asserts a fresh tmpfs workdir at /test, which cell.sh gives only pinned-root cells (elsewhere the workdir is the bound /tmp/test)",
}

# Cells of a PMU_TIMER_BACKENDS backend that run with --max-timeslice=disabled and so
# never arm the PMU. The in-guest backends (liteinst, in-guest-trap) need no entry:
# pmu_armed never counts them.
PMU_FREE_CELLS = [
    "c-programs/io-uring-fallback/custom@ptrace",
    "system-utils/clock-determinism/custom@ptrace",
]

# Backends whose verify cell runs at its host's strictness level
# (ci/manifest-plan/src/runner.rs pmu_clock_backend and host_strictness): strict, with
# CPUID virtualization and the preemption timer, only where the host has CPUID faulting
# and an exact retired-branch counter; relaxed (--no-virtualize-cpuid
# --max-timeslice=disabled) elsewhere. RE workers guarantee neither: of nine sampled on
# 2026-10-21 seven lacked CPUID faulting and the rest had multiplexed or undercounting
# PMU counters (dev-hermit ai_docs/2026-10-21-hermit-on-ondemand-and-devvm-cpuid.md), and
# in 8fc35521's validation 5 of the 17 ptrace verify cells on RE ran relaxed. On RE such
# a cell's pass would prove the relaxed level wherever the validation host proves the
# strict one, depending on which worker it drew, so it runs on the validation host.
HOST_LEVEL_BACKENDS = ["ptrace", "e9patch"]

# Parity candidate backends whose verify cell is routed on its own; when it runs locally,
# its test's ptrace verify cell (the parity reference) follows it there. sabre and dbt
# verify cells instead follow their reference (hermit_e2e_cells).
PARITY_LEADING_BACKENDS = ["in-guest-trap", "kvm", "liteinst"]

def cell_id(cell):
    return "{}/{}@{}".format(cell["test"], cell["mode"], cell["backend"])

def cell_slug(cell):
    # The harness's own artifact slug: unique over the plan, at most 63 characters.
    return "{}-{}-{}".format(cell["test"].replace("/", "-"), cell["mode"], cell["backend"])

# The backends whose strict run arms the PMU preemption timer and so reads the
# exact retired-branch counter: ci/manifest-plan/src/runner.rs
# strict_run_arms_the_preemption_timer, which ci/test_buck_e2e_cell.py holds equal.
# The in-guest backends (liteinst, in-guest-trap) arm none.
PMU_TIMER_BACKENDS = ["ptrace", "e9patch", "kvm"]

def pmu_armed(cell):
    return cell["backend"] in PMU_TIMER_BACKENDS and cell["category"] != "compat" and cell_id(cell) not in PMU_FREE_CELLS

# The host capabilities a cell's requires_host_capabilities can name (the harness's
# HostCapability vocabulary, ci/manifest-plan/src/runner.rs).
HOST_CAPABILITIES = ["cpuid-faulting", "kvm"]

def _requires_host_caps_here(cell, require_host_caps, require_host_caps_for):
    """Whether a local cell gets HERMIT_E2E_REQUIRE_HOST_CAPS=1 (hermit_e2e_cells)."""
    if require_host_caps:
        return True
    caps = cell.get("requires_host_capabilities") or []
    return len(caps) > 0 and len([c for c in caps if c not in require_host_caps_for]) == 0

def _cpuid_on_re_eligible(cell, cpuid_on_re):
    # The in-guest backends refuse the preemption timer and every enabled verify cell
    # runs --max-timeslice=disabled (ci/manifest-plan/src/runner.rs
    # strict_run_arms_the_preemption_timer excludes them), so unlike ptrace they need
    # no exact retired-branch counter; ptrace replay/chaos/verify stay local (exact
    # PMU, no RE capability) and kvm stays local (/dev/kvm). Host capabilities are a
    # closed vocabulary ({cpuid-faulting, kvm}), so cpuid-faulting without kvm is
    # cpuid-faulting alone.
    caps = cell.get("requires_host_capabilities") or []
    return (
        cpuid_on_re and
        "cpuid-faulting" in caps and
        "kvm" not in caps and
        cell["backend"] in ["liteinst", "in-guest-trap"] and
        cell["mode"] == "verify"
    )

def _route(cell, pmu_on_re, cpuid_on_re, re_exclusions, local_candidates):
    """Returns (where, reason): where is "local" or "re"."""
    cpuid_eligible = _cpuid_on_re_eligible(cell, cpuid_on_re)
    if cell.get("category") == "compat":
        return ("local", "compatibility corpus: runs in the pinned root, not on a host or RE worker")
    if cell.get("category") == "system-utils":
        return ("local", "system-utils: runs in the pinned root like compat, not on a host or RE worker")
    if cell["backend"] == "kvm":
        return ("local", "kvm backend: RE workers have no /dev/kvm")
    if cell["lane"] == "privileged":
        return ("local", "privileged lane")
    if cell.get("requires_host_capabilities") and not cpuid_eligible:
        return ("local", "needs host capability " + ",".join(cell["requires_host_capabilities"]))
    missing = [t for t in cell.get("requires", []) if t in RE_MISSING_TOOLS]
    if missing:
        return ("local", "requires " + ",".join(missing) + ", missing on RE")
    pinned = PINNED_ROOT_ONLY.get("{}/{}".format(cell["test"], cell["mode"]))
    if pinned:
        return ("local", "pinned-root-only: " + pinned)
    if cell["test"] in LOCAL_TESTS:
        return ("local", LOCAL_TESTS[cell["test"]])
    if cell["test"] in re_exclusions:
        return ("local", "measured: " + re_exclusions[cell["test"]]["reason"])
    if cell["mode"] == "verify" and cell["backend"] in HOST_LEVEL_BACKENDS:
        return ("local", "runs at its host's strictness level; RE workers lack CPUID faulting or an exact branch counter, so it would run relaxed there")
    if pmu_armed(cell) and not pmu_on_re:
        return ("local", "arms the PMU, and RE guarantees no exact branch counter (-c hermit_e2e.pmu_on_re=true opts in)")
    if cell["backend"] == "ptrace" and cell["mode"] == "verify" and cell["test"] in local_candidates:
        # Backend parity credits a candidate verify cell against this test's ptrace verify
        # cell only when both ran on one route (ci/manifest-plan/src/parity.rs shares_route),
        # and these candidates run locally.
        backends = local_candidates[cell["test"]]
        if len(backends) == 1:
            return ("local", "parity reference of a {} verify cell, which runs locally".format(backends[0]))
        return ("local", "parity reference of the {} verify cells, which run locally".format(", ".join(backends)))
    if cpuid_eligible:
        return ("re", "needs host capability cpuid-faulting; routes to RE workers advertising cpuid_faulting=true under -c hermit_e2e.cpuid_on_re=true")
    return ("re", "")

def _container(cell, where):
    """Returns (container, reason) for a cell routed `where`: container is "pinned-root" or ""."""
    if where != "local":
        return ("", "")
    if cell.get("category") == "compat":
        return ("pinned-root", "compatibility corpus: the pinned image carries every program its rows name, so it runs in the pinned root like the cargo flow's e2e.manifest_compat")
    if cell.get("category") == "system-utils":
        return ("pinned-root", "system-utils: the pinned image carries its programs, so it runs in the pinned root like compat (hermit in open mode inside the image root)")
    if cell["lane"] == "privileged":
        return ("pinned-root", "privileged lane: the cargo flow runs it in the privileged pinned-root container")
    pinned = PINNED_ROOT_ONLY.get("{}/{}".format(cell["test"], cell["mode"]))
    if pinned:
        return ("pinned-root", "pinned-root-only: " + pinned)
    return ("", "")

def _cell_test_impl(ctx):
    cmd = cmd_args(ctx.attrs.runner, ctx.attrs.args)
    remote = ctx.attrs.route == "re"
    re_properties = dict(RE_PLATFORM)
    re_properties.update(ctx.attrs.re_properties)
    executor = CommandExecutorConfig(
        local_enabled = not remote,
        remote_enabled = remote,
        remote_execution_properties = re_properties,
        remote_execution_use_case = ctx.attrs.re_use_case,
        # Lookups only: Buck never uploads test results it executed locally.
        remote_cache_enabled = remote,
    )
    env = dict(ctx.attrs.env)
    env["HERMIT_E2E_BUNDLE"] = ctx.attrs.bundle[DefaultInfo].default_outputs[0]
    return [
        DefaultInfo(),
        RunInfo(args = cmd),
        ExternalRunnerTestInfo(
            type = "json",
            command = [cmd],
            env = env,
            labels = ctx.attrs.labels,
            default_executor = executor,
            run_from_project_root = True,
            use_project_relative_paths = True,
            supports_test_execution_caching = remote,
        ),
    ]

hermit_e2e_cell_test = rule(
    impl = _cell_test_impl,
    attrs = {
        "args": attrs.list(attrs.string()),
        "bundle": attrs.dep(),
        "env": attrs.dict(attrs.string(), attrs.string(), default = {}),
        "labels": attrs.list(attrs.string(), default = []),
        "re_properties": attrs.dict(attrs.string(), attrs.string(), default = {}),
        "re_use_case": attrs.string(default = "fbcode_re_tests"),
        "route": attrs.enum(["local", "re"]),
        "runner": attrs.source(),
    },
)

def _bundle_impl(ctx):
    """The cell runner's input tree: hermit/{hermit,install}, bin/, src/, build/, run-state/,
    SOURCE_SHA, v2-rootfs/ and BUNDLE_RECORD.json (bundle-record: the Hermit digest and the
    manifest planner's verdict on src/, computed here once instead of in every cell).
    v2-rootfs/ is the bundle-shipped x86-64-v2 guest rootfs (an oci-dir) the harness
    retries a loader-rejected verify or chaos cell (KVM or ptrace) inside (issue 5476);
    a bundle without one gets a directory holding only NO-V2-ROOTFS (:empty-v2-rootfs),
    which declares that retry unavailable. cell.sh fails a cell whose v2-rootfs/ has
    neither an oci-layout nor that marker. mini-crypto/ follows the same pattern for
    the system-utils mini-image seam: an oci-dir, or only NO-MINI-CRYPTO
    (:empty-mini-crypto) where no published image is wired in yet."""
    hermit = ctx.attrs.hermit[DefaultInfo].default_outputs[0]
    record = ctx.actions.declare_output("BUNDLE_RECORD.json")
    ctx.actions.run(
        cmd_args(
            ctx.attrs.recorder,
            hermit,
            ctx.attrs.harness_bin,
            ctx.attrs.src,
            ctx.attrs.source_sha,
            record.as_output(),
        ),
        category = "hermit_e2e_bundle_record",
        local_only = True,
    )
    entries = {
        "BUNDLE_RECORD.json": record,
        "SOURCE_SHA": ctx.attrs.source_sha,
        "bin": ctx.attrs.harness_bin,
        "build": ctx.attrs.fixtures,
        "hermit/hermit": hermit,
        "hermit/install": ctx.attrs.install,
        "mini-crypto": ctx.attrs.mini_crypto,
        "run-state": ctx.attrs.run_state,
        "src": ctx.attrs.src,
        "v2-rootfs": ctx.attrs.v2_rootfs,
    }
    return [DefaultInfo(default_output = ctx.actions.copied_dir("bundle", entries))]

hermit_e2e_bundle = rule(
    impl = _bundle_impl,
    attrs = {
        "fixtures": attrs.source(allow_directory = True),
        "harness_bin": attrs.source(allow_directory = True),
        "hermit": attrs.dep(),
        "install": attrs.source(allow_directory = True),
        "mini_crypto": attrs.source(allow_directory = True),
        "recorder": attrs.source(),
        "run_state": attrs.source(allow_directory = True),
        "source_sha": attrs.source(),
        "src": attrs.source(allow_directory = True),
        "v2_rootfs": attrs.source(allow_directory = True),
    },
)

def hermit_e2e_cells(plan, re_exclusions, bundle = ":bundle", runner = "cell.sh", labels = [], require_host_caps = False, require_host_caps_for = [], guest_image_categories = []):
    """One hermit_e2e_cell_test per plan cell, plus test suites all / re / local.

    `labels` are added to every cell's test, e.g. a consumer's CI scheduling labels.
    `require_host_caps = True` sets HERMIT_E2E_REQUIRE_HOST_CAPS=1 on every local cell:
    a cell the harness withholds as HOST-INAPPLICABLE then fails instead of being
    skipped (cell.sh), for a consumer whose CI hosts must have the capability.

    `require_host_caps_for`, a list of host capabilities (e.g. ["kvm"]), sets it instead
    only on the local cells that require at least one capability and every one of them
    in that list. It is a separate keyword so that a defs.bzl without it fails to load
    rather than reading a list as `require_host_caps = True`.

    cell.sh's flag fails every HOST-INAPPLICABLE verdict of a flagged cell, not only the
    one for a listed capability: a cell that also needs an unlisted capability keeps
    its skip, but the harness also withholds a cell its hermit binary refuses on an
    inexact retired-branch counter (test-harness.rs cell_host_inapplicable_reason,
    runner.rs refused_on_an_inexact_branch_counter: verify, chaos and replay cells, and
    custom cells run with --strict, that keep a timeslice on ptrace, e9patch or kvm).
    requires_host_capabilities never names that counter, so on a host whose counter is
    inexact a flagged cell fails too.

    `guest_image_categories`, a list of manifest categories, marks those
    categories' non-privileged ptrace cells for the bundle's guest image
    for the category (today: mini-crypto for system-utils): their container
    is empty, their env carries HERMIT_E2E_GUEST_IMAGE, and cell.sh points
    the harness's bucket-image override at the bundle copy - or records a
    failed test when the bundle ships no such image, never a bare-host run.
    Privileged-lane cells keep pinned-root routing (the fbsource consumer
    also excludes them by name). Categories not listed keep byte-identical
    routing. Separate keyword, same reason as require_host_caps_for.
    """
    if require_host_caps not in [True, False]:
        fail("require_host_caps must be True or False; pass a list of host capabilities as require_host_caps_for")
    if require_host_caps and require_host_caps_for:
        fail("require_host_caps = True already flags every local cell; drop require_host_caps_for")
    unknown = [c for c in require_host_caps_for if c not in HOST_CAPABILITIES]
    if unknown:
        fail("require_host_caps_for names unknown host capabilities {} (known: {})".format(unknown, HOST_CAPABILITIES))
    routing = read_root_config("hermit_e2e", "routing", "hybrid")
    if routing not in ["hybrid", "local"]:
        fail("-c hermit_e2e.routing must be hybrid or local, got " + routing)
    stock_runner_value = read_root_config("hermit_e2e", "stock_runner", "false")
    if stock_runner_value not in ["true", "false"]:
        fail("-c hermit_e2e.stock_runner must be true or false, got " + stock_runner_value)
    stock_runner = stock_runner_value == "true"
    stock_artifact_root = read_root_config(
        "hermit_e2e",
        "stock_artifact_root",
        "buck-out/v2/test/execution",
    )
    # Default false: a PMU-armed cell runs locally unless a run opts in. RE
    # advertises no exact retired-branch counter: its worker host facts are arch,
    # os_version, hostname, tw_job/tw_task and cpuid_faulting (fbcode/
    # remote_execution/docs/engineering/agent/configuration.md), no CPU vendor,
    # and its AMD EPYC 9D64 workers fail Reverie's validation with
    # AmdSpecLockMapShouldBeDisabled, so Hermit's strict runs refuse there.
    # With cpuid_on_re at its default, every PMU-armed cell of the plan already
    # meets an earlier local rule; this keeps a future one from reaching RE by
    # default. The in-guest verify cells -c hermit_e2e.cpuid_on_re=true moves to
    # RE arm no preemption timer, so pmu_armed does not count them and they need
    # no pmu_on_re (ci/test_buck_e2e_cell.py PmuOnReDefaultTest).
    pmu_on_re = read_root_config("hermit_e2e", "pmu_on_re", "false") == "true"
    cpuid_on_re = read_root_config("hermit_e2e", "cpuid_on_re", "false") == "true"
    # -c hermit_e2e.nonce=X gives every cell a fresh action digest: a cache-busting rerun.
    nonce = read_root_config("hermit_e2e", "nonce", "")
    # -c hermit_e2e.epoch=E gives every cell HERMIT_EPOCH=E. Backend parity compares a ptrace
    # reference with its candidates only when they ran under one guest epoch, and each cell is
    # its own harness process, which otherwise samples its own start time. validate-node sets
    # it from the checked-out commit's committer time.
    epoch = read_root_config("hermit_e2e", "epoch", "")
    # -c hermit_e2e.mini_crypto_system_utils=true is the fbsource seam opt-in:
    # it asks for system-utils ptrace cells in the bundle's mini-crypto image
    # without any consumer passing guest_image_categories explicitly.
    mini_crypto_value = read_root_config("hermit_e2e", "mini_crypto_system_utils", "false")
    if mini_crypto_value not in ["true", "false"]:
        fail("-c hermit_e2e.mini_crypto_system_utils must be true or false, got " + mini_crypto_value)
    if not guest_image_categories and mini_crypto_value == "true":
        guest_image_categories = ["system-utils"]
    if plan["schema"] != 1:
        fail("expected-e2e-plan.json schema must be 1")
    by_route = {"local": [], "re": []}
    by_stock = []
    # Tests whose verify cell on a backend that never follows its parity reference (kvm,
    # liteinst, in-guest-trap) routes locally, and by which backends. _route decides such a
    # cell without consulting this map, which only moves ptrace cells.
    local_candidates = {}
    for c in plan["cells"]:
        if c["mode"] == "verify" and c["backend"] in PARITY_LEADING_BACKENDS and _route(c, pmu_on_re, cpuid_on_re, re_exclusions["tests"], {})[0] == "local":
            local_candidates[c["test"]] = sorted(local_candidates.get(c["test"], []) + [c["backend"]])
    references = {c["test"]: c for c in plan["cells"] if c["backend"] == "ptrace" and c["mode"] == "verify"}
    for cell in plan["cells"]:
        where, reason = _route(cell, pmu_on_re, cpuid_on_re, re_exclusions["tests"], local_candidates)
        reference = references.get(cell["test"]) if cell["backend"] in ["sabre", "dbt"] and cell["mode"] == "verify" else None
        if where == "re" and reference:
            # Backend parity credits this cell against its test's ptrace verify cell only
            # when both ran on one route (ci/manifest-plan/src/parity.rs shares_route), so
            # it follows that reference's whole routing decision, under every config. (The
            # DBT adapter takes the user namespace its --bind mounts need, so it runs anywhere.)
            reference_where, reference_reason = _route(reference, pmu_on_re, cpuid_on_re, re_exclusions["tests"], local_candidates)
            if reference_where == "local":
                where, reason = "local", "its parity reference runs locally: " + reference_reason
        if routing == "local":
            if where == "re" and reason:
                # An RE audit reason must not survive onto a local cell.
                if "cpuid-faulting" in (cell.get("requires_host_capabilities") or []):
                    reason = "needs host capability cpuid-faulting; runs locally under -c hermit_e2e.routing=local"
                else:
                    reason = "runs locally under -c hermit_e2e.routing=local"
            where = "local"
        re_properties = {}
        if where == "re" and "cpuid-faulting" in (cell.get("requires_host_capabilities") or []):
            re_properties = {"cpuid_faulting": "true"}
        container, container_reason = _container(cell, where)
        guest_image = cell["category"] in guest_image_categories and cell["backend"] == "ptrace" and cell.get("lane") != "privileged"
        # Categories whose guests are shell scripts over system programs
        # run in the bundle's v2 rootfs from the start, on the backends
        # and modes an image can serve. The host image decided these
        # cells before: its /usr/bin/env declares x86-64-v3, ptrace
        # refused the executable under the v2 profile, and KVM refused
        # the v3 auto had chosen before any loader ran, so neither
        # refusal matched a retry shape. Replay takes no image and
        # stays on the host.
        v2_direct = (
            cell["category"] in ["data-handling", "determinism-stress"] and
            cell["mode"] in ["verify", "chaos"] and
            cell["backend"] in ["kvm", "ptrace"] and
            cell.get("lane") != "privileged"
        )
        if v2_direct:
            if where != "local":
                fail("direct v2 cells route only locally for now: {} is {}".format(cell_id(cell), where))
            container = ""
            container_reason = ""
            reason = "runs in the bundle's v2 rootfs from the start, not on a host or RE worker"
        if guest_image:
            if where != "local":
                fail("guest_image_categories routes only local cells for now: {} is {}".format(cell_id(cell), where))
            container = ""
            container_reason = "runs inside the bundle's guest image for its category (guest_image_categories), not the pinned-root container"
            # The route reason names the same choice: these cells no longer
            # run in the pinned root, so the pinned-root route reason would lie.
            reason = "runs inside the bundle's guest image for its category, not on a host or RE worker"
        name = cell_slug(cell)
        env = {
            "HERMIT_E2E_CONTAINER": container,
            "HERMIT_E2E_CONTAINER_REASON": container_reason,
            "HERMIT_E2E_ROUTE": where,
            "HERMIT_E2E_ROUTE_REASON": reason,
        }
        if guest_image:
            if cell["category"] != "system-utils":
                fail("guest_image_categories has no image wired for category {} (only system-utils -> mini-crypto)".format(cell["category"]))
            env["HERMIT_E2E_GUEST_IMAGE"] = "mini-crypto"
        if v2_direct:
            env["HERMIT_E2E_V2_DIRECT"] = "1"
        if where == "local" and _requires_host_caps_here(cell, require_host_caps, require_host_caps_for):
            env["HERMIT_E2E_REQUIRE_HOST_CAPS"] = "1"
        if nonce:
            env["HERMIT_E2E_NONCE"] = nonce
        if epoch:
            env["HERMIT_EPOCH"] = epoch
        hermit_e2e_cell_test(
            name = name,
            runner = runner,
            args = [cell["test"], cell["mode"], cell["backend"]],
            bundle = bundle,
            env = env,
            labels = [
                "tpx-enable-artifact-reporting",
                "hermit_e2e",
                "hermit_e2e_route_" + where,
                "hermit_e2e_backend_" + cell["backend"],
            ]
            + (["hermit_e2e_container_" + container.replace("-", "_")] if container else [])
            + (["hermit_e2e_re_cpuid_faulting"] if re_properties else [])
            # No "heavyweight" here: CI reads it as job selection. A local
            # cell waits for its tracing slot in cell.sh instead.
            + labels,
            re_properties = re_properties,
            route = where,
        )
        by_route[where].append(":" + name)
        if stock_runner:
            # The stock public runner is a shell-test twin of the TPX cell:
            # cell-stock.py supplies the artifact protocol cell.sh expects
            # and maps its JSON claim onto this process's exit code. It
            # always executes on this host, whatever the TPX route says.
            stock_name = name + "-stock"
            stock_env = dict(env)
            stock_env["HERMIT_E2E_ROUTE"] = "local"
            stock_env["HERMIT_E2E_ROUTE_REASON"] = (
                "stock public runner executes on this host" +
                ("; TPX route was {}: {}".format(where, reason) if where != "local" and reason else "")
            )
            buck_sh_test(
                name = stock_name,
                test = "cell-stock.py",
                args = [
                    "--bundle",
                    "$(location {})".format(bundle),
                    "--artifact-root",
                    stock_artifact_root,
                    "--slug",
                    name,
                    cell["test"],
                    cell["mode"],
                    cell["backend"],
                ],
                env = stock_env,
                deps = [bundle],
                resources = ["cell.sh"],
                supports_test_execution_caching = False,
                labels = [
                    "hermit_e2e",
                    "hermit_e2e_stock",
                    "hermit_e2e_route_local",
                    "hermit_e2e_backend_" + cell["backend"],
                ] + (["hermit_e2e_container_" + container.replace("-", "_")] if container else []) + labels,
                test_rule_timeout_ms = 900000,
            )
            by_stock.append(":" + stock_name)
    native.test_suite(name = "all", tests = by_route["local"] + by_route["re"])
    native.test_suite(name = "re", tests = by_route["re"])
    native.test_suite(name = "local", tests = by_route["local"])
    if stock_runner:
        native.test_suite(name = "stock-local", tests = by_stock)
