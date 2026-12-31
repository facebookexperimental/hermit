/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Hermit's ptrace replay tool, [`Replayer`], and the one place its Detcore
//! instantiation is rooted.
//!
//! `detcore::Detcore<detcore::SeededMode<Replayer>>` drives `reverie_ptrace`'s `TracedTask`, and
//! that instantiation is large. A recording whose choices a tape answered
//! replays in the controlled mode, rooted here beside it, answering from
//! the tape the recording holds. In its own crate it builds in a separate
//! rustc process, beside the other backends' instantiations. The entry point,
//! [`spawn_tracer`], is not generic and returns a boxed future, so `hermit`
//! instantiates nothing of it (see `hermit-record` for why it is boxed).

mod desync;
mod replayer;

use std::future::Future;
use std::pin::Pin;

use hermit_record_format::consts;
use hermit_record_format::event;
use hermit_record_format::event_stream;
use hermit_record_format::host;
use hermit_record_format::record_replay_path;
use hermit_record_format::syscall_args::read_iovecs;
use hermit_record_format::syscall_args::vectored_offset;
pub use replayer::AcceptSlotRefusal;
pub use replayer::NamedDivergence;
pub use replayer::ReplayMaterializationScope;
pub use replayer::Replayer;
pub use replayer::ReplayerWithHost;
pub use replayer::check_descriptor_table_tokens;
pub use replayer::registered_materialized_count;
pub use replayer::remember_materialized_object;
use reverie::process::Command;
use reverie_ptrace::GdbConnection;

/// The replay tracer: `detcore::Detcore<detcore::SeededMode<Replayer>>` under `reverie_ptrace`.
pub type Tracer = reverie_ptrace::Tracer<detcore::GlobalState>;

/// A spawned replay: its tracer, and the exit accounting minted
/// for this run alone, which the caller checks when the run ends
/// ([`check_descriptor_table_tokens`]). Handing the account back
/// with the tracer is what scopes it to one replay; there is no
/// process-wide count to take a baseline of.
pub struct SpawnedReplay {
    /// The replay tracer.
    pub tracer: Tracer,
    /// This replay's own exit accounting.
    pub exit_accounting: std::sync::Arc<detcore::ReplayExitAccounting>,
}

/// The future [`spawn_tracer`] returns.
pub type SpawnTracer = Pin<Box<dyn Future<Output = Result<SpawnedReplay, reverie::Error>>>>;

/// Spawns COMMAND under the replay tool with CONFIG, as `hermit replay` does:
/// serving a gdb remote on the GDBSERVER connection when given, and telling
/// gdbserver the guest is already sequentialized when SEQUENTIALIZED_GUEST.
/// A CONFIG that is not a replay configuration is refused, typed
/// ([`detcore::ReplayConfigurationRefusal`]), before any tracee starts.
///
/// The future is boxed so the async body, and everything it instantiates, is
/// compiled in this crate rather than in its caller.
pub fn spawn_tracer(
    command: Command,
    mut config: detcore::Config,
    gdbserver: Option<GdbConnection>,
    sequentialized_guest: bool,
) -> SpawnTracer {
    Box::pin(async move {
        detcore::admit_chosen_input_stream(&config, reverie::ToolStreamRole::BinaryReplay);
        detcore::require_replay_configuration(&config)
            .map_err(|refusal| reverie::Error::Tool(anyhow::Error::new(refusal)))?;
        detcore::require_recordable_choice_source(&config)
            .map_err(|refusal| reverie::Error::Tool(anyhow::Error::new(refusal)))?;
        // A fresh account for this run, whatever the caller put
        // in the configuration: reusing one would charge this
        // replay for an earlier or overlapping run's anomalies.
        let exit_accounting = std::sync::Arc::new(detcore::ReplayExitAccounting::default());
        config.replay_exit_accounting = Some(exit_accounting.clone());
        // The choice policy is a type, chosen once here: a recording that
        // holds a tape replays in the controlled mode, so its choices meet
        // the same answers, and every other replay stays seeded.
        macro_rules! spawn {
            ($mode:ty) => {{
                let mut builder =
                    reverie_ptrace::TracerBuilder::<detcore::Detcore<$mode>>::new(command)
                        .config(config);
                if let Some(connection) = gdbserver {
                    builder = builder.gdbserver(connection);
                }
                if sequentialized_guest {
                    builder = builder.sequentialized_guest();
                }
                builder.spawn().await?
            }};
        }
        let tracer = if config.has_choice_source() {
            spawn!(detcore::ControlledMode<Replayer>)
        } else {
            spawn!(detcore::SeededMode<Replayer>)
        };
        Ok(SpawnedReplay {
            tracer,
            exit_accounting,
        })
    })
}

#[cfg(test)]
mod tests {
    use std::task::Context;
    use std::task::Poll;
    use std::task::Waker;

    use super::*;

    fn refusal(config: detcore::Config) -> String {
        let mut spawned = spawn_tracer(Command::new("/bin/true"), config, None, false);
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
            replaying: true,
            chaos: true,
            choice_controller: Some("/choices/controller.sock".into()),
            ..Default::default()
        };
        let why = refusal(config);
        assert!(why.contains("HERMIT_CHOICE_CONTROLLER_RECORDING"), "{why}");

        let config = detcore::Config {
            guest_ids: detcore::GuestIds::Namespace,
            recordreplay_modes: true,
            replaying: true,
            choice_tape: Some("/choices/tape".into()),
            ..Default::default()
        };
        let why = refusal(config);
        assert!(why.contains("HERMIT_CHOICE_TAPE_WITHOUT_CHAOS"), "{why}");
    }
}
