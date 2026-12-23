- The pinned Rust toolchain moves to stable 1.100.0, the release the
  internal build already uses, and the hermetic validation image is
  rebuilt and repinned with it from two clean isolated Nix stores that
  agreed byte for byte. The five composed mini images didn't change.
