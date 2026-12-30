/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! The shared host-fact v3 harness hook's unit tests, in their own
//! binary: tests/common is included by every integration binary, so
//! unit tests living there are listed by every binary that includes
//! it (which the deadline_slice_cap KVM gap ledger refuses: its
//! listed tests must be exactly its own source's). Here they
//! compile and list exactly once. Shared code is reached through
//! hermit_test, the single load of common/hermit_binary.rs below.

#[path = "common/hermit_binary.rs"]
mod hermit_test;

/// Hermit's stderr for two refused runs: an FPU-reload XINUSE refusal reused
/// from another Hermit process, with admission's host suffix, and an
/// interrupt-counter calibration refusal.
#[cfg(test)]
mod captured {
    // Captured byte for byte from a CI run on a refusing Intel host.
    pub const XINUSE_RECORD: &str = "\
HERMIT_POLICY_REFUSAL class=policy-refusal
Error: --cpu-profile x86-64-v3 refused: XINUSE is not stable across a host FPU reload: XSTATE_BV 0x2e5 against 0x2e7, first difference at save-area byte 512 (case XrstorInit of component 1, peer DirtyPkruDiffers, MXCSR 0x3f80) (reused refusal: measured by another Hermit process on this host 3s ago and reused for up to 60s instead of measuring again) (host CPU GenuineIntel family 0x6 model 0x8f stepping 0x8, microcode 0x2b000620 on cpu0)
     > Hermit refused the run: a fail-closed policy stopped it before completion. This is not a hermit failure; the refusal reason is above.
";
    /// The same refusal in its fresh form: the sharing that
    /// produced the reuse marker is removed, so the captured
    /// record itself is rejected outright now and this form is
    /// what a refusing host produces today.
    pub const XINUSE_RECORD_FRESH: &str = "\
HERMIT_POLICY_REFUSAL class=policy-refusal
Error: --cpu-profile x86-64-v3 refused: XINUSE is not stable across a host FPU reload: XSTATE_BV 0x2e5 against 0x2e7, first difference at save-area byte 512 (case XrstorInit of component 1, peer DirtyPkruDiffers, MXCSR 0x3f80) (host CPU GenuineIntel family 0x6 model 0x8f stepping 0x8, microcode 0x2b000620 on cpu0)
     > Hermit refused the run: a fail-closed policy stopped it before completion. This is not a hermit failure; the refusal reason is above.
";
    pub const CALIBRATION_RECORD: &str = "\
HERMIT_POLICY_REFUSAL class=policy-refusal
Error: --cpu-profile x86-64-v3 refused: the interrupt-counter calibration on CPU 0 did not finish in 100 spins: 0 clean spins saw 0 local-timer interrupts (need 190), 100 were switched out or faulted (452 involuntary and 0 voluntary context switches and 1 page faults in all), and 0 spent over 30% of their interval reading /proc/interrupts
     > Hermit refused the run: a fail-closed policy stopped it before completion. This is not a hermit failure; the refusal reason is above.
";
}

#[cfg(test)]
mod host_fact_v3_tests {
    use crate::captured::CALIBRATION_RECORD;
    use crate::captured::XINUSE_RECORD;
    use crate::captured::XINUSE_RECORD_FRESH;
    use crate::hermit_test::host_fact_v3::*;

    fn refused(reason: &str) -> String {
        format!(
            "HERMIT_POLICY_REFUSAL class=policy-refusal\n\
             Error: --cpu-profile x86-64-v3 refused: {reason}\n"
        )
    }

    #[test]
    fn host_fact_forms_qualify() {
        for reason in [
            "XINUSE is not stable across a host FPU reload: XSTATE_BV \
             0x2fd against 0x2ff, first difference at save-area byte 512",
            "XINUSE is not stable across a host FPU reload: XSTATE_BV \
             0x2e5 against 0x2e7, first difference at save-area byte 512",
            "XINUSE is not stable across a host FPU reload: XSTATE_BV \
             0xff against 0x2ff, first difference at save-area byte 512",
            "XCR0 0x802e7 enables components the XINUSE probe does not \
             cover (it covers 0x2ff)",
            "XCR0 0x3 does not enable x87, SSE and AVX, which x86-64-v3 needs",
            "XCR0 0x67 enables only some of the AVX-512 components",
            "XCR0 0x2ef enables only some of the MPX components",
            "XCR0 0x2ff enables MPX but CPUID leaf 0xD leaves no room \
             for BNDREGS and BNDCSR in the probe's save area",
            "XCR0 0x2ff enables PKRU but the kernel has not enabled \
             protection keys for it",
            "Linux 5.14 predates the 5.16 xstate queries the profile \
             answers from",
            // The detailed fresh form, with admission's
            // host-naming suffix appended.
            "XINUSE is not stable across a host FPU reload: XSTATE_BV \
             0x2fd against 0x2ff, first difference at save-area byte 512 \
             (case XrstorInit of component 1, peer DirtyPkruDiffers, \
             MXCSR 0x3f80) (host CPU Intel, microcode 0x7002b01 on cpu0)",
        ] {
            assert_eq!(
                host_fact_refusal(Some(122), &refused(reason)),
                Some(reason),
                "{reason}"
            );
        }
    }

    #[test]
    fn transient_refusals_never_qualify() {
        for reason in [
            "the interrupts-taken counter failed calibration: the counter saw 232",
            // A reused calibration refusal stays transient: reuse
            // covers every measured refusal, host facts or not.
            "the interrupts-taken counter failed calibration: the \
             counter saw 232 interrupts but the CPU took only 220 in \
             all (reused refusal: measured by another Hermit process \
             on this host 56s ago and reused for up to 60s instead of \
             measuring again)",
            // A reuse line without an original reason fails closed.
            "(reused refusal: measured by another Hermit process on \
             this host 1s ago and reused for up to 60s instead of \
             measuring again)",
            // A malformed reuse marker fails closed too.
            "XINUSE is not stable across a host FPU reload: XSTATE_BV \
             0x2fd against 0x2ff (reused refusal: measured by another process)",
            // A well-formed reuse marker is likewise no longer a
            // producer form.
            "XINUSE is not stable across a host FPU reload: XSTATE_BV \
             0x2fd against 0x2ff (reused refusal: measured by another \
             Hermit process on this host 3s ago and reused for up to \
             60s instead of measuring again)",
            // The decided marker in a non-leading position never
            // qualifies: only a leading-prefix match may classify.
            "calibration trouble: the interrupts-taken counter \
             failed calibration: counter disagreement: the counter \
             saw 312 interrupts but the CPU took only 237 in all",
            // The FPU-reload lead in a non-leading position likewise.
            "a wrapper quoting XINUSE is not stable across a host \
             FPU reload: XSTATE_BV 0x2fd against 0x2ff",
            "XINUSE is not stable across repetitions: the reference image changed",
            "XINUSE is not stable across a hypervisor exit: XSTATE_BV 0x2fd",
            "XCR0 changed during admission (0x2ff, then 0x2e7)",
            "the XINUSE probe did not finish within 120 seconds",
        ] {
            assert_eq!(
                host_fact_refusal(Some(122), &refused(reason)),
                None,
                "{reason}"
            );
        }
    }

