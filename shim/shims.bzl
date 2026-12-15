# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is dual-licensed under either the MIT license found in the
# LICENSE-MIT file in the root directory of this source tree or the Apache
# License, Version 2.0 found in the LICENSE-APACHE file in the root directory
# of this source tree. You may select, at your option, one of the
# above-listed licenses.

load("@bazel_skylib//lib:paths.bzl", "paths")
load("@prelude//utils:buckconfig.bzl", "read_bool")
load("@prelude//utils:selects.bzl", "selects")
# @lint-ignore-every FBCODEBZLADDLOADS

load("@prelude//utils:type_defs.bzl", "is_dict", "is_list", "is_select", "is_tuple")
load("@shim//build_defs:auto_headers.bzl", "AutoHeaders", "get_auto_headers")
load("@shim//build_defs/lib:oss.bzl", "translate_macros", "translate_target")

prelude = native

_C_SOURCE_EXTS = (".c",)

_CPP_SOURCE_EXTS = (
    ".cc",
    ".cpp",
)

_SOURCE_EXTS = _C_SOURCE_EXTS + _CPP_SOURCE_EXTS

# These header suffixes are used to logically group C/C++ source (e.g.
# `foo/Bar.cpp`) with headers with the following suffixes (e.g. `foo/Bar.h` and
# `foo/Bar-inl.tcc`), such that the source provides all implementation for
# methods/classes declared in the headers.
#
# This is important for a couple reasons:
# 1) Automatic dependencies: Tooling can use this property to automatically
#    manage TARGETS dependencies by extracting `#include` references in sources
#    and looking up the rules which "provide" them.
# 2) Modules: This logical group can be combined into a standalone C/C++ module
#    (when such support is available).
_HEADER_SUFFIXES = (
    ".h",
    ".hpp",
    ".tcc",
    "-inl.h",
    "-inl.hpp",
    "-inl.tcc",
    "-defs.h",
    "-defs.hpp",
    "-defs.tcc",
)

CPP_UNITTEST_DEPS = [
    "shim//third-party/googletest:cpp_unittest_main",
]
CPP_FOLLY_UNITTEST_DEPS = [
    "gh_facebook_folly//folly/test/common:test_main_lib",
    "gh_facebook_folly//folly/ext/buck2:test_ext",
]

def _get_headers_from_sources(srcs):
    """
    Return the headers likely associated with the given sources

    Args:
        srcs: A list of strings representing files or build targets

    Returns:
        A list of header files corresponding to the list of sources. These files are
        validated to exist based on glob()
    """
    split_srcs = [
        paths.split_extension(src_filename)
        for src_filename in [_get_src_filename(src) for src in srcs]
        if "//" not in src_filename and not src_filename.startswith(":")
    ]

    # For e.g. foo.cpp grab a glob on foo.h, foo-inl.h, etc
    headers = [base + header_ext for base, ext in split_srcs if ext in _SOURCE_EXTS for header_ext in _HEADER_SUFFIXES]

    # Avoid a warning for an empty glob pattern if there are no headers.
    return glob(headers) if headers else []

def _get_src_filename(src):
    """
    Return filename from a potentilly tuple value entry in srcs attribute
    """

    if is_tuple(src):
        s, _ = src
        return s
    return src

def _update_headers_with_src_headers(src_headers, out_headers):
    """
    Helper function to update raw headers with headers from srcs
    """
    src_headers = list(src_headers.difference(out_headers))

    # Looks simple, right? But if a header is explicitly added in, say, a
    # dictionary mapping, we want to make sure to keep the original mapping
    # and drop the F -> F mapping
    if is_list(out_headers):
        out_headers.extend(sorted(src_headers))
    else:
        # Let it throw AttributeError if update() can't be found neither
        out_headers.update({k: k for k in src_headers})
    return out_headers

def prebuilt_cpp_library(name, headers = None, linker_flags = None, private_linker_flags = None, **kwargs):
    prelude.prebuilt_cxx_library(name = name, exported_headers = headers, exported_linker_flags = linker_flags, linker_flags = private_linker_flags, **kwargs)

