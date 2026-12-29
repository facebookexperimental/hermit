SUBMODULE_PROXY ?= $(shell command -v with-proxy 2>/dev/null)
SUBMODULE_GIT = $(SUBMODULE_PROXY) git
CARGO_PROXY ?= $(SUBMODULE_PROXY)
CARGO = $(CARGO_PROXY) cargo

# Data-only transport from validate's authenticated execution graph. A bare
# invocation retains the ordinary current-main check. Never expand the raw
# value as Make code, and do not export it to recursive fixture invocations.
override _VALIDATE_PIN_ARG :=
ifneq ($(origin VALIDATE_REVERIE_PIN_BASE_REF),undefined)
ifneq ($(origin VALIDATE_REVERIE_PIN_BASE_REF),command line)
$(error VALIDATE_REVERIE_PIN_BASE_REF requires an explicit command-line argument)
endif
override _VALIDATE_PIN_SHA := $(value VALIDATE_REVERIE_PIN_BASE_REF)
override _VALIDATE_PIN_NONHEX := $(subst 0,,$(subst 1,,$(subst 2,,$(subst 3,,$(subst 4,,$(subst 5,,$(subst 6,,$(subst 7,,$(subst 8,,$(subst 9,,$(subst a,,$(subst b,,$(subst c,,$(subst d,,$(subst e,,$(subst f,,$(_VALIDATE_PIN_SHA)))))))))))))))))
ifneq ($(_VALIDATE_PIN_NONHEX),)
$(error VALIDATE_REVERIE_PIN_BASE_REF requires a literal lowercase SHA)
endif
ifneq ($(shell printf '%s' '$(_VALIDATE_PIN_SHA)' | wc -c),40)
$(error VALIDATE_REVERIE_PIN_BASE_REF requires exactly 40 characters)
endif
override _VALIDATE_PIN_ARG := --base-ref '$(_VALIDATE_PIN_SHA)'
# undefine alone leaves GNU Make's command-line forwarding record intact.
# Remove only our validated exact assignment; keep all unrelated overrides.
ifneq ($(words $(filter VALIDATE_REVERIE_PIN_BASE_REF=$(_VALIDATE_PIN_SHA),$(MAKEOVERRIDES))),1)
$(error ambiguous VALIDATE_REVERIE_PIN_BASE_REF forwarding record)
endif
override MAKEOVERRIDES := $(filter-out VALIDATE_REVERIE_PIN_BASE_REF=$(_VALIDATE_PIN_SHA),$(MAKEOVERRIDES))
override undefine VALIDATE_REVERIE_PIN_BASE_REF
unexport _VALIDATE_PIN_SHA _VALIDATE_PIN_ARG _VALIDATE_PIN_NONHEX
endif
# Keep Cargo and nested native builds wide enough for high-core CI hosts without
# immediately saturating every hardware thread. Override on smaller shared hosts.
THIRD_PARTY_BUILD_JOBS ?= 64

# Hermit binary that validate-kvm below hands to test-harness as
# HERMIT_BIN. Override to run those cells against a prebuilt binary, e.g.
#   make validate-kvm HERMIT_DEBUG_BIN=/path/to/hermit
HERMIT_DEBUG_BIN ?= target/debug/hermit

.DEFAULT_GOAL := build

.PHONY: build install-deps install-hooks release-core prune-stale-release help checkout-all check-build-tools \
	install-build-tools check-submodules verify-submodules check-skill-discovery validate validate-plan \
	validate-self-test validate-timeout-layers-test lint lint-parent-checks lint-musl-detcore lint-script-tests fmt \
	validate-kvm validate-dbt validate-sabre validate-e9patch unsafe-census

build: prune-stale-release install-deps ## Build the development Hermit binary with first-party backends
	@echo 'make: building the hermit binary (dev profile, ptrace/kvm/liteinst)'
	@echo "make: cargo jobs=$(THIRD_PARTY_BUILD_JOBS) (host has $$(nproc) logical cores)"
	CARGO_BUILD_JOBS=$(THIRD_PARTY_BUILD_JOBS) $(CARGO) build --locked \
		-p hermit-run --features liteinst
	@bin=target/debug/hermit; \
		if [ -x "$$bin" ]; then \
			echo "make: BUILD OK -- $$bin (dev profile, ptrace/kvm/liteinst)"; \
		else \
			echo "make: BUILD INCOMPLETE -- cargo reported success but $$bin is absent" >&2; \
			exit 1; \
		fi