    #[test]
    fn burst_replay_recorded_reuse_forms_no_longer_qualify() {
        mod burst {
            // Verbatim v3 refusal reasons recorded 2026-11-22 on a
            // refusing host (8321HC, family 6 model 85, microcode
            // 0x7002b01; calibration rows also from the 0x2000065
            // host): every FPU-reload reason must qualify, every
            // calibration reason must not.
            pub const BURST_FPU_REASONS: &[&str] = &[
                "XINUSE is not stable across a host FPU reload: XSTATE_BV 0x2fd against 0x2ff, first difference at save-area byte 512 (case XrstorInit of component 1, peer DirtyPkruDiffers, MXCSR 0x3f80) (reused refusal: measured by another Hermit process on this host 51s ago and reused for up to 60s instead of measuring again)",
                "XINUSE is not stable across a host FPU reload: XSTATE_BV 0x2fd against 0x2ff, first difference at save-area byte 512 (case XrstorInit of component 1, peer DirtyPkruDiffers, MXCSR 0x3f80) (reused refusal: measured by another Hermit process on this host 51s ago and reused for up to 60s instead of measuring again)",
                "XINUSE is not stable across a host FPU reload: XSTATE_BV 0x2fd against 0x2ff, first difference at save-area byte 512 (case XrstorInit of component 1, peer DirtyPkruDiffers, MXCSR 0x3f80) (reused refusal: measured by another Hermit process on this host 52s ago and reused for up to 60s instead of measuring again)",
                "XINUSE is not stable across a host FPU reload: XSTATE_BV 0x2fd against 0x2ff, first difference at save-area byte 512 (case XrstorInit of component 1, peer DirtyPkruDiffers, MXCSR 0x3f80) (reused refusal: measured by another Hermit process on this host 52s ago and reused for up to 60s instead of measuring again)",
                "XINUSE is not stable across a host FPU reload: XSTATE_BV 0x2fd against 0x2ff, first difference at save-area byte 512 (case XrstorInit of component 1, peer DirtyPkruDiffers, MXCSR 0x3f80) (reused refusal: measured by another Hermit process on this host 52s ago and reused for up to 60s instead of measuring again)",
                "XINUSE is not stable across a host FPU reload: XSTATE_BV 0x2fd against 0x2ff, first difference at save-area byte 512 (case XrstorInit of component 1, peer DirtyPkruDiffers, MXCSR 0x3f80) (reused refusal: measured by another Hermit process on this host 54s ago and reused for up to 60s instead of measuring again)",
                "XINUSE is not stable across a host FPU reload: XSTATE_BV 0x2fd against 0x2ff, first difference at save-area byte 512 (case XrstorInit of component 1, peer DirtyPkruDiffers, MXCSR 0x3f80) (reused refusal: measured by another Hermit process on this host 54s ago and reused for up to 60s instead of measuring again)",
                "XINUSE is not stable across a host FPU reload: XSTATE_BV 0x2fd against 0x2ff, first difference at save-area byte 512 (case XrstorInit of component 1, peer DirtyPkruDiffers, MXCSR 0x3f80)",
                "XINUSE is not stable across a host FPU reload: XSTATE_BV 0x2fd against 0x2ff, first difference at save-area byte 512 (case XrstorInit of component 1, peer DirtyPkruDiffers, MXCSR 0x3f80) (reused refusal: measured by another Hermit process on this host 1s ago and reused for up to 60s instead of measuring again)",
                "XINUSE is not stable across a host FPU reload: XSTATE_BV 0x2fd against 0x2ff, first difference at save-area byte 512 (case XrstorInit of component 1, peer DirtyPkruDiffers, MXCSR 0x3f80) (reused refusal: measured by another Hermit process on this host 1s ago and reused for up to 60s instead of measuring again)",
                "XINUSE is not stable across a host FPU reload: XSTATE_BV 0x2fd against 0x2ff, first difference at save-area byte 512 (case XrstorInit of component 1, peer DirtyPkruDiffers, MXCSR 0x3f80) (reused refusal: measured by another Hermit process on this host 1s ago and reused for up to 60s instead of measuring again)",
                "XINUSE is not stable across a host FPU reload: XSTATE_BV 0x2fd against 0x2ff, first difference at save-area byte 512 (case XrstorInit of component 1, peer DirtyPkruDiffers, MXCSR 0x3f80) (reused refusal: measured by another Hermit process on this host 1s ago and reused for up to 60s instead of measuring again)",
                "XINUSE is not stable across a host FPU reload: XSTATE_BV 0x2fd against 0x2ff, first difference at save-area byte 512 (case XrstorInit of component 1, peer DirtyPkruDiffers, MXCSR 0x3f80)",
                "XINUSE is not stable across a host FPU reload: XSTATE_BV 0x2fd against 0x2ff, first difference at save-area byte 512 (case XrstorInit of component 1, peer DirtyPkruDiffers, MXCSR 0x3f80) (reused refusal: measured by another Hermit process on this host 48s ago and reused for up to 60s instead of measuring again)",
                "XINUSE is not stable across a host FPU reload: XSTATE_BV 0x2fd against 0x2ff, first difference at save-area byte 512 (case XrstorInit of component 1, peer DirtyPkruDiffers, MXCSR 0x3f80) (reused refusal: measured by another Hermit process on this host 48s ago and reused for up to 60s instead of measuring again)",
                "XINUSE is not stable across a host FPU reload: XSTATE_BV 0x2fd against 0x2ff, first difference at save-area byte 512 (case XrstorInit of component 1, peer DirtyPkruDiffers, MXCSR 0x3f80) (reused refusal: measured by another Hermit process on this host 49s ago and reused for up to 60s instead of measuring again)",
                "XINUSE is not stable across a host FPU reload: XSTATE_BV 0x2fd against 0x2ff, first difference at save-area byte 512 (case XrstorInit of component 1, peer DirtyPkruDiffers, MXCSR 0x3f80) (reused refusal: measured by another Hermit process on this host 50s ago and reused for up to 60s instead of measuring again)",
                "XINUSE is not stable across a host FPU reload: XSTATE_BV 0x2fd against 0x2ff, first difference at save-area byte 512 (case XrstorInit of component 1, peer DirtyPkruDiffers, MXCSR 0x3f80) (reused refusal: measured by another Hermit process on this host 51s ago and reused for up to 60s instead of measuring again)",
                "XINUSE is not stable across a host FPU reload: XSTATE_BV 0x2fd against 0x2ff, first difference at save-area byte 512 (case XrstorInit of component 1, peer DirtyPkruDiffers, MXCSR 0x3f80) (reused refusal: measured by another Hermit process on this host 52s ago and reused for up to 60s instead of measuring again)",
                "XINUSE is not stable across a host FPU reload: XSTATE_BV 0x2fd against 0x2ff, first difference at save-area byte 512 (case XrstorInit of component 1, peer DirtyPkruDiffers, MXCSR 0x3f80) (reused refusal: measured by another Hermit process on this host 53s ago and reused for up to 60s instead of measuring again)",
                "XINUSE is not stable across a host FPU reload: XSTATE_BV 0x2fd against 0x2ff, first difference at save-area byte 512 (case XrstorInit of component 1, peer DirtyPkruDiffers, MXCSR 0x3f80) (reused refusal: measured by another Hermit process on this host 53s ago and reused for up to 60s instead of measuring again)",
                "XINUSE is not stable across a host FPU reload: XSTATE_BV 0x2fd against 0x2ff, first difference at save-area byte 512 (case XrstorInit of component 1, peer DirtyPkruDiffers, MXCSR 0x3f80) (reused refusal: measured by another Hermit process on this host 54s ago and reused for up to 60s instead of measuring again)",
                "XINUSE is not stable across a host FPU reload: XSTATE_BV 0x2fd against 0x2ff, first difference at save-area byte 512 (case XrstorInit of component 1, peer DirtyPkruDiffers, MXCSR 0x3f80) (reused refusal: measured by another Hermit process on this host 55s ago and reused for up to 60s instead of measuring again)",
                "XINUSE is not stable across a host FPU reload: XSTATE_BV 0x2fd against 0x2ff, first difference at save-area byte 512 (case XrstorInit of component 1, peer DirtyPkruDiffers, MXCSR 0x3f80) (reused refusal: measured by another Hermit process on this host 56s ago and reused for up to 60s instead of measuring again)",
                "XINUSE is not stable across a host FPU reload: XSTATE_BV 0x2fd against 0x2ff, first difference at save-area byte 512 (case XrstorInit of component 1, peer DirtyPkruDiffers, MXCSR 0x3f80) (reused refusal: measured by another Hermit process on this host 57s ago and reused for up to 60s instead of measuring again)",
                "XINUSE is not stable across a host FPU reload: XSTATE_BV 0x2fd against 0x2ff, first difference at save-area byte 512 (case XrstorInit of component 1, peer DirtyPkruDiffers, MXCSR 0x3f80) (reused refusal: measured by another Hermit process on this host 58s ago and reused for up to 60s instead of measuring again)",
                "XINUSE is not stable across a host FPU reload: XSTATE_BV 0x2fd against 0x2ff, first difference at save-area byte 512 (case XrstorInit of component 1, peer DirtyPkruDiffers, MXCSR 0x3f80) (reused refusal: measured by another Hermit process on this host 59s ago and reused for up to 60s instead of measuring again)",
                "XINUSE is not stable across a host FPU reload: XSTATE_BV 0x2fd against 0x2ff, first difference at save-area byte 512 (case XrstorInit of component 1, peer DirtyPkruDiffers, MXCSR 0x3f80)",
                "XINUSE is not stable across a host FPU reload: XSTATE_BV 0x2fd against 0x2ff, first difference at save-area byte 512 (case XrstorInit of component 1, peer DirtyPkruDiffers, MXCSR 0x3f80)",
                "XINUSE is not stable across a host FPU reload: XSTATE_BV 0x2fd against 0x2ff, first difference at save-area byte 512 (case XrstorInit of component 1, peer DirtyPkruDiffers, MXCSR 0x3f80)",
                "XINUSE is not stable across a host FPU reload: XSTATE_BV 0x2fd against 0x2ff, first difference at save-area byte 512 (case XrstorInit of component 1, peer DirtyPkruDiffers, MXCSR 0x3f80)",
                "XINUSE is not stable across a host FPU reload: XSTATE_BV 0x2fd against 0x2ff, first difference at save-area byte 512 (case XrstorInit of component 1, peer DirtyPkruDiffers, MXCSR 0x3f80)",
                "XINUSE is not stable across a host FPU reload: XSTATE_BV 0x2fd against 0x2ff, first difference at save-area byte 512 (case XrstorInit of component 1, peer DirtyPkruDiffers, MXCSR 0x3f80)",
                "XINUSE is not stable across a host FPU reload: XSTATE_BV 0x2fd against 0x2ff, first difference at save-area byte 512 (case XrstorInit of component 1, peer DirtyPkruDiffers, MXCSR 0x3f80)",
                "XINUSE is not stable across a host FPU reload: XSTATE_BV 0x2fd against 0x2ff, first difference at save-area byte 512 (case XrstorInit of component 1, peer DirtyPkruDiffers, MXCSR 0x3f80)",
                "XINUSE is not stable across a host FPU reload: XSTATE_BV 0x2fd against 0x2ff, first difference at save-area byte 512 (case XrstorInit of component 1, peer DirtyPkruDiffers, MXCSR 0x3f80)",
                "XINUSE is not stable across a host FPU reload: XSTATE_BV 0x2fd against 0x2ff, first difference at save-area byte 512 (case XrstorInit of component 1, peer DirtyPkruDiffers, MXCSR 0x3f80)",
                "XINUSE is not stable across a host FPU reload: XSTATE_BV 0x2fd against 0x2ff, first difference at save-area byte 512 (case XrstorInit of component 1, peer DirtyPkruDiffers, MXCSR 0x3f80)",
                "XINUSE is not stable across a host FPU reload: XSTATE_BV 0x2fd against 0x2ff, first difference at save-area byte 512 (case XrstorInit of component 1, peer DirtyPkruDiffers, MXCSR 0x3f80)",
                "XINUSE is not stable across a host FPU reload: XSTATE_BV 0x2fd against 0x2ff, first difference at save-area byte 512 (case XrstorInit of component 1, peer DirtyPkruDiffers, MXCSR 0x3f80)",
                "XINUSE is not stable across a host FPU reload: XSTATE_BV 0x2fd against 0x2ff, first difference at save-area byte 512 (case XrstorInit of component 1, peer DirtyPkruDiffers, MXCSR 0x3f80) (reused refusal: measured by another Hermit process on this host 12s ago and reused for up to 60s instead of measuring again)",
            ];
            pub const BURST_CAL_REASONS: &[&str] = &[
                "the interrupts-taken counter failed calibration: the counter saw 232 interrupts but the CPU took only 220 in all (reused refusal: measured by another Hermit process on this host 56s ago and reused for up to 60s instead of measuring again)",
                "the interrupts-taken counter failed calibration: the counter saw 233 interrupts but the CPU took only 222 in all",
                "the interrupts-taken counter failed calibration: the counter saw 263 interrupts but the CPU took only 252 in all (reused refusal: measured by another Hermit process on this host 25s ago and reused for up to 60s instead of measuring again)",
                "the interrupts-taken counter failed calibration: the counter saw 263 interrupts but the CPU took only 252 in all (reused refusal: measured by another Hermit process on this host 26s ago and reused for up to 60s instead of measuring again)",
                "the interrupts-taken counter failed calibration: the counter saw 263 interrupts but the CPU took only 252 in all (reused refusal: measured by another Hermit process on this host 27s ago and reused for up to 60s instead of measuring again)",
                "the interrupts-taken counter failed calibration: the counter saw 263 interrupts but the CPU took only 252 in all (reused refusal: measured by another Hermit process on this host 28s ago and reused for up to 60s instead of measuring again)",
                "the interrupts-taken counter failed calibration: the counter saw 263 interrupts but the CPU took only 252 in all (reused refusal: measured by another Hermit process on this host 29s ago and reused for up to 60s instead of measuring again)",
                "the interrupts-taken counter failed calibration: the counter saw 263 interrupts but the CPU took only 252 in all (reused refusal: measured by another Hermit process on this host 30s ago and reused for up to 60s instead of measuring again)",
                "the interrupts-taken counter failed calibration: the counter saw 263 interrupts but the CPU took only 252 in all (reused refusal: measured by another Hermit process on this host 31s ago and reused for up to 60s instead of measuring again)",
                "the interrupts-taken counter failed calibration: the counter saw 263 interrupts but the CPU took only 252 in all (reused refusal: measured by another Hermit process on this host 32s ago and reused for up to 60s instead of measuring again)",
                "the interrupts-taken counter failed calibration: the counter saw 263 interrupts but the CPU took only 252 in all (reused refusal: measured by another Hermit process on this host 33s ago and reused for up to 60s instead of measuring again)",
                "the interrupts-taken counter failed calibration: the counter saw 263 interrupts but the CPU took only 252 in all (reused refusal: measured by another Hermit process on this host 34s ago and reused for up to 60s instead of measuring again)",
                "the interrupts-taken counter failed calibration: the counter saw 263 interrupts but the CPU took only 252 in all (reused refusal: measured by another Hermit process on this host 35s ago and reused for up to 60s instead of measuring again)",
                "the interrupts-taken counter failed calibration: the counter saw 263 interrupts but the CPU took only 252 in all (reused refusal: measured by another Hermit process on this host 36s ago and reused for up to 60s instead of measuring again)",
                "the interrupts-taken counter failed calibration: the counter saw 263 interrupts but the CPU took only 252 in all (reused refusal: measured by another Hermit process on this host 37s ago and reused for up to 60s instead of measuring again)",
                "the interrupts-taken counter failed calibration: the counter saw 263 interrupts but the CPU took only 252 in all (reused refusal: measured by another Hermit process on this host 38s ago and reused for up to 60s instead of measuring again)",
                "the interrupts-taken counter failed calibration: the counter saw 263 interrupts but the CPU took only 252 in all (reused refusal: measured by another Hermit process on this host 39s ago and reused for up to 60s instead of measuring again)",
                "the interrupts-taken counter failed calibration: the counter saw 263 interrupts but the CPU took only 252 in all (reused refusal: measured by another Hermit process on this host 40s ago and reused for up to 60s instead of measuring again)",
                "the interrupts-taken counter failed calibration: the counter saw 263 interrupts but the CPU took only 252 in all (reused refusal: measured by another Hermit process on this host 41s ago and reused for up to 60s instead of measuring again)",
                "the interrupts-taken counter failed calibration: the counter saw 263 interrupts but the CPU took only 252 in all (reused refusal: measured by another Hermit process on this host 42s ago and reused for up to 60s instead of measuring again)",
                "the interrupts-taken counter failed calibration: the counter saw 263 interrupts but the CPU took only 252 in all (reused refusal: measured by another Hermit process on this host 43s ago and reused for up to 60s instead of measuring again)",
            ];
        }
        assert_eq!(burst::BURST_FPU_REASONS.len(), 41);
        let (mut fresh, mut reused) = (0, 0);
        for reason in burst::BURST_FPU_REASONS {
            let named = format!(
                "{reason} (host CPU Intel(R) Xeon(R) Platinum 8321HC CPU \
                 @ 1.40GHz, microcode 0x7002b01 on cpu0)"
            );
            if reason.contains("(reused refusal:") {
                reused += 1;
                assert!(!is_host_fact_reason(reason), "{reason}");
                assert_eq!(host_fact_refusal(Some(122), &refused(reason)), None);
                assert!(!is_host_fact_reason(&named), "{named}");
            } else {
                fresh += 1;
                assert!(is_host_fact_reason(reason), "{reason}");
                assert_eq!(
                    host_fact_refusal(Some(122), &refused(reason)),
                    Some(*reason),
                    "{reason}"
                );
                assert!(is_host_fact_reason(&named), "{named}");
            }
        }
        assert_eq!((fresh, reused), (15, 26));
        assert!(!burst::BURST_CAL_REASONS.is_empty());
        for reason in burst::BURST_CAL_REASONS {
            assert!(!is_host_fact_reason(reason), "{reason}");
            assert_eq!(host_fact_refusal(Some(122), &refused(reason)), None);
        }
    }