def cpp_library(
    name,
    deps = [],
    srcs = [],
    external_deps = [],
    exported_deps = [],
    exported_external_deps = [],
    undefined_symbols = None,
    visibility = ["PUBLIC"],
    auto_headers = None,
    modular_headers = None,
    labels = None,
    linker_flags = None,
    private_linker_flags = None,
    exported_linker_flags = None,
    headers = None,
    private_headers = None,
    propagated_pp_flags = (),
    feature = None,
    preferred_linkage = None,
    **kwargs,
):
    base_path = native.package_name()
    oss_depends_on_folly = read_bool("oss_depends_on", "folly", False)
    header_base_path = base_path
    if oss_depends_on_folly and header_base_path.startswith("folly"):
        header_base_path = header_base_path.replace("folly/", "", 1)

    _unused = (undefined_symbols, modular_headers, labels, propagated_pp_flags, feature, preferred_linkage)  # @unused
    if headers == None:
        headers = []
    if labels != None and "oss_dependency" in labels:
        if oss_depends_on_folly:
            headers = [item.replace("//:", "//folly:") if item == "//:folly-config.h" else item for item in headers]
    if is_select(srcs) and auto_headers == AutoHeaders.SOURCES:
        # Validate `srcs` and `auto_headers` before the config check
        fail(
            "//{}:{}: `select` srcs cannot support AutoHeaders.SOURCES".format(base_path, name),
        )
    auto_headers = get_auto_headers(auto_headers)
    if auto_headers == AutoHeaders.SOURCES and not is_select(srcs):
        src_headers = set(_get_headers_from_sources(srcs))
        if private_headers:
            src_headers = src_headers.difference(set(private_headers))

        headers = selects.apply(
            headers,
            partial(_update_headers_with_src_headers, src_headers),
        )
    if not is_select(linker_flags):
        linker_flags = linker_flags or []
        linker_flags = list(linker_flags)
        if exported_linker_flags != None:
            linker_flags += exported_linker_flags
    prelude.cxx_library(
        name = name,
        srcs = _fix_cxx_sources(srcs),
        deps = _fix_deps(deps + external_deps_to_targets(external_deps)),
        exported_deps = _fix_deps(exported_deps + external_deps_to_targets(exported_external_deps)),
        visibility = visibility,
        preferred_linkage = "static",
        exported_headers = _fix_cxx_sources(headers),
        headers = _fix_cxx_sources(private_headers) if private_headers else private_headers,
        exported_linker_flags = linker_flags,
        linker_flags = private_linker_flags,
        header_namespace = header_base_path,
        **kwargs,
    )

def cpp_unittest(
    name,
    deps = [],
    external_deps = [],
    visibility = ["PUBLIC"],
    supports_static_listing = None,
    allocator = None,
    owner = None,
    labels = None,
    emails = None,
    extract_helper_lib = None,
    compiler_specific_flags = None,
    default_strip_mode = None,
    resources = {},
    test_main = None,
    versions = None,
    network_access = None,
    **kwargs,
):
    _unused = (
        supports_static_listing,
        allocator,
        owner,
        labels,
        emails,
        extract_helper_lib,
        compiler_specific_flags,
        default_strip_mode,
        versions,
        network_access,
    )  # @unused
    if test_main != None:
        deps = deps + [test_main]
    elif read_bool("oss", "folly_cxx_tests", True):
        deps = deps + CPP_FOLLY_UNITTEST_DEPS
    else:
        deps = deps + CPP_UNITTEST_DEPS

    prelude.cxx_test(
        name = name,
        deps = _fix_deps(deps + external_deps_to_targets(external_deps)),
        visibility = visibility,
        resources = _fix_resources(resources),
        **_fix_cxx_kwargs(kwargs),
    )

