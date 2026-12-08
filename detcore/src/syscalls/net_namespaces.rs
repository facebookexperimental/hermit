/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Network namespaces guests make, as Detcore's socket handling sees them.
//!
//! The kernel beneath the backend holds the real namespaces: the guest's own
//! `clone(CLONE_NEWNET)`, or the one `unshare` Detcore performs with the
//! guest's mask (`syscalls::unshare_namespaces`), makes each, and a socket's
//! traffic stays the guest's own syscalls there. What Detcore chooses for a
//! socket follows the namespace the socket was made in (Linux's `sock_net`),
//! which it keeps for its whole life, whoever holds it and whichever
//! namespace that holder has moved to since:
//!
//! - the numbers Detcore picks where the guest leaves the choice to the
//!   kernel (a port-0 bind, an `AF_UNIX` autobind, a netlink `nl_pid` of 0)
//!   come from that namespace's binding space (`crate::net_binding`);
//! - `SO_NETNS_COOKIE` reports that namespace's cookie
//!   (`scheduler::other_namespaces`).
//!
//! A socket records its namespace when it is made (`socket`, `socketpair`;
//! `accept` gives the new socket its listener's), as a
//! [`NetNamespace`] on its open file description (`DetFd::net_namespace`).
//! A task knows its own namespace without asking while it lives in the
//! container's, and otherwise asks the record once and keeps the answer
//! (`ThreadState::net_namespace`): a run that never makes a network namespace
//! takes no step it did not take before.
//!
//! A socket passed over `SCM_RIGHTS` keeps its namespace too: the received
//! descriptor joins the description its sender's table modeled, as `dup`
//! would (`syscalls::scm_rights`), whichever namespace the receiver lives in.
//!
//! **Named gaps.** A receipt Detcore cannot match to the messages it queued
//! (`syscalls::scm_rights`' residuals) records a fresh description from
//! `fstat` facts, which do not name a namespace, so that socket is treated as
//! the container's; and a socket whose port an `exec` released and a failed
//! exec restored goes back to the container's ledger. Both are wrong only for
//! a socket of a guest-made namespace.

use reverie::Guest;

use crate::record_or_replay::RecordOrReplay;
use crate::scheduler::other_namespaces::NetNamespace;
use crate::scheduler::other_namespaces::TaskNetNamespace;
use crate::tool_global::GlobalRequest;
use crate::tool_global::GlobalResponse;
use crate::tool_global::send_and_update_time;
use crate::tool_local::Detcore;
use crate::types::OpenFileId;

impl<T: RecordOrReplay> Detcore<T> {
    /// The network namespace the calling task lives in, `None` for the
    /// container's: from its own state, or asked once of the record and then
    /// kept (module documentation).
    pub(crate) async fn own_net_namespace<G: Guest<Self>>(
        &self,
        guest: &mut G,
    ) -> Option<NetNamespace> {
        match guest.thread_state().net_namespace {
            TaskNetNamespace::Container => None,
            TaskNetNamespace::Guest(namespace) => Some(namespace),
            TaskNetNamespace::AskRecord => {
                // A sender the scheduler no longer knows is exiting; its
                // socket, if any, is never bound.
                let namespace = crate::tool_global::own_net_namespace(guest).await.flatten();
                guest.thread_state_mut().net_namespace = match namespace {
                    None => TaskNetNamespace::Container,
                    Some(namespace) => TaskNetNamespace::Guest(namespace),
                };
                namespace
            }
        }
    }

    /// The socket `fd` the calling task just made lives in that task's
    /// network namespace. Nothing is asked or recorded for a task in the
    /// container's, whose sockets keep the description's default.
    pub(crate) async fn note_socket_net_namespace<G: Guest<Self>>(&self, guest: &mut G, fd: i32) {
        if guest.thread_state().net_namespace == TaskNetNamespace::Container {
            return;
        }
        let namespace = self.own_net_namespace(guest).await;
        if namespace.is_some() {
            // An untracked descriptor has no description to mark.
            let _ = guest
                .thread_state()
                .with_detfd(fd, |detfd| detfd.set_net_namespace(namespace));
        }
    }

    /// A number from the binding space of `namespace` (`None`: the
    /// container's, as before) for the socket `open_file`:
    /// `GlobalResponse::RequestPort` or `GlobalResponse::PortFull`.
    pub(crate) async fn request_namespace_port<G: Guest<Self>>(
        &self,
        guest: &mut G,
        namespace: Option<NetNamespace>,
        open_file: OpenFileId,
    ) -> GlobalResponse {
        let request = match namespace {
            None => GlobalRequest::RequestPort(open_file),
            Some(namespace) => GlobalRequest::RequestNamespacePort(namespace.id, open_file),
        };
        send_and_update_time(guest, request).await.1
    }

    /// The socket `open_file` of `namespace` (`None`: the container's) bound
    /// `port`, which the guest named.
    pub(crate) async fn add_namespace_used_port<G: Guest<Self>>(
        &self,
        guest: &mut G,
        namespace: Option<NetNamespace>,
        port: u16,
        open_file: OpenFileId,
    ) -> GlobalResponse {
        let request = match namespace {
            None => GlobalRequest::AddUsedPort(port, open_file),
            Some(namespace) => GlobalRequest::AddNamespaceUsedPort(namespace.id, port, open_file),
        };
        send_and_update_time(guest, request).await.1
    }
}