    #[test]
    fn decided_calibration_is_not_a_host_fact() {
        // Fallback (b): a decided disagreement never qualifies
        // as a host fact, fresh or decided-cached. It stays a
        // named failure on every host.
        let decided = "the interrupts-taken counter failed calibration: \
                       counter disagreement: the counter saw 312 interrupts \
                       but the CPU took only 237 in all";
        assert!(!is_host_fact_reason(decided), "{decided}");
        assert_eq!(host_fact_refusal(Some(122), &refused(decided)), None);
        let cached = "the interrupts-taken counter failed calibration: \
                      counter disagreement: the counter saw 312 interrupts \
                      (decided-cached: boot 1234-boot)";
        assert!(!is_host_fact_reason(cached), "{cached}");
        let dnf = "the interrupt-counter calibration on CPU 2 did not \
                   finish in 20 windows: 0 used windows";
        assert_eq!(host_fact_refusal(Some(122), &refused(dnf)), None);
    }

    #[test]
    fn decided_cached_marker_grammar_is_strict() {
        // A cached FPU-reload refusal still qualifies by its
        // fresh form; every malformed marker shape is rejected
        // outright, on decided and transient texts alike.
        let cached_fpu = "XINUSE is not stable across a host FPU reload: \
                          XSTATE_BV 0x2fd against 0x2ff \
                          (decided-cached: boot 1234-boot)";
        assert!(is_host_fact_reason(cached_fpu), "{cached_fpu}");
        let with_host_suffix = "XINUSE is not stable across a host FPU reload: \
                                XSTATE_BV 0x2fd against 0x2ff \
                                (decided-cached: boot 1234-boot) \
                                (host CPU Vendor, microcode 0x1 on cpu0)";
        assert!(is_host_fact_reason(with_host_suffix), "{with_host_suffix}");
        // Run's C-library auto-choice suffix may follow the
        // marker (and admission's host suffix): a cached refusal
        // classifies exactly as the fresh refusal beside it.
        let with_auto_suffix = format!(
            "{with_host_suffix}; auto chose x86-64-v3 because the C library at \
             /lib/libc.so.6 declares that it needs x86-64-v3 or above; \
             pass --cpu-profile=x86-64-v2 if the guest really runs at x86-64-v2"
        );
        assert!(is_host_fact_reason(&with_auto_suffix), "{with_auto_suffix}");
        let auto_only = "XINUSE is not stable across a host FPU reload: \
                         XSTATE_BV 0x2fd against 0x2ff \
                         (decided-cached: boot 1234-boot); auto chose x86-64-v3 \
                         because the C library at /lib/libc.so.6 declares that it \
                         needs x86-64-v3 or above; pass \
                         --cpu-profile=x86-64-v2 if the guest really runs at x86-64-v2";
        assert!(is_host_fact_reason(auto_only), "{auto_only}");
        for malformed in [
            "XINUSE is not stable across a host FPU reload: XSTATE_BV \
             0x2fd (decided-cached: boot x",
            "XINUSE is not stable across a host FPU reload: XSTATE_BV \
             0x2fd (decided-cached: boot one) (decided-cached: boot two)",
            "XINUSE is not stable across a host FPU reload: XSTATE_BV \
             0x2fd (decided-cached: boot one two)",
            "XINUSE is not stable across a host FPU reload: XSTATE_BV \
             0x2fd (decided-cached: boot one) arbitrary tail",
            "XINUSE is not stable across a host FPU reload: XSTATE_BV \
             0x2fd (decided-cached: other one)",
            "XINUSE is not stable across a host FPU reload: XSTATE_BV \
             0x2fd (decided-cached: other one) (decided-cached: boot two)",
            "the probe did not finish (decided-cached: boot x",
            "the probe did not finish within 30 seconds \
             (decided-cached: boot 1234-boot)",
        ] {
            assert!(!is_host_fact_reason(malformed), "{malformed}");
        }
    }