def cpp_binary(
    name,
    deps = [],
    external_deps = [],
    visibility = ["PUBLIC"],
    dlopen_enabled = None,
    compiler_specific_flags = None,
    allocator = None,
    modules = None,
    overridden_link_style = None,
    **kwargs,
):
    _unused = (dlopen_enabled, compiler_specific_flags, allocator, modules)  # @unused

    # fbcode's cpp_binary takes a binary's link style as
    # `overridden_link_style` (it has no `link_style`); the prelude's
    # cxx_binary calls it `link_style`.
    if overridden_link_style != None:
        kwargs = kwargs | {"link_style": overridden_link_style}

    # Internal macros accept None for an empty list.
    deps = (deps or []) + external_deps_to_targets(external_deps or [])
    prelude.cxx_binary(name = name, deps = _fix_deps(deps), visibility = visibility, **_fix_cxx_kwargs(kwargs))

def java_binary(name, jar_style = None, runtime = None, *args, **kwargs):
    _unused = (jar_style, runtime)  # @unused
    return prelude.java_binary(name = name, *args, **kwargs)

# fbcode gives every rust_library and rust_binary an implicit `<name>-unittest`
# target unless `unittests = False`. Build the same test here, from the same
# sources plus test_srcs, so the open-source build does not silently lose it.
def _inline_unittest(
    name, kwargs, deps, edition, rustc_flags, test_deps, test_env, test_rustc_flags, test_srcs, test_labels, test_run_env, mapped_srcs = None, named_deps = None
):
    test_kwargs = {
        "crate": kwargs.get("crate") or name.replace("-", "_"),
        "deps": deps + _fix_deps(test_deps or []),
        "edition": edition,
        "env": (kwargs.get("env") or {}) | (_translate_env(test_env) or {}),
        "labels": test_labels or [],
        "run_env": _translate_env(test_run_env) or {},
        "rustc_flags": rustc_flags + (test_rustc_flags or []),
        "srcs": kwargs.get("srcs", []) + (test_srcs or []),
        "visibility": ["PUBLIC"],
    }
    for attr in ("crate_root", "features", "resources", "target_compatible_with"):
        if kwargs.get(attr) != None:
            test_kwargs[attr] = kwargs[attr]
    if mapped_srcs:
        test_kwargs["mapped_srcs"] = mapped_srcs
    if named_deps:
        test_kwargs["named_deps"] = named_deps
    prelude.rust_test(name = name + "-unittest", **test_kwargs)

# Internal BUCK files limit some libraries to Linux with
# compatible_with = ["ovr_config//os:linux-arm64", "ovr_config//os:linux-x86_64"].
# Here the ovr_config cell is the prelude, whose os package has no
# linux-x86_64, so that label maps to this shim's own config_setting.
_COMPATIBLE_WITH_LABELS = {
    "ovr_config//os:linux-x86_64": "gh_facebook_buck2_shims_meta//os:linux-x86_64",
}

# Rewrites kwargs["compatible_with"] in place.
def _fix_compatible_with(kwargs):
    compatible_with = kwargs.get("compatible_with")
    if is_list(compatible_with):
        kwargs["compatible_with"] = [_COMPATIBLE_WITH_LABELS.get(label, label) for label in compatible_with]

