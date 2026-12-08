/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Detcore's deterministic binding spaces, one per network namespace.
//!
//! Where the guest leaves the choice to the kernel, Detcore chooses instead,
//! from one ledger: the port of a port-0 `AF_INET` or `AF_INET6` `bind`, the
//! abstract name of an `AF_UNIX` autobind (`\0` and five hex digits of a
//! ledger number), and the port ID of an `AF_NETLINK` `bind` with `nl_pid` 0
//! (`syscalls::files`, `handle_bind`). Linux keeps each of these per network
//! namespace (`network_namespaces(7)`; `unix(7)`: "the abstract socket
//! namespace ... is per network namespace"), so a guest that makes a network
//! namespace gets a ledger of its own there, which begins as the container's
//! began: at the first port of the range, with nothing used.
//!
//! The container's ledger stays where it always was, in `GlobalState`
//! (`used_ports`, `next_port`, `open_file_to_port`), and a run that never makes
//! a network namespace takes exactly the steps it took before. Both ledgers
//! choose with the one candidate search [`search`].
//!
//! Which ledger a request names is the socket's namespace, the one its creator
//! lived in when it was made (`fd::DetFd::net_namespace`), never the namespace
//! of the task that binds it: a socket made before its owner's
//! `unshare(CLONE_NEWNET)` keeps drawing from the container's.
//!
//! **Range.** The container's ledger reads the range of the namespace Hermit
//! runs in (`GlobalState::port_range`). A guest-made namespace starts with
//! Linux's default range for a new network namespace, 32768 to 60999
//! (`inet_init_net`, net/ipv4/af_inet.c), which [`NEW_NAMESPACE_PORT_RANGE`]
//! names, or the test-only override of the configuration when one is set. A
//! guest's later write of that namespace's `ip_local_port_range` does not
//! reach its ledger (a named gap: the ledger keeps the default).

use std::collections::BTreeMap;
use std::collections::HashMap;
use std::collections::HashSet;

use crate::types::OpenFileId;

/// The range a new network namespace's `ip_local_port_range` starts with
/// (`inet_init_net`, net/ipv4/af_inet.c).
pub(crate) const NEW_NAMESPACE_PORT_RANGE: (u16, u16) = (32768, 60999);

/// What [`search`] found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Candidate {
    /// `port` is free; the next search starts at `next`, past it, as
    /// Linux's ephemeral search moves on rather than re-offering the same
    /// candidate first (`inet_csk_find_open_port`).
    Assigned { port: u16, next: u16 },
    /// Every port of the range is used; the next search starts at `next`.
    Full { next: u16 },
}

/// The ledger's candidate search: from `next`, the first port of the
/// inclusive `range` that `used` does not hold, trying at most as many
/// candidates as the range has, advancing with wraparound computed, never
/// by an addition that could itself wrap at 65535.
pub(crate) fn search(next: u16, range: (u16, u16), used: impl Fn(u16) -> bool) -> Candidate {
    let (start, end) = range;
    let advance = |candidate: u16| {
        if candidate >= end {
            start
        } else {
            candidate + 1
        }
    };
    // The range is inclusive: that many candidates to try before the range
    // is exhausted.
    let total_available = u32::from(end) - u32::from(start) + 1;
    let mut next = next;
    let mut index: u32 = 0;
    while used(next) && index < total_available {
        next = advance(next);
        index += 1;
    }
    if index == total_available {
        Candidate::Full { next }
    } else {
        Candidate::Assigned {
            port: next,
            next: advance(next),
        }
    }
}

/// One guest-made network namespace's ledger.
#[derive(Debug, Clone)]
struct BindingSpace {
    /// Where the next search starts.
    next: u16,
    /// The range it searches.
    range: (u16, u16),
    /// The numbers its sockets hold.
    used: HashSet<u16>,
}

/// The ledgers of the network namespaces guests made, by Detcore's namespace
/// number (`scheduler::other_namespaces`), and which socket holds which
/// number. Empty in a run that never makes a network namespace.
#[derive(Debug, Default)]
pub(crate) struct NestedBindingSpaces {
    spaces: BTreeMap<u32, BindingSpace>,
    holders: HashMap<OpenFileId, (u32, u16)>,
}

impl NestedBindingSpaces {
    fn space(&mut self, namespace: u32, range: (u16, u16)) -> &mut BindingSpace {
        self.spaces
            .entry(namespace)
            .or_insert_with(|| BindingSpace {
                next: range.0,
                range,
                used: HashSet::new(),
            })
    }

