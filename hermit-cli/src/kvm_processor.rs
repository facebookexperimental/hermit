/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Which processor runs the guests of `--backend=kvm`, and at which addresses.
//!
//! The KVM backend's run loop can also drive guests without a virtual machine:
//! inside Hermit's own process, at the guests' own addresses, which the process
//! keeps free for them. Those addresses are the window. The loop and Detcore are
//! the same code either way, so a run in the window can be compared with one on
//! KVM record by record, once KVM's guests have the window's addresses.
//!
//! That takes a program that is linked above its guests' addresses, so the
//! ordinary `hermit` can't do it. One that can says so when it starts
//! ([`offer`]). It then makes its choice before it clones a run's container
//! ([`choose`]), and the container's child inherits it. The child reserves the
//! window before it does anything else ([`reserve`]), because whatever it mapped
//! earlier could lie there.

use std::fs::File;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::PoisonError;

use anyhow::Context as _;
use reverie_kvm::KvmBackend;

use crate::Error;

/// Which processor runs the KVM backend's guests.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, clap::ValueEnum)]
pub enum KvmProcessor {
    /// KVM's, in a virtual machine for every guest thread.
    #[default]
    Kvm,
    /// The one that runs Hermit, inside Hermit's own process.
    Window,
}

impl KvmProcessor {
    /// How a run's record names it, which is `--kvm-processor`'s word for it.
    /// A record names no processor for KVM's own, the one an ordinary run has.
    pub fn recorded(self) -> Option<String> {
        match self {
            Self::Kvm => None,
            Self::Window => Some("window".to_owned()),
        }
    }

    /// The processor that a run's record names.
    pub fn from_record(name: Option<&str>) -> Result<Self, Error> {
        name.map_or(Ok(Self::Kvm), |name| {
            <Self as clap::ValueEnum>::from_str(name, false)
                .map_err(|error| anyhow::anyhow!("unknown KVM processor {name}: {error}"))
        })
    }

    /// What a report says ran the guests of `--backend=kvm`.
    pub fn banner(self) -> &'static str {
        match self {
            Self::Kvm => "KVM (reverie-kvm KvmGuest<Detcore>)",
            Self::Window => {
                "Hermit's own process, without KVM (reverie-kvm KvmGuest<Detcore> with \
                 --kvm-processor=window)"
            }
        }
    }
}

/// At which addresses the KVM backend's guests run.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, clap::ValueEnum)]
pub enum KvmAddresses {
    /// The addresses they have on a machine of their own.
    #[default]
    Machine,
    /// The ones they have with [`KvmProcessor::Window`].
    Window,
}

impl KvmAddresses {
    /// How a run's record names them, which is `--kvm-addresses`'s word for
    /// them. A record names none for a machine's, which an ordinary run has.
    pub fn recorded(self) -> Option<String> {
        match self {
            Self::Machine => None,
            Self::Window => Some("window".to_owned()),
        }
    }
}

/// The window of a program that is linked above its guests' addresses.
pub trait GuestWindow: Sync {
    /// Why this process can't run guests there, if it can't.
    fn refusal(&self) -> Option<String>;

    /// Reserves the window in this process. A process can do that once, and
    /// every program it starts afterwards inherits a filter that lets no other
    /// program make a system call. With `one_at_a_time` a guest that runs while
    /// another one does ends the run with an error.
    fn reserve(&self, one_at_a_time: bool) -> Result<(), Error>;

    /// The KVM backend for guests at the window's addresses with `memory` bytes
    /// each, which `processor` runs.
    fn backend(
        &self,
        processor: KvmProcessor,
        memory: usize,
        stdin: Option<File>,
    ) -> Result<KvmBackend, Error>;
}

/// The first line of `maps`, a process's `/proc/self/maps`, whose mapping starts
/// below `end`.
pub fn mapping_below(maps: &str, end: u64) -> Option<&str> {
    maps.lines().find(|line| {
        line.split_once('-')
            .is_some_and(|(start, _)| u64::from_str_radix(start, 16).is_ok_and(|start| start < end))
    })
}