    /// `host-fact-v3-verdict` still recognizes the refusal now that
    /// `hermit run` prints a remedy below it. The classifier judges
    /// the reason line alone, so fresh, decided-cached and
    /// C-library-suffixed forms all qualify in both modes, while a
    /// remedy folded into the reason itself would fail the cached
    /// tail check.
    #[test]
    fn a_remedy_below_the_refusal_still_qualifies() {
        use detcore_model::cpu_profile::V3_XINUSE_DECLARED_REMEDY;
        use detcore_model::cpu_profile::V3_XINUSE_NAMED_REMEDY;

        let fresh = "XINUSE is not stable across a host FPU reload: XSTATE_BV 0x2e5 \
                     against 0x2e7, first difference at save-area byte 512 (case \
                     XrstorInit of component 1, peer DirtyPkruDiffers, MXCSR 0x3f80) \
                     (host CPU GenuineIntel family 0x6 model 0x8f stepping 0x8, \
                     microcode 0x2b000620 on cpu0)";
        let cached = "XINUSE is not stable across a host FPU reload: XSTATE_BV 0x2fd \
                      against 0x2ff (decided-cached: boot 1234-boot) \
                      (host CPU Vendor, microcode 0x1 on cpu0)";
        let with_libc = format!(
            "{cached}; auto chose x86-64-v3 because the C library at /lib/libc.so.6 \
             declares that it needs x86-64-v3 or above; pass --cpu-profile=x86-64-v2 \
             if the guest really runs at x86-64-v2"
        );
        for (reason, remedy) in [
            (fresh.to_owned(), V3_XINUSE_DECLARED_REMEDY),
            (fresh.to_owned(), V3_XINUSE_NAMED_REMEDY),
            (cached.to_owned(), V3_XINUSE_DECLARED_REMEDY),
            (with_libc.clone(), V3_XINUSE_DECLARED_REMEDY),
        ] {
            let stderr = format!(
                "HERMIT_POLICY_REFUSAL class=policy-refusal\n\
                 Error: --cpu-profile x86-64-v3 refused: {reason}\n{remedy}\n     \
                 > Hermit refused the run: a fail-closed policy stopped it before \
                 completion. This is not a hermit failure; the refusal reason is above.\n"
            );
            assert_eq!(
                host_fact_refusal(Some(122), &stderr),
                Some(reason.as_str()),
                "{stderr}"
            );
            // Reason mode reads the bare JSON reason, which carries
            // no remedy at all.
            assert_eq!(reason_exit_code(&reason, |_| None), 0, "{reason}");
            // The same remedy inside the reason isn't a host fact
            // where the tail is checked, which is why production
            // prints it below the line.
            if reason.contains("(decided-cached:") {
                assert!(!is_host_fact_reason(&format!("{reason}\n{remedy}")));
            }
        }
        // A remedy line earns nothing by itself.
        let calibration = format!(
            "HERMIT_POLICY_REFUSAL class=policy-refusal\n\
             Error: --cpu-profile x86-64-v3 refused: the probe did not finish\n\
             {V3_XINUSE_DECLARED_REMEDY}\n"
        );
        assert_eq!(host_fact_refusal(Some(122), &calibration), None);
        // The remedy doesn't mint a skip for the other two
        // instabilities: neither lead is a host fact, with or
        // without the paragraph below it.
        for instability in [
            "XINUSE is not stable across a hypervisor exit: XSTATE_BV 0x2fd against 0x2ff",
            "XINUSE is not stable across repetitions: the reference image changed at \
             repetition 3",
        ] {
            let stderr = format!("{}{V3_XINUSE_DECLARED_REMEDY}\n", refused(instability));
            assert_eq!(host_fact_refusal(Some(122), &stderr), None, "{stderr}");
            assert_eq!(reason_exit_code(instability, |_| None), 1);
        }
        assert_eq!(host_fact_refusal(Some(1), &refused(fresh)), None);
    }

