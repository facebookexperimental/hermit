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
}