def rust_library(
    name,
    edition = None,
    rustc_flags = [],
    deps = [],
    named_deps = None,
    compile_env = None,
    test_deps = None,
    test_env = None,
    test_compile_env = None,
    autocargo = None,
    unittests = None,
    mapped_srcs = {},
    cpp_deps = None,
    cxx_bridge = None,
    test_rustc_flags = None,
    test_srcs = None,
    test_labels = None,
    test_run_env = None,
    visibility = ["PUBLIC"],
    # Meta's build adds a Miri-interpreted `<name>-unittest-miri` test; the
    # open-source build has no Miri toolchain and builds none.
    unittests_miri = None,
    **kwargs,
):
    _unused = (autocargo, visibility, cpp_deps, cxx_bridge, unittests_miri)  # @unused
    deps = _fix_deps(deps)
    mapped_srcs = _maybe_select_map(mapped_srcs, _fix_mapped_srcs)
    if named_deps:
        # Internal BUCK files alias a dependency's crate this way; dropping
        # the argument would drop the dependency itself.
        kwargs["named_deps"] = _maybe_select_map(named_deps, _fix_named_deps)
    _fix_compatible_with(kwargs)
    if compile_env:
        kwargs["env"] = _translate_env(compile_env)

    # Reset visibility because internal and external paths are different.
    visibility = ["PUBLIC"]

    prelude.rust_library(
        name = name,
        edition = edition or _default_rust_edition(),
        rustc_flags = rustc_flags + [_CFG_BUCK_BUILD],
        deps = deps,
        visibility = visibility,
        mapped_srcs = mapped_srcs,
        **kwargs,
    )
    if unittests != False and not kwargs.get("proc_macro"):
        _inline_unittest(
            name,
            kwargs,
            deps,
            edition or _default_rust_edition(),
            rustc_flags + [_CFG_BUCK_BUILD],
            test_deps,
            test_compile_env or test_env,
            test_rustc_flags,
            test_srcs,
            test_labels,
            test_run_env,
            mapped_srcs = mapped_srcs,
            named_deps = kwargs.get("named_deps"),
        )

def rust_binary(
    name,
    edition = None,
    rustc_flags = [],
    deps = [],
    autocargo = None,
    unittests = None,
    allocator = None,
    default_strip_mode = None,
    compile_env = None,
    test_deps = None,
    test_env = None,
    test_compile_env = None,
    test_labels = None,
    test_srcs = None,
    test_run_env = None,
    test_rustc_flags = None,
    visibility = ["PUBLIC"],
    # As for `rust_library`.
    unittests_miri = None,
    **kwargs,
):
    _unused = (allocator, default_strip_mode, autocargo, unittests_miri)  # @unused
    deps = _fix_deps(deps or [])
    if compile_env:
        kwargs["env"] = compile_env

    # @lint-ignore BUCKLINT: avoid "Direct usage of native rules is not allowed."
    prelude.rust_binary(
        name = name,
        edition = edition or _default_rust_edition(),
        rustc_flags = rustc_flags + [_CFG_BUCK_BUILD],
        deps = deps,
        visibility = visibility,
        **_fix_rust_labels(kwargs),
    )
    if unittests != False:
        _inline_unittest(
            name,
            kwargs,
            deps,
            edition or _default_rust_edition(),
            rustc_flags + [_CFG_BUCK_BUILD],
            test_deps,
            test_compile_env or test_env,
            test_rustc_flags,
            test_srcs,
            test_labels,
            test_run_env,
            # _fix_rust_labels above has already translated both in kwargs.
            mapped_srcs = kwargs.get("mapped_srcs"),
            named_deps = kwargs.get("named_deps"),
        )

def rust_unittest(name, edition = None, rustc_flags = [], deps = [], visibility = ["PUBLIC"], autocargo = None, allocator = None, compile_env = None, **kwargs):
    # As in rust_binary: autocargo describes an internal Cargo manifest, and
    # allocator = "malloc" asks fbcode for the system allocator, which is the
    # only one here.
    _unused = (autocargo, allocator)  # @unused
    deps = _fix_deps(deps or [])
    if compile_env:
        kwargs["env"] = compile_env

    prelude.rust_test(
        name = name,
        edition = edition or _default_rust_edition(),
        rustc_flags = rustc_flags + [_CFG_BUCK_BUILD],
        deps = deps,
        visibility = visibility,
        **_fix_rust_labels(kwargs),
    )

def _fix_rust_labels(kwargs):
    """Translate the labels internal BUCK files pass to a Rust rule outside
    `deps`: aliased dependencies, mapped sources, resources, and targets named
    inside the macros of its environment variables."""
    if kwargs.get("named_deps"):
        kwargs["named_deps"] = _maybe_select_map(kwargs["named_deps"], _fix_named_deps)
    if kwargs.get("mapped_srcs"):
        kwargs["mapped_srcs"] = _maybe_select_map(kwargs["mapped_srcs"], _fix_mapped_srcs)
    if kwargs.get("resources"):
        kwargs["resources"] = _fix_resources(kwargs["resources"])
    for attr in ("env", "run_env"):
        if kwargs.get(attr):
            kwargs[attr] = _translate_env(kwargs[attr])
    return kwargs