# `install-deps` is the "install everything this repo needs to build" entrypoint.
# It never installs system packages on its own: its transitive `check-build-tools`
# prerequisite fails, naming what is missing, unless the caller passes
# INSTALL_BUILD_TOOLS=1, the only switch that runs `install-build-tools` (which
# installs through sudo). Nothing in this Makefile sets that variable, so `make`,
# `make build` and `make install-deps` never escalate unless asked to.
install-deps: install-hooks check-submodules ## Build and stage the first-party LiteInst runtimes
	@echo 'make: building the first-party LiteInst runtimes (release profile)'
	@echo "make: cargo jobs=$(THIRD_PARTY_BUILD_JOBS) (host has $$(nproc) logical cores)"
	CARGO_BUILD_JOBS=$(THIRD_PARTY_BUILD_JOBS) $(CARGO) build --release --locked \
		-p detcore-liteinst -p hermit-install
	CARGO_BUILD_JOBS=$(THIRD_PARTY_BUILD_JOBS) $(CARGO_PROXY) target/release/stage-detcore-liteinst --source-copy target
	@echo 'make: first-party runtimes OK (release profile: detcore-liteinst, hermit-install)'

# Install this clone's git pre-commit hooks (core.hooksPath -> .githooks) so a
# fresh clone/worktree gets the BLOCKING local pin-consistency check plus the
# non-blocking forward-advance advisory without a manual step. An ancestral,
# monotonic pin may remain behind the live Reverie tip. core.hooksPath is
# per-repo local config (not tracked), so it must be set once per checkout;
# wiring it into install-deps is that step.
install-hooks: ## Install this checkout's git pre-commit hooks (Reverie pin policy)
	@./scripts/setup-hooks.sh

# A release build stamps the source revision into `hermit --version`; regular
# builds do not (see hermit-cli/build_support.rs, `HERMIT_STAMP_GIT_SHA`).
# It also maps CARGO_HOME and the toolchain's rust-src out of embedded source
# paths, then checks the binary carries none (scripts/release-path-remap.sh).
release-core: check-submodules ## Build the lean core-only release binary (ptrace/kvm)
	HERMIT_STAMP_GIT_SHA=1 scripts/release-path-remap.sh run $(CARGO) build --release --locked -p hermit-run
	scripts/release-path-remap.sh check "$${CARGO_TARGET_DIR:-target}/release/hermit"

# `make build` produces target/debug/hermit but never rebuilds an existing
# target/release/hermit. A release binary left over from an earlier
# `make release-core` (or from a different commit) is then STALE: the documented
# release smoke commands (README, docs/QEMU_BOOT.md, docs/SABRE_COMPATIBILITY.md)
# run `./target/release/hermit`, which exits 0 while silently testing old code.
# To make that impossible, `build` depends on this target, which REMOVES a stale
# release binary (rebuild-or-remove: rebuild explicitly with `make release-core`).
# "Current" means the embedded --version SHA equals HEAD's `git rev-parse
# --short=12` on a clean worktree with no `-dirty` marker, matching how
# `make release-core` stamps the binary. A dirty worktree can't be verified, so
# any existing release binary is treated as stale and removed. So is an
# unstamped binary (a plain `cargo build --release`, whose --version says
# `dev build`), because nothing in it names the commit it was built from.
prune-stale-release: ## Remove target/release/hermit if stale (not built from current HEAD/worktree)
	@bin=target/release/hermit; \
	if [ ! -x "$$bin" ]; then \
		echo "make: prune-stale-release: none present (no $$bin to prune)"; \
		exit 0; \
	fi; \
	head=$$(git rev-parse --short=12 HEAD 2>/dev/null || true); \
	ver=$$("$$bin" --version 2>/dev/null || true); \
	if [ -n "$$(git status --porcelain 2>/dev/null)" ]; then \
		reason="worktree has uncommitted changes"; \
	elif [ -n "$$head" ] && printf '%s' "$$ver" | grep -q "$$head" && ! printf '%s' "$$ver" | grep -q -- '-dirty'; then \
		echo "make: prune-stale-release: kept $$bin (built from current HEAD, worktree clean)"; \
		exit 0; \
	elif printf '%s' "$$ver" | grep -q 'dev build'; then \
		reason="unstamped '$$ver' cannot be checked against HEAD g$$head"; \
	else \
		reason="built from '$$ver', HEAD is g$$head"; \
	fi; \
	rm -f "$$bin"; \
	echo "make: removed stale $$bin ($$reason); run 'make release-core' to rebuild it" >&2

# Keep `validate` as an explicit .PHONY convenience target for the sole Rust
# validation entrypoint. The front door routes before anything compiles: inside
# a dev-hermit parent it refuses an agent toward `ci-hub validate-run` and runs
# a human's validate in place, off the record; it then starts scripts/validate.rs,
# whose first DAG node (pre.submodules) verifies the submodule pins (see --help).
# --all-unless-level makes the driver run the full suite unless ARGS names a
# level, so `make validate ARGS=--quick` runs quick; the driver's own parser
# decides what ARGS names.
validate: ## Run the full validation suite, or the level ARGS names (agents are routed to ci-hub; pass flags via ARGS)
	@./scripts/validate-front-door.sh -- --all-unless-level $(ARGS)

validate-plan: ## Print the boxed DAG plan (nodes, wall/CPU/memory caps, deps) without running it
	./scripts/validate.rs --show-plan $(ARGS)

