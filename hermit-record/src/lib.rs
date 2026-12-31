/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Hermit's ptrace recording tool, [`Recorder`], and the one place its
//! Detcore instantiation is rooted.
//!
//! `detcore::Detcore<detcore::SeededMode<Recorder>>` drives `reverie_ptrace`'s `TracedTask`, and
//! that instantiation is large. A recording whose choices a tape answers
//! (`record start --chaos --choice-tape`) is the same tool in the controlled
//! mode, rooted here beside it: the mode composes the policy with the
//! sub-tool by type, so the recorder itself does not change. Compiled inside
//! the `hermit` library it shared
//! one LLVM codegen unit with every other backend's instantiation; in its own
//! crate it builds in a separate rustc process, beside the others. The entry
//! point, [`spawn_tracer`], is not generic, so `hermit` instantiates nothing
//! of it.

mod recorder;

use std::future::Future;
use std::pin::Pin;

use hermit_record_format::Shebang;
use hermit_record_format::consts;
use hermit_record_format::event;
use hermit_record_format::event_stream;
use hermit_record_format::host;
use hermit_record_format::interp;
use hermit_record_format::record_replay_path;
use hermit_record_format::syscall_args::read_iovecs;
use hermit_record_format::syscall_args::vectored_offset;
pub use recorder::Recorder;
pub use recorder::RecorderWithHost;
use reverie::process::Command;

/// The recording tracer: `detcore::Detcore<detcore::SeededMode<Recorder>>` under `reverie_ptrace`.
pub type Tracer = reverie_ptrace::Tracer<detcore::GlobalState>;

/// The future [`spawn_tracer`] returns.
pub type SpawnTracer = Pin<Box<dyn Future<Output = Result<Tracer, reverie::Error>>>>;

/// Spawns COMMAND under the recording tool with CONFIG, as `hermit record`
/// does.
///
/// The future is boxed on purpose. rustc compiles an upstream crate's
/// coroutine (an `async fn` body) in the crate that polls it, so an
/// `async fn` here would make `hermit` instantiate the whole recording tool
/// again. Behind `dyn Future` the body, and everything it instantiates, is
/// compiled in this crate, and `hermit` only calls it through the vtable.
pub fn spawn_tracer(command: Command, config: detcore::Config) -> SpawnTracer {
    Box::pin(async move {
        detcore::admit_chosen_input_stream(&config, reverie::ToolStreamRole::BinaryRecord);
        detcore::require_recordable_choice_source(&config)
            .map_err(|refusal| reverie::Error::Io(std::io::Error::other(refusal)))?;
        // The choice policy is a type, chosen once here as the ordinary
        // runner chooses it: a configuration with a choice source goes
        // through the controlled mode, whose threads ask the run's session,
        // and every other recording stays seeded and carries no choice
        // machinery. The guard above is what makes that source a tape and nothing
        // else, for a library caller as much as for the CLI.
        if config.has_choice_source() {
            reverie_ptrace::TracerBuilder::<detcore::Detcore<detcore::ControlledMode<Recorder>>>::new(
                command,
            )
            .config(config)
            .spawn()
            .await
        } else {
            reverie_ptrace::TracerBuilder::<detcore::Detcore<detcore::SeededMode<Recorder>>>::new(
                command,
            )
            .config(config)
            .spawn()
            .await
        }
    })
}

#[cfg(test)]
mod tests {
    use std::task::Context;
    use std::task::Poll;
    use std::task::Waker;

    use super::*;

    fn refusal(config: detcore::Config) -> String {
        let mut spawned = spawn_tracer(Command::new("/bin/true"), config);
        match spawned
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
        {
            Poll::Ready(Err(error)) => format!("{error:#}"),
            Poll::Ready(Ok(_)) => panic!("spawned a configuration nothing can replay"),
            Poll::Pending => panic!("started spawning a configuration nothing can replay"),
        }
    }

    /// A controller, and a tape without chaos, are refused by name on the
    /// future's first poll: the controlled mode is reachable from here, so
    /// this entry, not the CLI, has to keep the seeded policy's old door shut.
    #[test]
    fn a_controller_and_a_tape_without_chaos_are_refused_by_name() {
        let config = detcore::Config {
            guest_ids: detcore::GuestIds::Namespace,
            recordreplay_modes: true,
            chaos: true,
            choice_controller: Some("/choices/controller.sock".into()),
            ..Default::default()
        };
        let why = refusal(config);
        assert!(why.contains("HERMIT_CHOICE_CONTROLLER_RECORDING"), "{why}");

        let config = detcore::Config {
            guest_ids: detcore::GuestIds::Namespace,
            recordreplay_modes: true,
            choice_tape: Some("/choices/tape".into()),
            ..Default::default()
        };
        let why = refusal(config);
        assert!(why.contains("HERMIT_CHOICE_TAPE_WITHOUT_CHAOS"), "{why}");
    }
}
