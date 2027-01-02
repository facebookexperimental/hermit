- On the KVM backend, a guest's exec no longer reserves a second 3 GiB of host
  address space while it checks the new program. The launch refusal
  `kvm_address_space_limit` and the documentation now give the reservation as
  3 GiB for every guest process, and nothing more.
