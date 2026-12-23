{
  # Hermetic validate base image, stage 2 (OPT-IN; the default validate path is
  # unchanged).
  #
  # WHY NIX AND NOT JUST AN OCI DIGEST. A registry digest pins the ARTIFACT: if
  # the registry loses the blob, the image is gone and a validate run from a
  # month ago cannot be reproduced. A flake.lock pins the INPUTS, so the image
  # can be rebuilt from source at that lock even after third-party upgrades. A
  # receipt should name BOTH -- the digest for what ran, the lock for how to
  # rebuild it. See ci/hermetic/README.md for what a month-old rebuild actually
  # depends on staying available; the honest answer is not "nothing".
  #
  # WHAT THE IMAGE PINS, and why each is here rather than inherited from the host:
  #   * the Rust toolchain. `rust-toolchain.toml` pins an exact stable
  #     release, and this image must carry that same release or host and
  #     pinned-root validation silently use different compilers. Pinned
  #     here to the same exact stable.
  #   * the C/C++ toolchain and native development libraries. Measured on this
  #     project: host `gcc` defaulting to `-march=x86-64-v2` put SSE4.1 into a
  #     static glibc that the emulator did not advertise, and a missing
  #     `libunwind-ptrace` broke a pinned build that had the compiler right.
  #   * every system executable a manifest runs AS A HERMIT GUEST. These are not
  #     build dependencies -- they are the program under test. A different
  #     `openssl` or `sqlite3` is a different guest.

  # PIN POLICY: current when set, refreshed deliberately, never left to rot.
  # A pin by revision + narHash is what gives the rebuild-from-source property;
  # being CURRENT is a separate property, and the two are not in conflict. The
  # first version of this file pinned nixpkgs at 2024-12-30 while rust-overlay
  # was current, and nobody noticed for the whole life of the change, because
  # the Rust toolchain comes from the overlay so the stale half was invisible.
  # At that revision `pkgs.rustc` was 1.77.2, which cannot build this repo at
  # all -- 30 of its crates are edition 2024, which needs 1.85 or newer. That
  # made "could we drop rust-overlay and use nixpkgs' own Rust?" look answered
  # in the negative when it was not.
  #
  # Do NOT replace these with a branch name to keep them fresh. A branch is not
  # reproducible. Re-pin to a new revision as a reviewed change instead.
  inputs = {
    # nixos-unstable @ 2026-08-23, retained unchanged by the 1.100.0 repin:
    # the Rust toolchain comes from the overlay, so only the overlay had to
    # move, and holding nixpkgs still keeps the repin to one variable.
    # `pkgs.rustc` here is 1.95.0 on the 26.05 release branch and 1.97.1 on
    # unstable, so this revision can't supply the pinned compiler itself.
    nixpkgs.url = "github:NixOS/nixpkgs/56c02bc00adcf003215cc4bd996d6efaf4cff188";
    # oxalica/rust-overlay @ 2026-11-22, the revision the held 1.99.1
    # candidate evaluated against this nixpkgs pin. It already carries the
    # rustc 1.100.0 manifest, so the 1.100.0 repin reuses it rather than
    # also moving the overlay code; the previous pin (2026-08-24) predates
    # both releases. Overlay tip on 2026-12-22 was 89ad41d8.
    rust-overlay = {
      url = "github:oxalica/rust-overlay/5aa410a1df0e4e9c25f3818320651c2bddf66aff";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs = { self, nixpkgs, rust-overlay }:
    let
      system = "x86_64-linux";
      pkgs = import nixpkgs {
        inherit system;
        overlays = [ (import rust-overlay) ];
      };

      # Exact stable release, matching rust-toolchain.toml. Bumping this is a
      # reviewed change to the lock and the digest together, never a drift.
      rustToolchain = pkgs.rust-bin.stable."1.100.0".default.override {
        extensions = [ "rust-src" "rustfmt" "clippy" ];
      };

      # These are the exact versions used by the portable CI contract. The
      # pinned nixpkgs revision carries older releases (rust-script 0.34.0 and
      # cargo-nextest 0.9.72), so using those attributes directly would make an
      # offline run green under tools different from the ones CI selected.
      pinnedRustPlatform = pkgs.makeRustPlatform {
        cargo = rustToolchain;
        rustc = rustToolchain;
      };
      # Deterministic Rust builds (issue 5031): remap the build directory
      # out of panic/debug paths, force a single codegen unit and disable
      # incremental codegen so the binaries do not depend on the build
      # host's paths or parallelism. $PWD is the unpacked source root when
      # preBuild runs.
      deterministicRustFlags = ''
        export RUSTFLAGS="--remap-path-prefix=$PWD=/build/source -C codegen-units=1 -C incremental=false"
      '';
      rustScriptVersion = "0.36.0";
      rustScript = pinnedRustPlatform.buildRustPackage {
        pname = "rust-script";
        version = rustScriptVersion;
        src = pkgs.fetchFromGitHub {
          owner = "fornwall";
          repo = "rust-script";
          rev = rustScriptVersion;
          hash = "sha256-Bb8ULD2MmZiSW/Tx5vAAHv95OMJ0EdWgR+NFhBkTlDU=";
        };
        cargoHash = "sha256-kxnylNZ8FsaR2S1o/p7qtlaXsBLDNv2PsFye0rcf/+A=";
        preBuild = deterministicRustFlags;
        doCheck = false;
      };
      # 0.9.143 is the first release that fully understands Cargo 1.100's
      # build directory layout v2 (0.9.131 reads run/stdout but still puts
      # the wrong directory on the dylib search path); 0.9.100 silently
      # dropped build-script runtime environment from test processes.
      # Pin current, per the policy above; .config/nextest.toml carries
      # 0.9.151 as the minimum, for the grouped-test fix there.
      cargoNextestVersion = "0.9.154";
      cargoNextest = pinnedRustPlatform.buildRustPackage {
        pname = "cargo-nextest";
        version = cargoNextestVersion;
        src = pkgs.fetchFromGitHub {
          owner = "nextest-rs";
          repo = "nextest";
          rev = "cargo-nextest-${cargoNextestVersion}";
          hash = "sha256-D6jHantkfc6/EkpKVA1ityQlitmrKw+Erwgi4UaSG9w=";
        };
        cargoHash = "sha256-4lzcTkyeUUg98hGNuhnWhd7cWodlS3arqliZoDRvRYg=";
        preBuild = deterministicRustFlags;
        cargoBuildFlags = [ "-p" "cargo-nextest" ];
        cargoTestFlags = [ "-p" "cargo-nextest" ];
        # The pinned nixpkgs cargo-auditable predates Rust edition 2024.
        auditable = false;
      };

      # Keep the existing coreutils output unchanged. Nixpkgs omits arch from
      # that output; enable its real GNU implementation in a separate output
      # and expose only arch below.
      # coreutils-full uses the normal pinned stdenv; overriding coreutils
      # directly would pull its earlier compiler-bootstrap inputs into this build.
      archCoreutils = (pkgs.coreutils-full.override { minimal = true; }).overrideAttrs (previous: {
        configureFlags = previous.configureFlags
          ++ [ "--enable-install-program=arch,kill,uptime" ];
      });
      requiredGuestPaths = pkgs.lib.filter (path: path != "")
        (pkgs.lib.splitString "\n" (builtins.readFile ./guest-paths.txt));

      # These command fixtures are required by the existing strict test loops.
      # Reference only their pinned executables, preserving every existing /bin
      # provider while retaining the packages' runtime closures in the image.
      commandFixtureTools = {
        iostat = "${pkgs.sysstat}/bin/iostat";
        ip = "${pkgs.iproute2}/bin/ip";
        lsmod = "${pkgs.kmod}/bin/lsmod";
        mpstat = "${pkgs.sysstat}/bin/mpstat";
        numactl = "${pkgs.numactl}/bin/numactl";
        numastat = "${pkgs.numactl}/bin/numastat";
        pidstat = "${pkgs.sysstat}/bin/pidstat";
        sar = "${pkgs.sysstat}/bin/sar";
        ss = "${pkgs.iproute2}/bin/ss";
        # jdk_headless is in guestTools for its closure, but its /bin links
        # are not merged into the image root, so link the two compat rows'
        # programs explicitly.
        java = "${pkgs.jdk_headless}/bin/java";
        javac = "${pkgs.jdk_headless}/bin/javac";
        # The gcc wrapper in guestTools does not merge gcov into /bin; the
        # unwrapped compiler carries it.
        gcov = "${pkgs.gcc.cc}/bin/gcov";
      };
      commandFixtureLinks = pkgs.lib.concatStringsSep "\n" (pkgs.lib.mapAttrsToList
        (name: provider: ''
          if [ ! -f ${pkgs.lib.escapeShellArg provider} ] || [ ! -x ${pkgs.lib.escapeShellArg provider} ]; then
            echo ${pkgs.lib.escapeShellArg "missing executable pinned command fixture: ${name}"} >&2
            exit 1
          fi
          ln -sT ${pkgs.lib.escapeShellArg provider} ${pkgs.lib.escapeShellArg "bin/${name}"}
        '') commandFixtureTools);

      # Executables that the selected portable population runs as hermit guests.
      # This was re-audited mechanically from ci/expected-e2e-plan.json, each
      # selected manifest entry's requirements/program, and commands invoked by
      # shell fixtures. The second line supplies the previously missing lua, m4,
      # node, ssh-keygen, ruby, tclsh, uuidgen, mcookie, hexdump and ps.
      # curl is the guest of test.record_replay's
      # curl_recording_replays_offline_with_identical_logs, which finds it on
      # PATH (https://github.com/rrnewton/hermit/issues/3786). The root already
      # held libcurl as a dependency, but not the curl executable.
      guestTools = with pkgs; [
        bash coreutils diffutils findutils gnugrep gnused gawk
        openssl zstd gnutar gzip xz jq sqlite git perl python3 redis
        lua5_4 gnum4 nodejs openssh ruby tcl util-linux procps
        # The strict compatibility corpus (tests/e2e/manifests/compat.yaml)
        # runs in this root, so every program its rows name lives here, not
        # on the host. Measured marginal closure at the pinned nixpkgs
        # revision, 2026-10-30: the small packages below total about 23 MiB
        # unpacked; clang (1.4 GiB) and jdk_headless (567 MiB) are the rest.
        # crc32 is the perl Archive-Zip script, as it is on the host.
        bc cpio dos2unix file zip unzip wget gettext lsof cscope flex
        gnupatch attr acl time perlPackages.ArchiveZip libxml2.bin
        clang jdk_headless
        # The KVM SP1 Go os/exec cell runs the go toolchain as its guest; it
        # was the image's only missing toolchain (coordinator, 2026-11-01).
        go
        # These outputs are not implied by their runtime libraries.
        bzip2.bin curl.bin glibc.bin hostname
      ];

      # The CLI replay tests run GDB outside Hermit and execute Python commands.
      # Keep this test driver separate from guest and compiler dependencies.
      testTools = [ (pkgs.gdb.override { pythonSupport = true; }) ];

      # Native libraries need both their runtime and development outputs. A Nix
      # image does not populate FHS search paths, so the environment below makes
      # these exact pinned outputs visible to build scripts and the C compiler.
      # xz supplies liblzma. Nixpkgs' libunwind.pc lists `-llzma` in
      # Libs.private, and reverie-ptrace's build script asks pkg-config for
      # libunwind-ptrace's --static closure, so every link of a crate that
      # depends on reverie-ptrace names -llzma. The library was already in the
      # image closure (libunwind's runtime and dev outputs reference it) but
      # not on LIBRARY_PATH, which made the link fail with
      # `unable to find library -llzma`.
      # abseil-cpp, gtest and gbenchmark carry the C++ test dependencies of
      # the vendored gVisor syscall tests (third-party/gvisor-syscall-tests):
      # on the host they resolve through shim//third-party pkg-config system
      # libraries, so inside this image they must come from these pinned
      # packages instead. At this nixpkgs revision the GoogleTest and Google
      # Benchmark attributes are `gtest` and `gbenchmark`; their pkg-config
      # names are unchanged (gtest/gmock, benchmark, and the 23 absl_*
      # components the shim enumerates, all present in the dev outputs).
      # gbenchmark ships no `dev` output (headers and the static libraries
      # live in `out`), so the buildTools mapping below resolves the `dev`
      # output with a fallback instead of naming it directly.
      nativeLibs = with pkgs; [ libunwind elfutils zlib openssl xz abseil-cpp gtest gbenchmark ];
      # ⚠️ unixtools.xxd IS A BUILD DEPENDENCY, NOT A CONVENIENCE. e9patch's Makefile
      # generates two C sources by running `xxd -i` over its loader binaries
      # (Makefile:73 and :79). Without it the build dies at `Error 127` -- command not
      # found -- AFTER gcc, cmake and the whole C++ toolchain have already succeeded,
      # so the failure reads as a compiler problem and is not one. Measured
      # 2026-08-27: every other tool the build needs was already present; xxd was the
      # single omission, and it is absent from run-split-validate.sh's required-tool
      # list too, which is why nothing caught it before the build did.
      buildTools = with pkgs; [
        rustToolchain gcc binutils gnumake cmake pkg-config rustScript cargoNextest
        unixtools.xxd
      ] ++ nativeLibs ++ map (package: pkgs.lib.getOutput "dev" package) nativeLibs;
    in
    {
      # Composed mini-family images (groups.nix). Kept out of
      # `packages` and standard outputs so evaluating the monolith
      # `.#image` never forces groups evaluation (seat abort proof;
      # flake output checking forces standard outputs, measured).
      # Build as `.#hermeticImages.x86_64-linux.mini` etc. New
      # families edit only groups.nix, never this file again.
      hermeticImages.${system} = import ./groups.nix {
        inherit pkgs requiredGuestPaths archCoreutils;
      };
      packages.${system} = {
        image = pkgs.dockerTools.buildLayeredImage {
          name = "hermit-hermetic-validate";
          tag = "nix";
          # One content layer plus the customisation layer avoids nondeterministic
          # tie-breaking in dockerTools' automatic multi-layer partitioning.
          maxLayers = 2;
          # Fixed timestamp: a build whose output moves with the wall clock
          # cannot be checked for reproducibility.
          created = "1970-01-01T00:00:01Z";
          contents = guestTools ++ buildTools ++ testTools ++ [
            pkgs.dockerTools.binSh
            pkgs.dockerTools.usrBinEnv
            pkgs.dockerTools.caCertificates
          ];
          # A nix-built root is minimal: it has no FHS scratch directories at
          # all. Measured -- without this, `check-detcore-backend-abstraction.sh`
          # failed at `mktemp: failed to create directory via template
          # '/tmp/tmp.XXXXXXXXXX': No such file or directory`, and it failed in
          # the NEGATIVE CONTROL, so the lint reported itself untrustworthy
          # rather than passing vacuously. That is the good failure mode, but the
          # directories have to exist. Sticky-bit 1777 as on a normal system.
          extraCommands = ''
            mkdir -p tmp var/tmp usr/bin etc root lib64
            chmod 1777 tmp var/tmp
            chmod 0700 root
            printf 'root:x:0:0:root:/root:/bin/bash\nnobody:x:65534:65534:nobody:/nonexistent:/sbin/nologin\n' > etc/passwd
            printf 'root:x:0:\nnogroup:x:65534:\nnobody:x:65534:\n' > etc/group
            ln -s "${pkgs.glibc}/lib/ld-linux-x86-64.so.2" lib64/ld-linux-x86-64.so.2

            # Selected portable cells name these FHS paths literally. Nix
            # places their providers in /bin, while usrBinEnv creates only
            # /usr/bin/env; add exactly the audited compatibility paths.
            mkdir -p bin
            ln -s "${archCoreutils}/bin/arch" bin/arch
            # The compat corpus's uptime row uses `uptime -p`, which only
            # procps' uptime spells; coreutils' uptime (merged into /bin
            # above) has no -p. Point /bin/uptime at procps, as on the host.
            ln -sfnT "${pkgs.procps}/bin/uptime" bin/uptime
            # The compat corpus's clang must not become the build's compiler:
            # merged into /bin, the clang wrapper's cc/c++ win over gcc's, and
            # the SaBRe build (cc + CMake) then compiles with Clang and refuses
            # its own flags under -Werror. Keep /bin/cc and /bin/c++ on gcc, as
            # before the corpus moved in; clang stays available as clang.
            ln -sfnT "${pkgs.gcc}/bin/cc" bin/cc
            ln -sfnT "${pkgs.gcc}/bin/c++" bin/c++
            ${commandFixtureLinks}
            for path in ${pkgs.lib.escapeShellArgs requiredGuestPaths}; do
              command="''${path##*/}"
              if [ "$command" = nodejs ]; then command=node; fi
              mkdir -p ".''${path%/*}"
              ln -s "/bin/$command" ".''${path}"
            done
          '';
          config = {
            Env = [
              "PATH=/bin:/usr/bin"
              "HERMIT_RUST_SCRIPT_VERSION=${rustScriptVersion}"
              "HERMIT_CARGO_NEXTEST_VERSION=${cargoNextestVersion}"
              "PKG_CONFIG_PATH=${pkgs.lib.makeSearchPathOutput "dev" "lib/pkgconfig" nativeLibs}"
              "CPATH=${pkgs.lib.makeSearchPathOutput "dev" "include" nativeLibs}"
              "LIBRARY_PATH=${pkgs.lib.makeLibraryPath nativeLibs}"
              "SSL_CERT_FILE=/etc/ssl/certs/ca-bundle.crt"
              # The run is offline by construction; make a stray fetch fail loudly
              # rather than silently reach a network that a rebuild will not have.
              "CARGO_NET_OFFLINE=true"
            ];
            WorkingDir = "/src";
          };
        };

        # Convenience outputs, so version bumps can be inspected without
        # building the whole image.
        toolchain = rustToolchain;
        rust-script = rustScript;
        cargo-nextest = cargoNextest;
      };
    };
}
