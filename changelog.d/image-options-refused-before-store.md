- A run whose options an OCI image cannot honour is refused before Hermit
  identifies the image, so it never probes podman, pulls an image or
  materializes a rootfs for a run one of those options refused. The
  refusal now answers on a host without an image store too. An option
  combination that's invalid for reasons unrelated to the image can
  still be refused after the image is identified.