validate-self-test: ## Run the validate driver's inert policy/quoting/corpus brackets
	./scripts/validate.rs --self-test

validate-timeout-layers-test: ## Live bracket for step/scope timeouts (requires systemd --user + cgroup v2)
	./ci/validate-timeout-layers-test.sh

check-skill-discovery: ## Verify Claude and stock Codex discover the same product skills
	./scripts/check-skill-discovery.rs

unsafe-census: verify-submodules ## Hold unsafe code to scripts/unsafe-baseline.txt, as CI's check.unsafe_census does
	./reverie/scripts/unsafe-census.rs --root . --exclude-dir ignored --landing-var HERMIT_LANDING_BRANCH check --base auto
	./reverie/scripts/unsafe-census.rs --root . --exclude-dir ignored compare-cargo-metadata
	cargo fetch --locked
	./reverie/scripts/unsafe-census.rs --root . --exclude-dir ignored compare-dep-info --skip-workspace 'liteinst-runtime-build=its build script builds and qualifies the LiteInst runtime in a nested build of its own (it needs HERMIT_LITEINST_STAGE and HERMIT_LITEINST_REVERIE_PIN and writes the staged runtime), which scripts/stage-liteinst-runtime.sh does for validation'

# `make lint` mirrors the lint portion of canonical local validation, so a
# developer can reproduce every lint failure locally before pushing. Cheap checks run first for
# fast feedback; the compile-heavy clippy pass and the networked Reverie-pin
# ancestry/monotonicity policy run last. The exact clippy/rustfmt invocations match
# ci/dag/validate.json's portable label (lint.clippy / lint.rustfmt).
#
# shellcheck runs at --severity=error: an enforceable floor that is clean on
# current main (0/122 tracked scripts fail at error level) while 24 still carry
# warning/style findings. Ratchet the severity down (warning -> style) as that
# debt is retired rather than blocking the target on it today.
# SPLIT INTO TWO PREREQUISITES so that CI can schedule the checkers as one node.
# `make lint` is unchanged for humans. The split exists because a single DAG node
# running the whole target would re-run `cargo clippy` -- a measured 300s in
# ci/dag/validate.json's lint.clippy hint -- a second time per validate, and would
# run it OUTSIDE ci/run-with-core-build.sh, which that node wraps it in.
# So lint-cargo holds exactly the two steps that already have byte-identical DAG
# nodes (lint.rustfmt, lint.clippy) and stays unscheduled here; lint-checks holds
# everything else and IS scheduled, as the single node check.lint_checks.
#
# ADD NEW CHECKERS TO lint-checks, NOT HERE. That is the whole point of the split:
# a checker added to lint-checks is exercised by local validation automatically, whereas the previous
# arrangement required someone to also hand-write a DAG node and six of the ten
# checkers in this target had no such node (measured 2026-08-25 at a5fef7ff7623).
lint: lint-checks lint-script-tests lint-cargo lint-parent-checks lint-musl-detcore ## Run the full lint suite matching CI (rustfmt, shellcheck, whitespace, clippy, rust-script unit tests, Reverie pin policy, nested lockfiles, record-version floor, musl Detcore compile)

# The one checker that needs the dev-hermit PARENT repository: the accept arm of the
# canonical ledger adapter contract drives the parent's real ci-hub/ledger/validate_rows.py.
# A bare Hermit checkout -- every GitHub-hosted runner, or a detached worktree under
# /tmp -- has no parent, so the arm is scheduled as its own DAG node,
# check.canonical_adapter_accept, in the `full` lane only (local validation, whose
# checkouts are nested under the parent). lint-checks runs everything else in that
# file and prints that the arm is not covered there. Run from a parentless checkout,
# this target exits 75 (NO RESULT) and make reports that as `Error 75`: the arm was
# not evaluated, which is neither a pass nor a lint failure.
lint-parent-checks: ## The lint checker that needs the dev-hermit parent (CI node check.canonical_adapter_accept, full lane only)
	python3 ./scripts/test_validate_stop_paths.py --canonical-adapter-accept-arm-only

# The musl compile check (cargo check -p hermit-detcore for x86_64-unknown-linux-musl)
# is a Cargo build, not a lint checker, so it is its own DAG node, check.musl_detcore,
# sized from its own measurement, and not part of lint-checks. `lint` still runs it,
# so a local `make lint` covers what CI runs. Without the musl std component the
# script exits 75 (NO RESULT) and make reports that as `Error 75`: the check was not
# evaluated, which is neither a pass nor a lint failure.
lint-musl-detcore: ## The musl hermit-detcore compile check (CI node check.musl_detcore)
	./ci/check-musl-detcore.sh