    /// A number for the socket `open_file` in `namespace`'s ledger, which
    /// starts with `range` the first time it is asked: `None` when the range
    /// is used up. As the container's ledger does, the socket holds the
    /// number until [`Self::release`].
    pub(crate) fn request(
        &mut self,
        namespace: u32,
        open_file: OpenFileId,
        range: (u16, u16),
    ) -> Option<u16> {
        let space = self.space(namespace, range);
        match search(space.next, space.range, |port| space.used.contains(&port)) {
            Candidate::Full { next } => {
                space.next = next;
                None
            }
            Candidate::Assigned { port, next } => {
                space.used.insert(port);
                space.next = next;
                self.holders.insert(open_file, (namespace, port));
                Some(port)
            }
        }
    }

    /// The socket `open_file` in `namespace` bound `port`, which the guest
    /// named itself.
    pub(crate) fn add_used(
        &mut self,
        namespace: u32,
        port: u16,
        open_file: OpenFileId,
        range: (u16, u16),
    ) {
        self.space(namespace, range).used.insert(port);
        self.holders.insert(open_file, (namespace, port));
    }

    /// The socket `open_file`'s last reference went: its number, if it held
    /// one in a guest-made namespace's ledger, is free again there.
    pub(crate) fn release(&mut self, open_file: OpenFileId) -> Option<u16> {
        let (namespace, port) = self.holders.remove(&open_file)?;
        if let Some(space) = self.spaces.get_mut(&namespace) {
            space.used.remove(&port);
        }
        Some(port)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(n: u64) -> OpenFileId {
        OpenFileId::new_socket(crate::types::DetTid::from_raw(3), n)
    }

    #[test]
    fn search_takes_the_first_free_port_and_moves_past_it() {
        let used: HashSet<u16> = [100, 101].into_iter().collect();
        assert_eq!(
            search(100, (100, 105), |port| used.contains(&port)),
            Candidate::Assigned {
                port: 102,
                next: 103
            }
        );
        // At the range's end the next search wraps to its start.
        assert_eq!(
            search(105, (100, 105), |_| false),
            Candidate::Assigned {
                port: 105,
                next: 100
            }
        );
        // A range ending at 65535 wraps without overflowing.
        assert_eq!(
            search(65535, (65534, 65535), |port| port == 65535),
            Candidate::Assigned {
                port: 65534,
                next: 65535
            }
        );
    }

    #[test]
    fn search_reports_a_used_up_range() {
        assert_eq!(
            search(101, (100, 102), |_| true),
            Candidate::Full { next: 101 }
        );
    }

    #[test]
    fn each_namespace_has_its_own_ledger() {
        let mut spaces = NestedBindingSpaces::default();
        let range = (40000, 40002);
        assert_eq!(spaces.request(3, file(1), range), Some(40000));
        assert_eq!(spaces.request(3, file(2), range), Some(40001));
        // Another namespace starts afresh, at the range's first port.
        assert_eq!(spaces.request(5, file(3), range), Some(40000));
        // A port the guest named holds its number in its own namespace only.
        spaces.add_used(5, 40001, file(4), range);
        assert_eq!(spaces.request(5, file(5), range), Some(40002));
        assert_eq!(spaces.request(3, file(6), range), Some(40002));
        assert_eq!(spaces.request(3, file(7), range), None);
        // Releasing frees the number in the holder's namespace.
        assert_eq!(spaces.release(file(2)), Some(40001));
        assert_eq!(spaces.release(file(2)), None);
        assert_eq!(spaces.request(3, file(8), range), Some(40001));
        assert_eq!(spaces.request(5, file(9), range), None);
        // A socket that never held a number here releases nothing.
        assert_eq!(spaces.release(file(42)), None);
    }

    #[test]
    fn a_new_namespace_starts_where_the_containers_ledger_starts() {
        // The same requests give the same numbers in a fresh guest-made
        // namespace as the search gives the container's fresh ledger.
        let range = (32768, 32771);
        let mut container_used = HashSet::new();
        let mut container_next = range.0;
        let mut spaces = NestedBindingSpaces::default();
        for n in 0..6 {
            let container =
                match search(container_next, range, |port| container_used.contains(&port)) {
                    Candidate::Assigned { port, next } => {
                        container_used.insert(port);
                        container_next = next;
                        Some(port)
                    }
                    Candidate::Full { next } => {
                        container_next = next;
                        None
                    }
                };
            assert_eq!(spaces.request(1, file(n), range), container, "request {n}");
        }
    }
}