/// The window this program has, if it has one.
static WINDOW: OnceLock<&'static dyn GuestWindow> = OnceLock::new();

/// What the run that starts next uses ([`choose`]).
static CHOICE: Mutex<Choice> = Mutex::new(Choice {
    processor: KvmProcessor::Kvm,
    addresses: KvmAddresses::Machine,
    one_guest_at_a_time: false,
});

/// What a run uses.
#[derive(Clone, Copy, Debug)]
pub struct Choice {
    /// The processor.
    pub processor: KvmProcessor,
    /// The guests' addresses. In the window a guest always has the window's.
    pub addresses: KvmAddresses,
    /// Whether Detcore lets only one guest thread run at a time. Then two that
    /// run at once in the window are a mistake of its, and end the run.
    pub one_guest_at_a_time: bool,
}

/// Says that this program has a window. Only the first offer counts.
pub fn offer(window: &'static dyn GuestWindow) {
    let _ = WINDOW.set(window);
}

/// This program's window, or why it has none that guests could use.
fn window() -> Result<&'static dyn GuestWindow, Error> {
    WINDOW.get().copied().context(
        "this hermit is not linked above its guests' addresses; use the Buck target \
         //hermetic_infra/hermit/hermit-cli:hermit-fused",
    )
}

/// Why this process can't run guests the way `processor` and `addresses` say, if
/// it can't.
pub fn refusal(processor: KvmProcessor, addresses: KvmAddresses) -> Option<String> {
    if processor == KvmProcessor::Kvm && addresses == KvmAddresses::Machine {
        return None;
    }
    match window() {
        Ok(window) if processor == KvmProcessor::Window => window.refusal(),
        Ok(_) => None,
        Err(error) => Some(error.to_string()),
    }
}

/// Says what the run that starts next uses.
pub fn choose(choice: Choice) {
    *CHOICE.lock().unwrap_or_else(PoisonError::into_inner) = choice;
}

fn choice() -> Choice {
    *CHOICE.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Reserves the window, if this run's guests run there.
pub fn reserve() -> Result<(), Error> {
    let choice = choice();
    match choice.processor {
        KvmProcessor::Kvm => Ok(()),
        KvmProcessor::Window => window()?.reserve(choice.one_guest_at_a_time),
    }
}

/// The backend that the chosen processor and addresses give, for guests with
/// `memory` bytes each.
pub(crate) fn backend(memory: usize, stdin: Option<File>) -> Result<KvmBackend, Error> {
    let choice = choice();
    match (choice.processor, choice.addresses) {
        (KvmProcessor::Kvm, KvmAddresses::Machine) => KvmBackend::new_with_stdin(memory, stdin)
            .map_err(|error| anyhow::anyhow!("failed to initialize reverie-kvm: {error}")),
        (processor, _) => window()?.backend(processor, memory, stdin),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_record_names_every_processor_so_that_it_can_be_read_back() {
        for &processor in <KvmProcessor as clap::ValueEnum>::value_variants() {
            let recorded = processor.recorded();
            assert_eq!(
                KvmProcessor::from_record(recorded.as_deref()).unwrap(),
                processor
            );
        }
        assert!(KvmProcessor::from_record(Some("abacus")).is_err());
    }

    #[test]
    fn the_first_mapping_among_the_guests_addresses_is_found() {
        let high = "7e0000000000-7e0000001000 r--p 00000000 00:1b 7 /usr/bin/hermit\n\
                    7ffff7fc1000-7ffff7fc3000 r-xp 00000000 00:00 0 [vdso]\n\
                    ffffffffff600000-ffffffffff601000 --xp 00000000 00:00 0 [vsyscall]\n";
        let end = 0x7d00_0000_0000;
        assert_eq!(mapping_below(high, end), None);
        let low = "555555554000-555555555000 r--p 00000000 00:1b 7 /usr/bin/hermit";
        assert_eq!(mapping_below(&format!("{low}\n{high}"), end), Some(low));
    }
}
