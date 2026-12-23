- An image run with `--real-root-no-userns` is now refused by name
  before Hermit consults the local podman store, on every path that
  could reach it. The combination was always refused, because the
  image container still creates a user namespace, but the store came
  first often enough to matter: image resolution and exec-stop
  admission both read the image, and `hermit oci run --pull` would
  download an image for a run Hermit was always going to refuse. Host
  store state can't decide which error you see any more, and the flag
  still needs the built-in ptrace backend.