# The full stop-path checker is safe to run inside validation: it clears the outer
# HERMIT_VALIDATE_ACTIVE marker before launching fixtures, and every full-validate
# child enters the stop-test seam before admission or the DAG. The full run also
# exercises the final-status contract, so it replaces the narrower self-test here.
#
# ONE TARGET PER CHECKER, so `make -j` runs them concurrently. check.lint_checks
# runs `make -j8 -k -Otarget lint-checks` (ci/lint-checks-node.sh): measured
# 2026-10-04, the 47 lines took about 366 s serially, their CPU sum. A plain
# `make lint-checks` still runs them one at a time in the order listed. To add a
# checker, write a `lint-check-<name>:` target below and list it in
# LINT_CHECK_TARGETS. A target that is not listed is not run, and
# scripts/check-checker-scheduling.rs does not count it as scheduled. A target
# holds more than one line only when the lines must run in order: a self-test
# and then the real check of the same tool.
#
# ⚠️ Every checker must be safe to run concurrently with the others: no writes
# inside the checkout, no fixed /tmp paths or ports. lint-check-whitespace,
# lint-check-verify-submodules and check-checker-scheduling read the tree while
# the others run.
#
# ⚠️ Comments INSIDE these recipes must be TAB-indented. A comment at column 0 ends
# the recipe for scripts/check-checker-scheduling.rs, so every line after it would
# stop counting as scheduled.
LINT_CHECK_TARGETS := \
    lint-check-skill-discovery \
    lint-check-github-actions-triggers \
    lint-check-runner-trust \
    lint-check-docs-pages-contract \
    lint-check-pre-push-submodule-diagnosis \
    lint-check-doc-bare-urls \
    lint-check-syscall-pages \
    lint-check-private-workspace-refs \
    lint-check-pre-push-doc-bare-urls \
    lint-check-required-check-outcomes \
    lint-check-check-status-outcome \
    lint-check-check-outcome-adapter-authority \
    lint-check-authority-obtained-once \
    lint-check-compat-localhost-port \
    lint-check-compat-git-location \
    lint-check-run-pinned-tool \
    lint-check-git-dep-mirrors \
    lint-check-rust-deps-cache \
    lint-check-fill-git-mirrors \
    lint-check-validate-stop-paths \
    lint-check-merge-gate-policy \
    lint-check-configure-merge-gate-ruleset \
    lint-check-pr-status \
    lint-check-bisect-probe \
    lint-check-lint-checks-node \
    lint-check-assert-build-dependencies \
    lint-check-assert-test-dependencies \
    lint-check-image-provenance \
    lint-check-retry-fetch \
    lint-check-podman-graph-root \
    lint-check-apt-install-cached \
    lint-check-install-nextest \
    lint-check-build-tools-opt-in \
    lint-check-pinned-root-cache \
    lint-check-checker-scheduling \
    lint-check-early-artifact-gate \
    lint-check-validate-refusal-predicate \
    lint-check-validate-front-door \
    lint-check-audit-test-binary-registration \
    lint-check-shellcheck \
    lint-check-whitespace \
    lint-check-verify-submodules \
    lint-check-reverie-pin \
    lint-check-private-static-owned \
    lint-check-private-static-pipeline \
    lint-check-nested-lockfiles \
    lint-check-cargo-proxy \
    lint-check-cargo-lock-freshness \
    lint-check-cargo-lock-cochange \
    lint-check-record-version-floor \
    lint-check-known-gap-ledgers \
    lint-check-buck-reindeer-features \
    lint-check-buck-graph-drift \
    lint-check-core-review-protocol \
    lint-check-audit-test-binary-registration-test \
    lint-check-buck-e2e-ingest \
    lint-check-buck-e2e-stock \
    lint-check-buck-e2e-verdict \
    lint-check-buck-e2e-buckconfig-sources \
    lint-check-buck-measure \
    lint-check-buck-build-compare \
    lint-check-buck-e2e-cell \
    lint-check-buck-e2e-stage \
    lint-check-buck-e2e-stages \
    lint-check-guest-preload-gate \
    lint-check-engine-artifact-producer \
    lint-check-core-build \
    lint-check-conformance-test-counts \
    lint-check-recount-pins \
    lint-check-census-diff \
    lint-check-run-nextest-counted \
    lint-check-runner-guard \
    lint-check-no-sve \
    lint-check-detcore-backend-abstraction-test \
    lint-check-stage-detcore-liteinst \
    lint-check-changelog
.PHONY: lint-checks $(LINT_CHECK_TARGETS)
lint-checks: $(LINT_CHECK_TARGETS) ## The lint checkers CI schedules as one node (everything in `lint` except the two cargo passes)

lint-check-skill-discovery:
	./scripts/check-skill-discovery.rs

lint-check-github-actions-triggers:
	./scripts/check-github-actions-triggers.rs

lint-check-runner-trust:
	./scripts/check-runner-trust.sh --self-test

lint-check-docs-pages-contract:
	./scripts/docs-pages-contract.rs

lint-check-pre-push-submodule-diagnosis:
	./scripts/test-pre-push-submodule-diagnosis.sh

lint-check-doc-bare-urls:
	./scripts/check-doc-bare-urls.rs

lint-check-syscall-pages:
	./scripts/syscall-pages.rs check --committed

