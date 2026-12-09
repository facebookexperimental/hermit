/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * Licensed under the BSD-style license in the root LICENSE file.
 */

//! Per-operation ownership for the explicit logical owned-file profile.

use serde::Deserialize;
use serde::Serialize;

use crate::parallel_files::DescriptorBinding;
use crate::parallel_files::FileWriteTicket;
use crate::parallel_files::FreshFileProof;
use crate::parallel_files::LeaseOwner;
use crate::parallel_info::PendingInfo;
use crate::scheduler::parallel_runtime::LogicalLocalGrant;
use crate::scheduler::parallel_runtime::LogicalLocalReady;
use crate::types::OpenFileId;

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

/// Internal RPCs; no caller-provided boolean discharges ownership or custody.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[allow(missing_docs)]
pub enum Request {
    PrepareCreate {
        owner: LeaseOwner,
        table: crate::tool_global::HeldTable,
    },
    Mint {
        proof: FreshFileProof,
        table: crate::tool_global::HeldTable,
    },
    Status(Option<OpenFileId>),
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