    #[test]
    fn decided_guard_admits_only_a_decided_host_fact() {
        assert_decided_host_fact(
            "qualification-refused",
            "XINUSE is not stable across a host FPU reload: XSTATE_BV 0x2fd",
        );
    }

    #[test]
    #[should_panic(expected = "only a decided host fact may skip")]
    fn decided_guard_refuses_an_undecided_outcome() {
        // The detail IS a host fact, so only the reason check
        // (exactly "qualification-refused") can panic here.
        assert_decided_host_fact(
            "qualification-undecided",
            "XINUSE is not stable across a host FPU reload: XSTATE_BV 0x2fd",
        );
    }

    #[test]
    #[should_panic(expected = "only a decided host fact may skip")]
    fn decided_guard_refuses_a_non_host_fact_refusal() {
        assert_decided_host_fact(
            "qualification-refused",
            "the probe did not finish within 30 seconds",
        );
    }

    #[test]
    fn reason_mode_classifies_measured_refusals() {
        // Measured production refusals, byte-for-byte as the JSON
        // `refusal` field carried them; fresh calibration is the
        // same producer text with no reuse marker. Only the harness
        // prefix is stripped; markers are never trimmed.
        const XINUSE: &str = "XINUSE is not stable across a host FPU reload: XSTATE_BV 0x2fd against 0x2ff, first difference at save-area byte 512 (case XrstorInit of component 1, peer DirtyPkruDiffers, MXCSR 0x3f80) (reused refusal: measured by another Hermit process on this host 44s ago and reused for up to 60s instead of measuring again) (host CPU GenuineIntel family 0x6 model 0x55 stepping 0xb, microcode 0x7002b01 on cpu0)";
        const CALIB_REUSED: &str = "the interrupts-taken counter failed calibration: the counter saw 302 interrupts but the CPU took only 279 in all (reused refusal: measured by another Hermit process on this host 30s ago and reused for up to 60s instead of measuring again)";
        const CALIB_FRESH: &str = "the interrupts-taken counter failed calibration: the counter saw 302 interrupts but the CPU took only 267 in all";
        // The sharing that produced the reuse marker is removed, so
        // a reuse-marked reason is rejected outright now, whatever
        // it wraps. The fresh form of the same refusal is the host
        // fact the seam and REQUIRE checks below judge.
        const XINUSE_FRESH: &str = "XINUSE is not stable across a host FPU reload: XSTATE_BV 0x2fd against 0x2ff, first difference at save-area byte 512 (case XrstorInit of component 1, peer DirtyPkruDiffers, MXCSR 0x3f80) (host CPU GenuineIntel family 0x6 model 0x55 stepping 0xb, microcode 0x7002b01 on cpu0)";
        let none = |_: &str| None;
        assert_eq!(reason_exit_code(XINUSE, none), 1);
        assert_eq!(reason_exit_code(XINUSE_FRESH, none), 0);
        assert_eq!(reason_exit_code(CALIB_FRESH, none), 1);
        assert_eq!(reason_exit_code(CALIB_REUSED, none), 1);
        // A seam or REQUIRE forbids the skip even for a host fact.
        let required = |key: &str| (key == REQUIRE_V3_ENV).then(|| "1".to_owned());
        assert_eq!(reason_exit_code(XINUSE_FRESH, required), 1);
        let seamed = |key: &str| (key == PROBE_REFUSAL_SEAM_ENV).then(|| "1".to_owned());
        assert_eq!(reason_exit_code(XINUSE_FRESH, seamed), 1);
    }

    #[test]
    fn bead_matrix_never_requests_v3_without_admission() {
        // SaBRe-shaped launches (hermit_modes::sabre_*): no bead at
        // any profile, so those cases run and are never v3-skipped.
        for (explicit, needs) in [
            (None, true),
            (None, false),
            (Some("x86-64-v3"), true),
            (Some("x86-64-v3"), false),
            (Some("x86-64-v2"), true),
        ] {
            assert_eq!(bead_for(explicit, false, needs), None, "{explicit:?}");
        }
        // An explicit non-v3 profile is out by the profile itself,
        // whatever the guest declares (the v2-pin row's reason).
        assert_eq!(bead_for(Some("x86-64-v2"), true, true), None);
        assert_eq!(bead_for(Some("host-no-rdrand"), true, true), None);
        assert_eq!(
            bead_for(Some("x86-64-v3"), true, false),
            Some(SKIP_ISSUE_XSAVE)
        );
        assert_eq!(bead_for(None, true, true), Some(SKIP_ISSUE_XSAVE));
        assert_eq!(bead_for(None, true, false), None);
    }

    #[test]
    fn exit_and_classification_are_required() {
        let reason = "XCR0 0x67 enables only some of the AVX-512 components";
        assert_eq!(host_fact_refusal(Some(0), &refused(reason)), None);
        assert_eq!(host_fact_refusal(None, &refused(reason)), None);
        let unclassified = format!("Error: --cpu-profile x86-64-v3 refused: {reason}\n");
        assert_eq!(host_fact_refusal(Some(122), &unclassified), None);
        assert_eq!(host_fact_refusal(Some(122), ""), None);
    }

    #[test]
    fn every_refusal_in_the_output_must_be_a_host_fact() {
        let host_fact = "XCR0 0x67 enables only some of the AVX-512 components";
        let other_host_fact = "XCR0 0x2ef enables only some of the MPX components";
        let calibration = "the interrupts-taken counter failed calibration: saw 232";
        // Two identical host-fact refusals qualify, by the first.
        let pair = format!("{}{}", refused(host_fact), refused(host_fact));
        assert_eq!(host_fact_refusal(Some(122), &pair), Some(host_fact));
        // Two different host-fact refusals qualify too (lead's rule:
        // every refusal a decided host fact, no identity required).
        let differing = format!("{}{}", refused(host_fact), refused(other_host_fact));
        assert_eq!(host_fact_refusal(Some(122), &differing), Some(host_fact));
        // One classification answered by two refusals does not,
        // whether they differ or are identical (no dedup either).
        for second in [other_host_fact, host_fact] {
            let crowded = format!(
                "{}Error: --cpu-profile x86-64-v3 refused: {second}\n",
                refused(host_fact)
            );
            assert_eq!(host_fact_refusal(Some(122), &crowded), None, "{second}");
        }
        // A host fact followed by a non-host-fact refusal does not.
        let mixed = format!("{}{}", refused(host_fact), refused(calibration));
        assert_eq!(host_fact_refusal(Some(122), &mixed), None);
        // An unanswered classification line does not.
        let unanswered = format!(
            "{}HERMIT_POLICY_REFUSAL class=policy-refusal\n",
            refused(host_fact)
        );
        assert_eq!(host_fact_refusal(Some(122), &unanswered), None);
        // Nor does a cause= refusal, another failure marker, or a panic.
        for extra in [
            "HERMIT_POLICY_REFUSAL class=policy-refusal cause=skid-overshoot count=1\n",
            "HERMIT_INTERNAL_FAILURE class=container-child-panic\n",
            "thread 'main' panicked at src/main.rs:1:1:\n",
        ] {
            let poisoned = format!("{}{extra}", refused(host_fact));
            assert_eq!(host_fact_refusal(Some(122), &poisoned), None, "{extra}");
        }
    }

