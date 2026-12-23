- The pinned test runner moves to cargo-nextest 0.9.154, with 0.9.151
  as the declared minimum. The old 0.9.100 didn't understand Cargo
  1.100's build directory layout, so it silently dropped build-script
  environment from test processes and couldn't list tests that link a
  dylib dependency. The hermetic validation image is rebuilt and
  repinned from two clean isolated Nix stores that agreed byte for
  byte, and the DAG fallback and CI workflows install the same version.
  The five composed mini images didn't change.