def _translate_env(env):
    """`env` with the targets named inside the macros of its values translated,
    for every environment a Rust rule or its implicit unittest receives:
    `compile_env` (as `env`), `run_env`, `test_compile_env` (or `test_env`) and
    `test_run_env`. A select() is passed through untranslated."""
    if not env or is_select(env):
        return env
    return {k: translate_macros(v) for (k, v) in env.items()}

def rust_protobuf_library(
    name,
    srcs,
    build_script,
    protos = None,  # Pass a list of files. They'll be placed in the cwd. Prefer using proto_srcs.
    deps = None,
    test_deps = None,
    doctests = True,
    build_env = None,
    proto_srcs = None,
    crate_name = None,
):  # Use a proto_srcs() target, path is exposed as BUCK_PROTO_SRCS.
    _rust_protobuf_library(
        name,
        srcs,
        build_script,
        "buck2_protoc_dev",
        "0.14",
        protos,
        [
            "fbsource//third-party/rust:tonic",
            "fbsource//third-party/rust:tonic-prost",
        ]
        + (deps or []),
        test_deps,
        doctests,
        build_env,
        proto_srcs,
        crate_name,
    )

    native.alias(
        name = name,
        actual = ":" + name + "_prost",
        visibility = ["PUBLIC"],
    )

def _rust_protobuf_library(
    name,
    srcs,
    build_script,
    buck2_protoc_dev,
    prost_version,
    protos,  # Pass a list of files. They'll be placed in the cwd. Prefer using proto_srcs.
    deps,
    test_deps,
    doctests,
    build_env,
    proto_srcs,
    crate_name,
):  # Use a proto_srcs() target, path is exposed as BUCK_PROTO_SRCS.
    versioned_prost_target = {
        "0.14": "prost",
    }[prost_version]
    build_name = name + "-build-" + versioned_prost_target
    proto_name = name + "-proto-" + versioned_prost_target

    rust_binary(
        name = build_name,
        srcs = [build_script],
        crate_root = build_script,
        deps = [
            "//buck2/app/buck2_protoc_dev:" + buck2_protoc_dev,
        ],
    )

    build_env = build_env or {}
    build_env.update({
        "PROTOC": "$(exe shim//third-party/proto:protoc)",
        "PROTOC_INCLUDE": "$(location shim//third-party/proto:google_protobuf)",
    })
    if proto_srcs:
        build_env["BUCK_PROTO_SRCS"] = "$(location {})".format(proto_srcs)

    prelude.genrule(
        name = proto_name,
        srcs = (protos or [])
        + [
            "shim//third-party/proto:google_protobuf",
        ],
        out = ".",
        cmd = "$(exe :" + build_name + ")",
        env = build_env,
    )

    new_deps = [
        {
            "0.14": "fbsource//third-party/rust:prost",
        }[prost_version]
    ] + (deps or [])

    rust_library(
        name = name + "_" + versioned_prost_target,
        crate = crate_name or name,
        srcs = srcs,
        doctests = doctests,
        env = {
            # This is where prost looks for generated .rs files
            "OUT_DIR": "$(location :{})".format(proto_name),
        },
        named_deps = {
            "generated_prost_target": ":{}".format(proto_name),
        },
        deps = new_deps,
        test_deps = test_deps,
        rustc_flags = ["-Aunused-crate-dependencies"],
    )

ProtoSrcsInfo = provider(fields = ["srcs"])