lint-check-private-workspace-refs:
	./scripts/check-private-workspace-refs.sh

lint-check-pre-push-doc-bare-urls:
	./scripts/test-pre-push-doc-bare-urls.sh

lint-check-required-check-outcomes:
	./scripts/test-required-check-outcomes.sh

lint-check-check-status-outcome:
	./scripts/test-check-status-outcome.sh

lint-check-check-outcome-adapter-authority:
	python3 ./scripts/test_check_outcome_adapter_authority.py

lint-check-authority-obtained-once:
	./scripts/test-authority-obtained-once.sh

lint-check-compat-localhost-port:
	bash ./tests/compat/real_compat_workload.sh --self-test-localhost-port

lint-check-compat-git-location:
	bash ./tests/compat/real_compat_workload.sh --self-test-git-location

lint-check-run-pinned-tool:
	./bootstrap/test-run-pinned-tool.sh

lint-check-git-dep-mirrors:
	./bootstrap/test-git-dep-mirrors.sh

lint-check-rust-deps-cache:
	./bootstrap/test-rust-deps-cache.sh

lint-check-fill-git-mirrors:
	./scripts/test-fill-git-mirrors.sh

lint-check-validate-stop-paths:
	python3 ./scripts/test_validate_stop_paths.py --exclude-canonical-adapter-accept-arm

lint-check-merge-gate-policy:
	./scripts/check-merge-gate-policy.sh

lint-check-configure-merge-gate-ruleset:
	./scripts/test-configure-merge-gate-ruleset.sh

lint-check-pr-status:
	python3 ./scripts/test_pr_status.py

lint-check-bisect-probe:
	./scripts/bisect-probe.rs --self-test

lint-check-lint-checks-node:
	./ci/lint-checks-node.sh --self-test

lint-check-assert-build-dependencies:
	./ci/hermetic/assert-build-dependencies.sh --self-test

lint-check-assert-test-dependencies:
	./ci/hermetic/assert-test-dependencies.sh --self-test

lint-check-image-provenance:
	./ci/hermetic/check-image-provenance.rs

lint-check-retry-fetch:
	./ci/hermetic/tests/test-retry-fetch.sh

lint-check-podman-graph-root:
	./ci/hermetic/tests/test-podman-graph-root.sh

lint-check-apt-install-cached:
	./ci/apt-install-cached-test.sh

lint-check-install-nextest:
	./ci/test-install-nextest.sh

lint-check-build-tools-opt-in:
	./scripts/test-build-tools-opt-in.sh

lint-check-pinned-root-cache:
	python3 ./ci/hermetic/run-in-pinned-root-cache-test.py

lint-check-checker-scheduling:
	./scripts/check-checker-scheduling.rs --self-test
	./scripts/check-checker-scheduling.rs

lint-check-early-artifact-gate:
	./ci/verify-early-hermit-e2e-artifact.sh --self-test

lint-check-validate-refusal-predicate:
	python3 ./scripts/check-validate-refusal-predicate.py --self-test
	python3 ./scripts/check-validate-refusal-predicate.py

lint-check-validate-front-door:
	./scripts/test-validate-front-door.sh

lint-check-audit-test-binary-registration:
	python3 ./ci/audit-test-binary-registration.py

lint-check-shellcheck:
	@sh_files="$$(git ls-files '*.sh' ':!:third-party/**')"; \
		if [ -z "$$sh_files" ]; then \
			echo 'lint: no tracked shell scripts to check'; \
		elif command -v shellcheck >/dev/null 2>&1; then \
			printf '%s\n' "$$sh_files" | xargs shellcheck --severity=error; \
		else \
			echo 'error: shellcheck is not installed (see https://www.shellcheck.net)' >&2; \
			exit 1; \
		fi

lint-check-whitespace:
	@git diff --check

lint-check-verify-submodules:
	./ci/verify-submodules.sh --self-test
	./ci/verify-submodules.sh

lint-check-reverie-pin:
	$(SUBMODULE_PROXY) ./ci/run-reverie-pin-check.sh $(_VALIDATE_PIN_ARG)

# The private-static producer controls, including the runtime source rows
# derived from this checkout's own H head and Reverie gitlink objects. -B and
# PYTHONDONTWRITEBYTECODE keep __pycache__ out of the checkout.
lint-check-private-static-owned:
	PYTHONDONTWRITEBYTECODE=1 python3 -B -m unittest discover -s hermit-install/private-static/owned -p 'test_*.py'

lint-check-private-static-pipeline:
	PYTHONDONTWRITEBYTECODE=1 python3 -B -m unittest discover -s hermit-install/private-static -p 'test_*.py'

lint-check-nested-lockfiles:
	$(SUBMODULE_PROXY) ./scripts/check-nested-lockfiles.rs

lint-check-cargo-proxy:
	./ci/hermetic/tests/test-cargo-proxy.sh

