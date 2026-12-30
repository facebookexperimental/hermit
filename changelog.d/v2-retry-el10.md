- On a host whose C library needs x86-64-v3, validation cells whose backend
  refuses that profile now retry inside the x86-64-v2 rootfs instead of
  repeating the refused configuration. The retry gate previously recognized
  only a loader aborting on the v2 CPU, and this refusal happens before any
  loader runs, so KVM cells on such hosts errored with no comparison at all.