    #[test]
    fn env_rule_forbids_required_and_seam_made_refusals_only() {
        let none = |_: &str| None;
        assert!(!env_forbids_skip(none));
        for (key, value) in [
            (REQUIRE_V3_ENV, "1"),
            (XCR0_SEAM_ENV, "0"),
            (PROBE_REFUSAL_SEAM_ENV, "fpu-reload"),
        ] {
            assert!(
                env_forbids_skip(|k| (k == key).then(|| value.to_owned())),
                "{key}"
            );
        }
        // REQUIRED set to anything but "1" does not forbid.
        assert!(!env_forbids_skip(
            |k| (k == REQUIRE_V3_ENV).then(|| "0".to_owned())
        ));
    }

    #[test]
    fn the_captured_xinuse_record_is_a_host_fact() {
        // The captured record carries the removed sharing's reuse
        // marker, so it is rejected outright; its fresh form is
        // the host fact.
        assert_eq!(host_fact_refusal(Some(122), XINUSE_RECORD), None);
        let reason = host_fact_refusal(Some(122), XINUSE_RECORD_FRESH)
            .expect("the captured XINUSE refusal is a host fact");
        assert!(
            reason.starts_with("XINUSE is not stable across a host FPU reload"),
            "{reason}"
        );
    }

    #[test]
    fn the_captured_calibration_record_is_not_a_host_fact() {
        assert_eq!(host_fact_refusal(Some(122), CALIBRATION_RECORD), None);
    }

    #[test]
    fn the_captured_xinuse_record_needs_its_classification_line() {
        let unclassified = XINUSE_RECORD_FRESH
            .strip_prefix("HERMIT_POLICY_REFUSAL class=policy-refusal\n")
            .expect("the captured record starts with its classification line");
        assert_eq!(host_fact_refusal(Some(122), unclassified), None);
    }

    #[test]
    fn the_captured_xinuse_record_needs_the_policy_refusal_exit() {
        assert_eq!(host_fact_refusal(Some(1), XINUSE_RECORD_FRESH), None);
    }

    #[test]
    fn host_fact_fact_classifies_only_host_facts() {
        // The typed label's fact names are exactly the predicate's
        // forms. The sharing that produced the reuse marker is
        // removed, so a reuse-marked refusal never classifies,
        // whatever it wraps, while a decided-cached FPU-reload
        // refusal names its fact.
        for (reason, fact) in [
            (
                "XINUSE is not stable across a host FPU reload: XSTATE_BV \
                 0x2fd against 0x2ff",
                Some(FACT_XINUSE_UNSTABLE),
            ),
            (
                "XCR0 0x3 does not enable x87, SSE and AVX, which \
                 x86-64-v3 needs",
                Some(FACT_XCR0_COVERAGE),
            ),
            (
                "Linux 5.14 predates the 5.16 xstate queries the \
                 profile answers from",
                Some(FACT_XSTATE_PRE_5_16),
            ),
            (
                "XINUSE is not stable across a host FPU reload: XSTATE_BV \
                 0x2fd against 0x2ff (reused refusal: measured by \
                 another Hermit process on this host 3s ago and reused \
                 for up to 60s instead of measuring again)",
                None,
            ),
            (
                "XINUSE is not stable across a host FPU reload: XSTATE_BV \
                 0x2fd against 0x2ff (decided-cached: boot 1234-boot)",
                Some(FACT_XINUSE_UNSTABLE),
            ),
            (
                "the interrupts-taken counter failed calibration: \
                 counter disagreement: the counter saw 312 interrupts \
                 but the CPU took only 237 in all",
                None,
            ),
            (
                "the interrupts-taken counter failed calibration: \
                 counter disagreement (reused refusal: measured by \
                 another Hermit process on this host 3s ago and reused \
                 for up to 60s instead of measuring again)",
                None,
            ),
            (
                " (reused refusal: measured by another Hermit process \
                 on this host 3s ago and reused for up to 60s instead \
                 of measuring again)",
                None,
            ),
        ] {
            assert_eq!(host_fact_fact(reason), fact, "{reason}");
            assert_eq!(is_host_fact_reason(reason), fact.is_some(), "{reason}");
        }
    }
}

#[cfg(test)]
mod v3_skip_tests {
    use std::os::unix::process::ExitStatusExt;
    use std::process::Command;
    use std::process::Output;

    use crate::hermit_test::abort_on_host_fact_v3_refusal_for;
    use crate::hermit_test::abort_on_host_fact_v3_refusal_with_bead;
    use crate::hermit_test::host_fact_v3;
    use crate::hermit_test::record_v3_skip;
    use crate::hermit_test::v3_skip_abort_core;

    fn refused_output() -> Output {
        Output {
            status: std::process::ExitStatus::from_raw(
                (detcore_model::HERMIT_POLICY_REFUSAL_EXIT) << 8,
            ),
            stdout: Vec::new(),
            stderr: concat!(
                "HERMIT_POLICY_REFUSAL class=policy-refusal\n",
                "Error: --cpu-profile x86-64-v3 refused: XINUSE is not ",
                "stable across a host FPU reload: XSTATE_BV 0x2fd\n",
            )
            .as_bytes()
            .to_vec(),
        }
    }

    // The bead matrix itself (SaBRe-shaped and explicit-profile
    // launches included) is unit-tested as bead_for above, whose
    // tests never touch a Hermit invocation and so stay out of
    // generate.py's CPUID-faulting derivation. What remains here
    // is only the abort's own behavior.

    #[test]
    fn the_core_records_into_a_private_skip_file_only_when_enabled() {
        // lead-014's never-returns property, at the split core: the
        // enabled core records the marker and exits the process, so
        // no in-process test can call it and return; what is asserted
        // here is its recording half against a private file (no
        // process-environment change) and that a disabled core
        // records nothing and does return.
        let sidecar =
            std::env::temp_dir().join(format!("hermit-v3-skip-unit-{}.txt", std::process::id()));
        let _ = std::fs::remove_file(&sidecar);
        std::fs::write(&sidecar, "").unwrap();
        v3_skip_abort_core(
            "unit",
            host_fact_v3::SKIP_ISSUE_XSAVE,
            "XINUSE is not stable across a host FPU reload: XSTATE_BV 0x2fd",
            false,
            Some(&sidecar),
        );
        assert_eq!(std::fs::read_to_string(&sidecar).unwrap(), "");
        let payload = record_v3_skip(
            "unit",
            host_fact_v3::SKIP_ISSUE_XSAVE,
            "XINUSE is not stable across a host FPU reload: XSTATE_BV 0x2fd",
            Some(&sidecar),
        );
        assert!(
            payload.starts_with("HERMIT-TEST-SKIP-ABORT: dh-38lkn5:"),
            "{payload}"
        );
        let recorded = std::fs::read_to_string(&sidecar).unwrap();
        assert_eq!(
            recorded,
            concat!(
                "HERMIT-TEST-SKIP: unit\tSKIP-ISSUE: dh-38lkn5: host-inapplicable: ",
                "the case's guest requires the x86-64-v3 virtual CPU and this host ",
                "refuses to qualify for it (XINUSE is not stable across a host FPU ",
                "reload: XSTATE_BV 0x2fd)\n",
                "HERMIT-TEST-SKIP-HOST-FACT: unit\tdh-38lkn5\txinuse-unstable\t",
                "XINUSE is not stable across a host FPU reload: XSTATE_BV 0x2fd\n",
            ),
            "{recorded}"
        );
        let _ = std::fs::remove_file(&sidecar);
    }