# Tier 1 of the two-tier Cargo.lock gate: full `cargo metadata --locked`
# (never --no-deps) on every OSS Cargo root. Also runs fail-fast as the
# pre.cargo_lock DAG node via ci/run-cargo-lock-check.sh; this target is
# the `make lint-checks` path.
lint-check-cargo-lock-freshness:
	$(SUBMODULE_PROXY) ./scripts/check-cargo-lock-freshness.rs

# Tier 2 (omission lint): a Cargo.toml change that leaves a lockfile
# stale is refused without that lockfile, judged by resolved-edge
# fingerprint so an edit no lock can record asks for no touch. The base is the change's PARENT (HEAD^ at the
# commit under test): against HEAD itself a clean CI checkout diffs
# empty and the lint could never fire (seat review of the first
# version). Locally HEAD^ also covers uncommitted work. There is no
# attach-a-signal escape; Tier 1 proves freshness separately.
lint-check-cargo-lock-cochange:
	./scripts/check-cargo-lock-cochange.rs --changed-from-git HEAD^

lint-check-record-version-floor:
	./scripts/check-record-version-floor.rs $(_VALIDATE_PIN_ARG)

# Every known-gap ledger (ci/manifest-plan/src/known_gaps.rs) against its suite and its own
# history: the ledger can only shrink, and a row added later carries a bound approval.
lint-check-known-gap-ledgers:
	./ci/kvm-gap-ledger.rs history

lint-check-buck-reindeer-features:
	./scripts/check-buck-reindeer-features.rs

lint-check-buck-graph-drift:
	./scripts/check-buck-graph-drift.rs

lint-check-core-review-protocol:
	./scripts/core-review-protocol-lint-test.sh

lint-check-audit-test-binary-registration-test:
	python3 ./ci/test_audit_test_binary_registration.py

lint-check-buck-e2e-ingest:
	python3 ./ci/test_buck_e2e_ingest.py

lint-check-buck-e2e-stock:
	python3 ./ci/test_buck_e2e_stock.py

lint-check-buck-e2e-verdict:
	python3 ./ci/test_buck_e2e_verdict.py

lint-check-buck-e2e-buckconfig-sources:
	./ci/buck-e2e/test-buckconfig-sources.sh

lint-check-buck-measure:
	python3 ./ci/test_buck_measure.py

lint-check-buck-build-compare:
	python3 ./ci/test_buck_build_compare.py

lint-check-buck-e2e-cell:
	python3 ./ci/test_buck_e2e_cell.py

lint-check-buck-e2e-stage:
	python3 ./ci/test_buck_e2e_stage.py

lint-check-buck-e2e-stages:
	python3 ./ci/test_buck_e2e_stages.py

lint-check-guest-preload-gate:
	python3 ./ci/test_guest_preload_gate.py
	python3 ./ci/test_packaged_detcore.py

lint-check-engine-artifact-producer:
	PYTHONDONTWRITEBYTECODE=1 python3 -B -m unittest discover -s inguest-engine/tests -p 'test_*.py'

lint-check-core-build:
	./ci/run-with-core-build-test.sh
	./ci/retry-on-compiler-crash.sh --self-test

lint-check-conformance-test-counts:
	./ci/conformance-test-counts.sh --self-test

lint-check-recount-pins:
	python3 ./ci/test_recount_pins.py

lint-check-census-diff:
	python3 ./ci/test_census_diff.py

# The counted Nextest runner's own self-test (fake nextest, the real CPU
# wrapper): typed counts, case selection, the census gate and refusals.
lint-check-run-nextest-counted:
	./ci/run-nextest-counted.sh --self-test

lint-check-runner-guard:
	python3 ./ci/test_runner_guard.py

lint-check-no-sve:
	rust-script --test ./scripts/check-no-sve.rs
	./scripts/check-no-sve.rs /bin/true

lint-check-detcore-backend-abstraction-test:
	./scripts/check-detcore-backend-abstraction-test.sh

lint-check-stage-detcore-liteinst:
	./ci/stage-detcore-liteinst-test.sh

lint-check-changelog:
	./scripts/changelog.rs check

# The unit tests carried by rust-script entrypoints are their own CI node,
# check.script_unit_tests, so they run beside lint-checks instead of inside its
# serial recipe: at d44bbbb79acd they were 890 of that node's 1194 seconds under
# its one-core CPU cap. The node runs this script directly, which is what keeps
# it reachable for scripts/check-checker-scheduling.rs.
lint-script-tests: ## Run the unit tests carried by rust-script entrypoints (CI node check.script_unit_tests)
	./scripts/run-script-tests.sh

lint-cargo: ## The two compile-heavy lint passes; CI runs these as lint.rustfmt and lint.clippy
	./scripts/cargo-fmt-pinned.rs --self-test
	./scripts/cargo-fmt-pinned.rs --workspace-members -- --check
	$(CARGO) clippy --workspace --all-targets --all-features -- -D warnings

