- A captured in-guest LiteInst run that ends in a fail-closed policy refusal
  now forwards what the guest wrote first, on `--backend=liteinst` and
  `--backend=in-guest-trap` alike, which brings it level with ptrace. The
  runtime writes its own fatal diagnostic to the guest's stderr, so a
  verification refused for missing statistics previously couldn't say why
  the guest died; it now shows that line before the refusal. The exit
  status and the no-result verify report don't change, and an ordinary
  backend failure still forwards nothing.