    #[test]
    fn the_real_abort_records_and_exits_86_in_a_child() {
        // The real abort path, in a child of this test binary with
        // the runner enable and a private skip file on ITS command
        // environment only (no process-env change here): exit 86,
        // the marker in that file, the payload on stderr. The
        // disabled-core case above covers hook inertness; this
        // environment's own enable state is irrelevant by design.
        const CHILD: &str = "HERMIT_V3_SKIP_ABORT_CHILD";
        if std::env::var_os(CHILD).is_some() {
            abort_on_host_fact_v3_refusal_with_bead(
                "unit",
                host_fact_v3::SKIP_ISSUE_XSAVE,
                &refused_output(),
            );
            return;
        }
        let sidecar =
            std::env::temp_dir().join(format!("hermit-v3-skip-child-{}.txt", std::process::id()));
        let _ = std::fs::remove_file(&sidecar);
        std::fs::write(&sidecar, "").unwrap();
        let output = Command::new(std::env::current_exe().unwrap())
            .args(["the_real_abort_records_and_exits_86_in_a_child"])
            .env(CHILD, "1")
            .env("HERMIT_RUN_NODE_SKIP_ISSUES", "1")
            .env("HERMIT_TEST_SKIP_FILE", &sidecar)
            .output()
            .unwrap();
        assert_eq!(
            output.status.code(),
            Some(host_fact_v3::SKIP_ABORT_EXIT),
            "stderr:\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("HERMIT-TEST-SKIP-ABORT: dh-38lkn5:"),
            "stderr:\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let recorded = std::fs::read_to_string(&sidecar).unwrap();
        assert!(recorded.contains("SKIP-ISSUE: dh-38lkn5:"), "{recorded}");
        let _ = std::fs::remove_file(&sidecar);
    }

    #[test]
    fn a_non_refusal_returns_normally() {
        let output = Output {
            status: std::process::ExitStatus::from_raw(0),
            stdout: Vec::new(),
            stderr: Vec::new(),
        };
        abort_on_host_fact_v3_refusal_with_bead("unit", host_fact_v3::SKIP_ISSUE_XSAVE, &output);
    }

    #[test]
    fn reused_refusals_split_by_host_fact_in_a_child() {
        // The conversion used by harnesses that already know their
        // guest program (abort_on_host_fact_v3_refusal_for): a
        // planted fresh host-fact refusal records the counted skip
        // and exits 86 in a child, while planted transient
        // (calibration) and did-not-finish refusals return normally
        // so the case fails on its own assertions. A reuse-marked
        // refusal (the removed sharing's form, no longer produced)
        // is likewise not a skip. A copy that skipped any of those
        // would exit 86 in their children and fail this test.
        const CHILD: &str = "HERMIT_V3_SKIP_FOR_CHILD";
        if let Ok(mode) = std::env::var(CHILD) {
            let reason = if mode == "host-fact" {
                "XINUSE is not stable across a host FPU reload: XSTATE_BV \
                 0x2fd against 0x2ff, first difference at save-area byte 512"
            } else if mode == "reuse-marked" {
                "XINUSE is not stable across a host FPU reload: XSTATE_BV \
                 0x2fd against 0x2ff (reused refusal: measured by another \
                 Hermit process on this host 3s ago and reused for up to \
                 60s instead of measuring again)"
            } else if mode == "did-not-finish" {
                // A fresh deadline refusal stays transient.
                "the XINUSE probe did not finish within 120 seconds, \
                 so its result would be inconclusive"
            } else {
                // A fresh transient calibration refusal.
                "the interrupts-taken counter failed calibration: the \
                 counter saw 232 interrupts but the CPU took only 220 in \
                 all"
            };
            let output = Output {
                status: std::process::ExitStatus::from_raw(
                    detcore_model::HERMIT_POLICY_REFUSAL_EXIT << 8,
                ),
                stdout: Vec::new(),
                stderr: format!(
                    "HERMIT_POLICY_REFUSAL class=policy-refusal\n\
                     Error: --cpu-profile x86-64-v3 refused: {reason}\n"
                )
                .into_bytes(),
            };
            // Drive the entry point each harness shape uses: the
            // program-deciding `_for` form, or the Command-shaped
            // with_bead form the strict-verify call site ships.
            if std::env::var("HERMIT_V3_SKIP_FOR_CHILD_VIA").as_deref() == Ok("with_bead") {
                abort_on_host_fact_v3_refusal_with_bead(
                    "unit",
                    host_fact_v3::SKIP_ISSUE_XSAVE,
                    &output,
                );
            } else {
                abort_on_host_fact_v3_refusal_for(
                    "unit",
                    None,
                    true,
                    output.status.code(),
                    &String::from_utf8_lossy(&output.stderr),
                );
            }
            return;
        }
        for (mode, want_skip) in [
            ("host-fact", true),
            ("transient", false),
            ("did-not-finish", false),
            ("reuse-marked", false),
        ] {
            for via in ["for", "with_bead"] {
                let sidecar = std::env::temp_dir().join(format!(
                    "hermit-v3-skip-for-{mode}-{via}-{}.txt",
                    std::process::id()
                ));
                let _ = std::fs::remove_file(&sidecar);
                std::fs::write(&sidecar, "").unwrap();
                let output = Command::new(std::env::current_exe().unwrap())
                    .args(["reused_refusals_split_by_host_fact_in_a_child"])
                    .env(CHILD, mode)
                    .env("HERMIT_V3_SKIP_FOR_CHILD_VIA", via)
                    .env_remove(host_fact_v3::REQUIRE_V3_ENV)
                    .env_remove(host_fact_v3::XCR0_SEAM_ENV)
                    .env_remove(host_fact_v3::PROBE_REFUSAL_SEAM_ENV)
                    .env("HERMIT_RUN_NODE_SKIP_ISSUES", "1")
                    .env("HERMIT_CPU_PROFILE", "x86-64-v3")
                    .env("HERMIT_TEST_SKIP_FILE", &sidecar)
                    .output()
                    .unwrap();
                let recorded = std::fs::read_to_string(&sidecar).unwrap();
                if want_skip {
                    assert_eq!(
                        output.status.code(),
                        Some(host_fact_v3::SKIP_ABORT_EXIT),
                        "{mode} stderr:\n{}",
                        String::from_utf8_lossy(&output.stderr)
                    );
                    assert!(
                        recorded.contains("SKIP-ISSUE: dh-38lkn5:"),
                        "{mode}: {recorded}"
                    );
                } else {
                    assert_eq!(output.status.code(), Some(0), "{mode} via {via}");
                    assert_eq!(recorded, "", "{mode} via {via}");
                }
                let _ = std::fs::remove_file(&sidecar);
            }
        }
    }

    #[test]
    fn a_seam_in_the_child_environment_blocks_the_abort() {
        // The harness-side call of the shared rule: with the
        // forced-refusal seam set in the child's own environment,
        // the same refused output that aborts with 86 above must
        // return normally and record nothing. Reverting
        // v3_skip_enabled to inline checks turns this red.
        const CHILD: &str = "HERMIT_V3_SKIP_SEAM_CHILD";
        const MARKER: &str = "HERMIT_V3_SKIP_SEAM_CHILD_MARKER";
        if std::env::var_os(CHILD).is_some() {
            abort_on_host_fact_v3_refusal_with_bead(
                "unit",
                host_fact_v3::SKIP_ISSUE_XSAVE,
                &refused_output(),
            );
            // Reached only if the abort did not fire, so the parent
            // can tell a child that ran this test from one that ran
            // none (both would otherwise exit 0, sidecar empty); a
            // file, because libtest captures stdout on success.
            let marker = std::env::var_os(MARKER).expect("marker path set by parent");
            std::fs::write(marker, "ran\n").unwrap();
            return;
        }
        let sidecar =
            std::env::temp_dir().join(format!("hermit-v3-skip-seam-{}.txt", std::process::id()));
        let marker = std::env::temp_dir().join(format!(
            "hermit-v3-skip-seam-ran-{}.txt",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&sidecar);
        let _ = std::fs::remove_file(&marker);
        std::fs::write(&sidecar, "").unwrap();
        let output = Command::new(std::env::current_exe().unwrap())
            .args(["a_seam_in_the_child_environment_blocks_the_abort"])
            .env(CHILD, "1")
            .env(MARKER, &marker)
            .env("HERMIT_RUN_NODE_SKIP_ISSUES", "1")
            .env_remove(host_fact_v3::REQUIRE_V3_ENV)
            .env_remove(host_fact_v3::XCR0_SEAM_ENV)
            .env(host_fact_v3::PROBE_REFUSAL_SEAM_ENV, "fpu-reload")
            .env("HERMIT_TEST_SKIP_FILE", &sidecar)
            .output()
            .unwrap();
        assert_eq!(
            output.status.code(),
            Some(0),
            "stderr:\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        // Exactly one child test ran, and it reached past the abort.
        assert!(
            String::from_utf8_lossy(&output.stdout).contains("running 1 test"),
            "stdout:\n{}",
            String::from_utf8_lossy(&output.stdout)
        );
        assert_eq!(std::fs::read_to_string(&marker).unwrap(), "ran\n");
        assert_eq!(std::fs::read_to_string(&sidecar).unwrap(), "");
        let _ = std::fs::remove_file(&sidecar);
        let _ = std::fs::remove_file(&marker);
    }
}

/// The bead on a launch's own facts (`v3_skip_bead`, and the profile the
/// `_for` form reads), for a guest that declares x86-64-v3: an image written
/// here, never executed. No Hermit is invoked.
#[cfg(test)]
mod v3_skip_bead_tests {
    use std::path::Path;
    use std::path::PathBuf;
    use std::process::Command;

    use crate::captured::XINUSE_RECORD_FRESH;
    use crate::hermit_test::abort_on_host_fact_v3_refusal_for;
    use crate::hermit_test::host_fact_v3;
    use crate::hermit_test::host_fact_v3::SKIP_ISSUE_XSAVE;
    use crate::hermit_test::v3_skip_bead;

    /// A minimal x86-64 ELF64 image that declares it needs x86-64-v3: a file
    /// header and one PT_GNU_PROPERTY segment holding an
    /// NT_GNU_PROPERTY_TYPE_0 note whose GNU_PROPERTY_X86_ISA_1_NEEDED
    /// property names baseline, x86-64-v2 and x86-64-v3, laid out as
    /// Detcore's own exec_record tests lay out the images they read as
    /// level 3.
    fn declaring_v3_image() -> Vec<u8> {
        const PT_GNU_PROPERTY: u32 = 0x6474_e553;
        const NT_GNU_PROPERTY_TYPE_0: u32 = 5;
        const GNU_PROPERTY_X86_ISA_1_NEEDED: u32 = 0xc000_8002;
        // namesz, descsz and type, the name, then the one property (type,
        // size, data) padded to 8 bytes.
        let mut note = Vec::new();
        note.extend_from_slice(&4_u32.to_le_bytes());
        note.extend_from_slice(&16_u32.to_le_bytes());
        note.extend_from_slice(&NT_GNU_PROPERTY_TYPE_0.to_le_bytes());
        note.extend_from_slice(b"GNU\0");
        note.extend_from_slice(&GNU_PROPERTY_X86_ISA_1_NEEDED.to_le_bytes());
        note.extend_from_slice(&4_u32.to_le_bytes());
        note.extend_from_slice(&0b111_u32.to_le_bytes());
        note.extend_from_slice(&[0; 4]);
        let mut image = vec![0_u8; 64];
        image[..4].copy_from_slice(b"\x7fELF");
        image[4] = 2; // ELFCLASS64
        image[5] = 1; // ELFDATA2LSB
        image[16..18].copy_from_slice(&3_u16.to_le_bytes()); // ET_DYN
        image[18..20].copy_from_slice(&62_u16.to_le_bytes()); // EM_X86_64
        image[32..40].copy_from_slice(&64_u64.to_le_bytes()); // e_phoff
        image[54..56].copy_from_slice(&56_u16.to_le_bytes()); // e_phentsize
        image[56..58].copy_from_slice(&1_u16.to_le_bytes()); // e_phnum
        // The note follows the one program header.
        let offset = 64_u64 + 56;
        let mut header = [0_u8; 56];
        header[..4].copy_from_slice(&PT_GNU_PROPERTY.to_le_bytes());
        header[8..16].copy_from_slice(&offset.to_le_bytes()); // p_offset
        header[16..24].copy_from_slice(&offset.to_le_bytes()); // p_vaddr
        header[32..40].copy_from_slice(&(note.len() as u64).to_le_bytes()); // p_filesz
        header[48..56].copy_from_slice(&8_u64.to_le_bytes()); // p_align
        image.extend_from_slice(&header);
        image.extend_from_slice(&note);
        image
    }

    /// [`declaring_v3_image`] in a file of its own, `name`d per test so that
    /// tests running at once in one process never share it.
    fn write_declaring_v3_image(name: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "hermit-v3-declaring-image-{name}-{}",
            std::process::id()
        ));
        std::fs::write(&path, declaring_v3_image()).unwrap();
        path
    }

    /// `--cpu-profile auto` (either spelling) or `HERMIT_CPU_PROFILE=auto` is
    /// the auto choice, as naming no profile is, so a guest that declares
    /// more than x86-64-v2 gives the XSAVE bead. Other explicit profiles keep
    /// their rule, and the flag still wins over the variable.
    #[test]
    fn an_explicit_auto_profile_is_the_auto_choice_for_the_bead() {
        let image = write_declaring_v3_image("bead");
        let guest = image.to_str().unwrap();
        let bead = |args: &[&str], profile: Option<&str>| {
            let mut command = Command::new("hermit");
            command.args(args).args(["--", guest]);
            match profile {
                Some(profile) => command.env("HERMIT_CPU_PROFILE", profile),
                None => command.env_remove("HERMIT_CPU_PROFILE"),
            };
            v3_skip_bead(&command)
        };
        // The control: no profile named, so the image's declaration decides.
        assert_eq!(bead(&["run"], None), Some(SKIP_ISSUE_XSAVE));
        assert_eq!(bead(&["run", "--cpu-profile=x86-64-v2"], None), None);
        assert_eq!(
            bead(&["run", "--cpu-profile=x86-64-v3"], None),
            Some(SKIP_ISSUE_XSAVE)
        );
        assert_eq!(
            bead(&["run", "--cpu-profile=auto"], None),
            Some(SKIP_ISSUE_XSAVE)
        );
        assert_eq!(
            bead(&["run", "--cpu-profile", "auto"], None),
            Some(SKIP_ISSUE_XSAVE)
        );
        assert_eq!(bead(&["run"], Some("auto")), Some(SKIP_ISSUE_XSAVE));
        assert_eq!(
            bead(&["run", "--cpu-profile=auto"], Some("x86-64-v2")),
            Some(SKIP_ISSUE_XSAVE)
        );
        let _ = std::fs::remove_file(&image);
    }

    /// The `_for` form reads this process's `HERMIT_CPU_PROFILE`, where
    /// `auto` is the auto choice too: for a guest that declares more than
    /// x86-64-v2, the captured host-fact refusal records the counted skip and
    /// exits 86 in a child.
    #[test]
    fn the_for_hook_takes_an_auto_variable_as_the_auto_choice_in_a_child() {
        const CHILD: &str = "HERMIT_V3_SKIP_AUTO_CHILD_GUEST";
        if let Some(guest) = std::env::var_os(CHILD) {
            abort_on_host_fact_v3_refusal_for(
                "unit",
                Some(Path::new(&guest)),
                true,
                Some(detcore_model::HERMIT_POLICY_REFUSAL_EXIT),
                XINUSE_RECORD_FRESH,
            );
            return;
        }
        let image = write_declaring_v3_image("for-hook");
        let sidecar =
            std::env::temp_dir().join(format!("hermit-v3-skip-auto-{}.txt", std::process::id()));
        let _ = std::fs::remove_file(&sidecar);
        std::fs::write(&sidecar, "").unwrap();
        let output = Command::new(std::env::current_exe().unwrap())
            .args(["the_for_hook_takes_an_auto_variable_as_the_auto_choice_in_a_child"])
            .env(CHILD, &image)
            .env_remove(host_fact_v3::REQUIRE_V3_ENV)
            .env_remove(host_fact_v3::XCR0_SEAM_ENV)
            .env_remove(host_fact_v3::PROBE_REFUSAL_SEAM_ENV)
            .env("HERMIT_RUN_NODE_SKIP_ISSUES", "1")
            .env("HERMIT_CPU_PROFILE", "auto")
            .env("HERMIT_TEST_SKIP_FILE", &sidecar)
            .output()
            .unwrap();
        let recorded = std::fs::read_to_string(&sidecar).unwrap();
        assert_eq!(
            output.status.code(),
            Some(host_fact_v3::SKIP_ABORT_EXIT),
            "stderr:\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            recorded.contains(&format!("SKIP-ISSUE: {SKIP_ISSUE_XSAVE}:")),
            "{recorded}"
        );
        let _ = std::fs::remove_file(&sidecar);
        let _ = std::fs::remove_file(&image);
    }
}
