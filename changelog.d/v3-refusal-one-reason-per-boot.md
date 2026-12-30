- Two Hermit builds with the same x86-64-v3 probe code now report the same
  reason when one host refuses `--cpu-profile x86-64-v3`. Each build used to
  measure for itself, so on one boot the first could report an
  interrupt-counter calibration failure and the second an unstable XINUSE.
  Whichever is decided first is now reused by both for up to an hour. No
  check or limit changed, and a calibration failure is still a refusal.