# The formatter is the one ci/rustfmt-toolchain.toml pins, found and checked by
# scripts/cargo-fmt-pinned.rs exactly as lint.rustfmt finds it: never the stable
# compiler pin's rustfmt, which ignores rustfmt.toml's nightly-only options.
fmt: ## Format the root workspace with the pinned formatter (what lint.rustfmt checks)
	./scripts/cargo-fmt-pinned.rs --workspace-members

help: ## Show this help (the list of make targets)
	@awk 'BEGIN {FS = ":.*?## "} /^[a-zA-Z0-9_-]+:.*?## / {printf "  \033[36m%-18s\033[0m %s\n", $$1, $$2}' $(MAKEFILE_LIST)
	@printf '\nPer-backend validate targets run ONLY one backend'"'"'s compatibility\n'
	@printf 'corpus, for a tight per-backend iteration loop. Runtimes are approximate:\n'
	@printf '  validate-kvm       KVM manifest cells    (needs /dev/kvm)            not yet timed\n'
	@printf '  validate-dbt       external DynamoRIO owner (unavailable in core)\n'
	@printf '  validate-sabre     external patching owner (unavailable in core)\n'
	@printf '  validate-e9patch   external patching owner (unavailable in core)\n'
	@printf '\nThe full first-party suite is ./scripts/validate.rs --all (see ./scripts/validate.rs --help).\n'

# Detect the native build toolchain (cmake + a C and C++ compiler) that the
# third-party backends need. reverie-dbt's build.rs CMake-configures DynamoRIO
# roughly 30s into `cargo build`; when cmake or a compiler is absent that step
# fails to SPAWN cmake and panics with the cryptic "failed to configure
# DynamoRIO: No such file or directory (os error 2)" — an ENOENT on the cmake
# executable, not a missing source tree (a missing source instead makes cmake
# exit non-zero). Only a caller's explicit INSTALL_BUILD_TOOLS=1 runs
# `install-build-tools` (through sudo) first; otherwise every entrypoint,
# `make build` included, asserts only and fails fast naming the missing
# packages and that opt-in. On a warm box the tools are present and this is a
# no-op.
check-build-tools: ## Verify the native build toolchain (cmake + C/C++ compiler) is present
	@detect() { \
		miss=; \
		command -v cmake >/dev/null 2>&1 || miss="$$miss cmake"; \
		{ command -v cc >/dev/null 2>&1 || command -v gcc >/dev/null 2>&1 \
			|| command -v clang >/dev/null 2>&1; } \
			|| miss="$$miss C-compiler(cc/gcc/clang)"; \
		{ command -v c++ >/dev/null 2>&1 || command -v g++ >/dev/null 2>&1 \
			|| command -v clang++ >/dev/null 2>&1; } \
			|| miss="$$miss C++-compiler(c++/g++/clang++)"; \
		printf '%s' "$$miss"; \
	}; \
	missing="$$(detect)"; \
	if [ -n "$$missing" ] && [ "$(INSTALL_BUILD_TOOLS)" = 1 ]; then \
		$(MAKE) --no-print-directory install-build-tools; \
		missing="$$(detect)"; \
	fi; \
	if [ -n "$$missing" ]; then \
		apt=; dnf=; \
		case "$$missing" in *cmake*) apt=cmake; dnf=cmake;; esac; \
		case "$$missing" in *C-compiler*|*C++-compiler*) apt="$${apt:+$$apt }build-essential";; esac; \
		case "$$missing" in *C-compiler*) dnf="$${dnf:+$$dnf }gcc";; esac; \
		case "$$missing" in *C++-compiler*) dnf="$${dnf:+$$dnf }gcc-c++";; esac; \
		echo "error: required native build tool(s) not found on PATH:$$missing" >&2; \
		echo "  The DBT backend builds DynamoRIO from source with CMake; without" >&2; \
		echo "  these the build fails ~30s in with a cryptic \"failed to configure" >&2; \
		echo "  DynamoRIO: No such file or directory\". Install the missing package(s):" >&2; \
		echo "    Debian/Ubuntu: $$apt" >&2; \
		echo "    Fedora/RHEL:   $$dnf" >&2; \
		if [ "$(INSTALL_BUILD_TOOLS)" = 1 ]; then \
			echo "  INSTALL_BUILD_TOOLS=1 ran the installer, and they are still missing (see its warnings above)." >&2; \
		else \
			echo "  or rerun with INSTALL_BUILD_TOOLS=1 (for example 'make INSTALL_BUILD_TOOLS=1 build')," >&2; \
			echo "  which runs the installer with sudo. Nothing sets it for you." >&2; \
		fi; \
		exit 1; \
	fi; \
	echo "make: build tools OK -- cmake, a C compiler and a C++ compiler are all on PATH"