def _proto_srcs_impl(ctx):
    srcs = {src.basename: src for src in ctx.attrs.srcs}
    for dep in ctx.attrs.deps:
        for src in dep[ProtoSrcsInfo].srcs:
            if src.basename in srcs:
                fail("Duplicate src:", src.basename)
            srcs[src.basename] = src
    out = ctx.actions.copied_dir(ctx.attrs.name, srcs, has_content_based_path = False)
    return [DefaultInfo(default_output = out), ProtoSrcsInfo(srcs = srcs.values())]

proto_srcs = rule(
    impl = _proto_srcs_impl,
    attrs = {
        "deps": attrs.list(attrs.dep(), default = []),
        "srcs": attrs.list(attrs.source(), default = []),
    },
)

def ocaml_binary(name, deps = [], visibility = ["PUBLIC"], **kwargs):
    deps = _fix_deps(deps)

    prelude.ocaml_binary(name = name, deps = deps, visibility = visibility, **kwargs)

_CFG_BUCK_BUILD = "--cfg=buck_build"

def _maybe_select_map(v, mapper):
    if is_select(v):
        return select_map(v, mapper)
    return mapper(v)

def _fix_mapped_srcs(xs: dict[str, str]):
    # For reasons, this is source -> file path, which is the opposite of what
    # it should be.
    return {translate_target(k): v for (k, v) in xs.items()}

def _fix_named_deps(xs: dict[str, str]):
    return {k: translate_target(v) for (k, v) in xs.items()}

def _fix_cxx_source(src):
    # A label (possibly by its internal path) or a file in this package; a
    # (source, flags) pair keeps its flags.
    if is_tuple(src):
        return (_fix_cxx_source(src[0]),) + src[1:]
    if "//" in src or src.startswith(":"):
        return translate_target(src)
    return src

def _fix_cxx_sources(srcs):
    """Translate the labels among C/C++ sources or headers given as a list,
    a dict (path -> source) or a select of either."""
    if is_select(srcs):
        return select_map(srcs, _fix_cxx_sources)
    if is_dict(srcs):
        return {k: _fix_cxx_source(v) for (k, v) in srcs.items()}
    return [_fix_cxx_source(src) for src in srcs]

def _fix_cxx_kwargs(kwargs):
    for attr in ("srcs", "headers"):
        if kwargs.get(attr):
            kwargs[attr] = _fix_cxx_sources(kwargs[attr])
    return kwargs

def _fix_deps(xs):
    if is_select(xs):
        return select_map(xs, lambda child_targets: _fix_deps(child_targets))
    return map(translate_target, xs)

def _fix_resources(resources):
    if is_list(resources):
        return [translate_target(r) for r in resources]

    if is_dict(resources):
        return {k: translate_target(v) for k, v in resources.items()}

    fail("Unexpected type {} for resources".format(type(resources)))

def _default_rust_edition():
    package = native.package_name()

    # Parse buckconfig entries in the following form:
    #
    #     [rust]
    #     default_edition = 2024
    #     default_edition:buck2 = 2021
    #     default_edition:buck2/dice = 2024
    #
    if package:
        split = package.split("/")
        for i in range(len(split)):
            parent_directory = "/".join(split[: len(split) - i])
            edition = read_config("rust", "default_edition:" + parent_directory)
            if edition != None:
                return edition

    return read_config("rust", "default_edition")

def thrift_library(name, thrift_srcs, languages, deps = [], py_base_module = None, rust_deps = [], thrift_rust_options = [], **kwargs):
    for l in languages:
        if False:
            pass
        else:
            print("FIXME(buck2-shims-meta): unsupported thrift language: {}".format(l))

# Do a nasty conversion of e.g. ("supercaml", None, "ocaml-dev") to
# 'fbcode//third-party-buck/platform010/build/supercaml:ocaml-dev'
# (which will then get mapped to `shim//third-party/ocaml:ocaml-dev`).
def external_dep_to_target(t):
    if type(t) == type(()):
        return "fbcode//third-party-buck/platform010/build/{}:{}".format(t[0], t[2])
    else:
        return "fbcode//third-party-buck/platform010/build/{}:{}".format(t, t)

def external_deps_to_targets(ts):
    return [external_dep_to_target(t) for t in ts]
