/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * Licensed under the BSD-style license in the root LICENSE file.
 */

//! Per-operation ownership for the explicit logical owned-file profile.

use serde::Deserialize;
use serde::Serialize;

use crate::parallel_access::AccessBase;
use crate::parallel_files::DescriptorBinding;
use crate::parallel_files::FileWriteTicket;
use crate::parallel_files::FreshFileProof;
use crate::parallel_files::LeaseOwner;
use crate::parallel_info::PendingInfo;
use crate::scheduler::parallel_runtime::LogicalLocalGrant;
use crate::scheduler::parallel_runtime::LogicalLocalReady;
use crate::types::OpenFileId;
use crate::types::RawInode;

/// Retained from the authenticated original entry until the backend's Ready.
#[derive(Debug, Clone)]
pub(crate) struct LocalWrite {
    pub(crate) grant: LogicalLocalGrant,
    pub(crate) ticket: FileWriteTicket,
    pub(crate) request: reverie::native_syscall::NativeSyscallRequest,
    pub(crate) capture: PendingInfo,
    pub(crate) handling: bool,
    pub(crate) attempted: bool,
    pub(crate) completed: bool,
}

/// The original call and copied lookup, carried by the existing OwnedFile RPC.
/// The scheduler authenticates owner/custody; inode comes from the pinned probe.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[allow(missing_docs)]
pub struct MetadataQuery {
    pub(crate) owner: LeaseOwner,
    pub(crate) number: u64,
    pub(crate) args: [usize; 6],
    pub(crate) path: Vec<u8>,
    pub(crate) base: Option<AccessBase>,
    pub(crate) descriptor: Option<DescriptorBinding>,
    pub(crate) fd_slot: Option<(i32, OpenFileId)>,
    pub(crate) inode: RawInode,
}

/// A captured lookup error is only a contract for the original native result.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[allow(missing_docs)]
pub enum MetadataLookupFailure {
    Missing,
    NotDirectory,
}

/// No descriptor or success authority is conveyed by this request.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[allow(missing_docs)]
pub struct MetadataFailureQuery {
    pub(crate) lookup: MetadataQuery,
    pub(crate) prefix: Vec<u8>,
    pub(crate) expected: MetadataLookupFailure,
}

/// Internal RPCs; no caller-provided boolean discharges ownership or custody.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[allow(missing_docs)]
pub enum Request {
    Process(crate::parallel_process::CreationRequest),
    PrepareCreate {
        owner: LeaseOwner,
    },
    Mint {
        proof: FreshFileProof,
    },
    Status(Option<OpenFileId>),
    Access(crate::parallel_access::Query),
    Metadata(MetadataQuery),
    /// Require native completion plus Ready before any missing-lookup capture.
    MetadataCapture {
        owner: LeaseOwner,
    },
    /// Only the exact captured ENOENT/ENOTDIR may return from the original call.
    MetadataFailure(MetadataFailureQuery),
    /// Distinct authority: an original permission query on a disjoint regular object.
    Permission(MetadataQuery),
    /// Failure-only permission query, pinned at an ordinary disjoint lookup prefix.
    PermissionFailure(MetadataQuery),
    /// Ordered read-only input; actual kernel identity must be disjoint from outputs.
    Input {
        owner: LeaseOwner,
        inode: RawInode,
    },
    Begin {
        region: u64,
        boundary: u64,
        actual: u64,
        binding: DescriptorBinding,
        length: usize,
    },
    Complete {
        ticket: FileWriteTicket,
        binding: DescriptorBinding,
        result: i64,
    },
    Ready(LogicalLocalReady),
    Close(DescriptorBinding),
    Exit(LeaseOwner),
}

/// Registry status is read under the same scheduler lock as custody.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[allow(missing_docs)]
pub enum Response {
    Done,
    ProcessJoin(crate::types::LogicalTime),
    Access(crate::parallel_access::Decision),
    Status {
        outstanding: bool,
        owns: bool,
        leased: bool,
    },
    Begin {
        grant: Box<LogicalLocalGrant>,
        ticket: FileWriteTicket,
    },
}