# Best-effort install of the native build toolchain via the platform package
# manager, through sudo. It runs only when the caller passes
# INSTALL_BUILD_TOOLS=1: check-build-tools calls it then, and a direct
# `make install-build-tools` without that opt-in refuses. Uses non-interactive
# sudo so it never hangs on a password prompt in an automated context; if
# privileges or a package manager are unavailable it warns and returns success,
# leaving check-build-tools to emit the actionable error.
install-build-tools: ## With INSTALL_BUILD_TOOLS=1 only: install cmake + a C/C++ toolchain through sudo and the package manager
	@if [ "$(INSTALL_BUILD_TOOLS)" != 1 ]; then \
		echo "install-build-tools: refused -- it installs system packages through sudo, so it runs only when the caller passes INSTALL_BUILD_TOOLS=1" >&2; \
		exit 1; \
	fi; \
	echo "install-build-tools: INSTALL_BUILD_TOOLS=1 -- installing the native build toolchain (cmake + C/C++ compiler)..."; \
		SUDO=; \
		if [ "$$(id -u)" != 0 ]; then \
			if command -v sudo >/dev/null 2>&1; then SUDO="sudo -n"; \
			else echo "warning: not root and sudo unavailable; cannot auto-install build tools" >&2; exit 0; fi; \
		fi; \
		if command -v apt-get >/dev/null 2>&1; then \
			$$SUDO apt-get update && $$SUDO apt-get install -y cmake build-essential \
				|| echo "warning: apt-get could not install build tools (insufficient privileges?)" >&2; \
		elif command -v dnf >/dev/null 2>&1; then \
			$$SUDO dnf install -y cmake gcc gcc-c++ make \
				|| echo "warning: dnf could not install build tools (insufficient privileges?)" >&2; \
		elif command -v yum >/dev/null 2>&1; then \
			$$SUDO yum install -y cmake gcc gcc-c++ make \
				|| echo "warning: yum could not install build tools (insufficient privileges?)" >&2; \
		else \
			echo "warning: no supported package manager (apt-get/dnf/yum) found; install cmake + a C/C++ compiler manually" >&2; \
		fi

checkout-all: check-build-tools ## Initialize every pinned submodule before builds and validation
	@before="$$($(SUBMODULE_GIT) submodule status --recursive 2>/dev/null || true)"; \
		$(SUBMODULE_GIT) submodule update --init --recursive; \
		inited="$$(printf '%s\n' "$$before" | grep -E '^-' | awk '{print $$2}' | tr '\n' ' ')"; \
		repaired="$$(printf '%s\n' "$$before" | grep -E '^[+U]' | awk '{print $$2}' | tr '\n' ' ')"; \
		if [ -n "$$inited" ] || [ -n "$$repaired" ]; then \
			[ -n "$$inited" ] && echo "make: checkout-all: INITIALIZED (were absent): $$inited"; \
			if [ -n "$$repaired" ]; then \
				echo "make: checkout-all: REPAIRED DRIFT (were at a different revision): $$repaired"; \
				echo "  this is a SILENT CORRECTION on the build path -- run 'make verify-submodules'"; \
				echo "  to see drift REFUSED instead of repaired."; \
			fi; \
		else \
			echo "make: checkout-all: nothing to initialize or repair (all submodules already at their pins)"; \
		fi

verify-submodules: ## Verify submodule pins without initializing or repairing them
	@SUBMODULE_GIT='$(SUBMODULE_GIT)' ./ci/verify-submodules.sh

check-submodules: checkout-all ## Initialize if needed, then verify (build path)
	@$(MAKE) --no-print-directory verify-submodules

# ---------------------------------------------------------------------------
# Per-backend validation targets.
#
# KVM uses the existing E2E manifest runner and its required cells. A KVM-only
# run has no ptrace reference for parity; compare retained logs from both sides.
# Retired third-party targets refuse here and name their maintained owners.
# ---------------------------------------------------------------------------

validate-kvm: check-submodules ## Run ONLY the KVM cells of the E2E manifests (needs /dev/kvm)
	@test -r /dev/kvm && test -w /dev/kvm || { echo 'validate-kvm: /dev/kvm is not readable and writable, so no KVM cell can run here' >&2; exit 1; }
	cargo build -p hermit-run
	cargo build -p hermit-manifest-plan --bin test-harness
	HERMIT_BIN=$(abspath $(HERMIT_DEBUG_BIN)) target/debug/test-harness run --backend kvm

validate-dbt: ## Refuse the retired core DBT route and name its maintained owner
	@echo 'validate-dbt: DynamoRIO validation is owned by https://github.com/rrnewton/hermit-dynamorio; invoke its maintained static frontend and CI catalog' >&2
	@exit 2

validate-sabre: ## Refuse the retired core SaBRe route and name its maintained owner
	@echo 'validate-sabre: SaBRe validation is owned by https://github.com/rrnewton/hermit-3rdparty-patching; invoke its maintained static frontend and CI catalog' >&2
	@exit 2

validate-e9patch: ## Refuse the retired core e9patch route and name its maintained owner
	@echo 'validate-e9patch: e9patch validation is owned by https://github.com/rrnewton/hermit-3rdparty-patching; invoke its maintained preprocess-to-ptrace frontend and CI catalog' >&2
	@exit 2
