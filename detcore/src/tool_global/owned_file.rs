/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * Licensed under the BSD-style license in the root LICENSE file.
 */

//! Frontend of a controller-owned, returning bounded file write.
//!
//! None of these RPCs publishes a global clock or creates a ReservedInput
//! grant. The backend's retained syscall receipt selects the local path; the
//! registry grants the exact descriptor, and Ready releases native custody
//! only after the real handler and its normal accounting have finished.

use reverie::ComputeRegionEndpoint;
use reverie::Guest;
use reverie::native_syscall::NativeSyscallAbi;
use reverie::native_syscall::NativeSyscallRequest;
use reverie::syscalls::SyscallInfo;
use reverie::syscalls::Sysno;
use reverie::syscalls::Write;

use super::GlobalRequest;
use super::GlobalResponse;
use super::settle_logical_progress;
use crate::Detcore;
use crate::parallel_files::DescriptorBinding;
use crate::parallel_files::FreshFileProof;
use crate::parallel_files::LeaseOwner;
use crate::parallel_info::PendingInfo;
use crate::parallel_owned::LocalWrite;
use crate::parallel_owned::Request;
use crate::parallel_owned::Response;
use crate::record_or_replay::RecordOrReplay;
use crate::scheduler::parallel_runtime::LogicalLocalReady;
use crate::types::OpenFileId;

// This first profile is x86-64 only. A raw number never proves its ABI, and
// the x32 syscall bit is deliberately not removed before comparison.
const AUDIT_ARCH_X86_64: u32 = 0xc000_003e;

/// The actual local table stays local, including in ptrace's debug RPC
/// serialization roundtrip. Never serialize a copy or a caller's boolean as
/// proof of its holders. Check both sides of the await while the scheduler
/// separately retains exclusive effect custody and validates task/MM facts.
struct CreatorTable {
    owner: LeaseOwner,
    table: std::sync::Arc<std::sync::Mutex<crate::tool_local::FileMetadata>>,
}

impl CreatorTable {
    fn capture<T>(state: &crate::ThreadState<T>) -> Result<Self, reverie::Error> {
        let retained = Self {
            owner: LeaseOwner::from_thread_state(state)?,
            table: std::sync::Arc::clone(&state.file_metadata),
        };
        retained.check(state)?;
        Ok(retained)
    }

    fn check<T>(&self, state: &crate::ThreadState<T>) -> Result<(), reverie::Error> {
        if LeaseOwner::from_thread_state(state)? != self.owner
            || !std::sync::Arc::ptr_eq(&self.table, &state.file_metadata)
        {
            return Err(anyhow::anyhow!("logical-owned-file-create-owner-changed").into());
        }
        let table = self.table.lock().unwrap();
        if table.native_exec_files_id() != self.owner.files
            || self.owner.files.creator() != self.owner.thread
            || !table.held_only_by(self.owner.process)
        {
            return Err(anyhow::anyhow!("logical-owned-file-shared-or-stale-files").into());
        }
        Ok(())
    }
}

fn require_policy<G, T>(guest: &G) -> Result<(), reverie::Error>
where
    G: Guest<Detcore<T>>,
    T: RecordOrReplay,
{
    let config = guest.config();
    if !config.parallel_owned_files()
        || config.recordreplay_modes
        || config.replaying
        || T::stream_role() != reverie::ToolStreamRole::Plain
        || !crate::record_or_replay::injects_only::<T>()
    {
        return Err(anyhow::anyhow!("logical-owned-file-native-stream-required").into());
    }
    Ok(())
}

async fn request<G, T>(guest: &mut G, request: Request) -> Result<Response, reverie::Error>
where
    G: Guest<Detcore<T>>,
    T: RecordOrReplay,
{
    let state = guest.thread_state();
    let response = guest
        .send_rpc((
            state.thread_logical_time.clone(),
            state.mm_id,
            GlobalRequest::OwnedFile(request),
        ))
        .await;
    if response.0.is_some() {
        return Err(anyhow::anyhow!("logical-owned-file-rpc-published-clock").into());
    }
    match response.1 {
        GlobalResponse::OwnedFile(result) => result.map_err(|error| anyhow::anyhow!(error).into()),
        other => Err(anyhow::anyhow!("logical-owned-file-wrong-response: {other:?}").into()),
    }
}

fn require_done(response: Response) -> Result<(), reverie::Error> {
    match response {
        Response::Done => Ok(()),
        other => Err(anyhow::anyhow!("logical-owned-file-expected-done: {other:?}").into()),
    }
}

pub(crate) async fn owned_file_mint<G, T>(
    guest: &mut G,
    proof: FreshFileProof,
) -> Result<(), reverie::Error>
where
    G: Guest<Detcore<T>>,
    T: RecordOrReplay,
{
    require_policy(guest)?;
    let binding = proof.binding();
    let state = guest.thread_state();
    if state.parallel_local_write.is_some()
        || state
            .parallel_owned_descriptors
            .contains_key(&binding.slot.fd)
        || state
            .parallel_owned_file_owner
            .is_some_and(|owner| owner != binding.owner)
        || DescriptorBinding::from_thread_state(state, binding.slot.fd)? != binding
    {
        return Err(anyhow::anyhow!("logical-owned-file-mint-state-mismatch").into());
    }
    let table = CreatorTable::capture(state)?;
    require_done(request(guest, Request::Mint { proof }).await?)?;
    table.check(guest.thread_state())?;
    let state = guest.thread_state_mut();
    if DescriptorBinding::from_thread_state(state, binding.slot.fd)? != binding
        || state
            .parallel_owned_descriptors
            .contains_key(&binding.slot.fd)
    {
        return Err(anyhow::anyhow!("logical-owned-file-mint-descriptor-changed").into());
    }
    state
        .parallel_owned_descriptors
        .insert(binding.slot.fd, binding);
    // Close does not erase this owner: its registry tombstones survive until
    // actual owner exit and the parent's ordered successful join.
    state.parallel_owned_file_owner = Some(binding.owner);
    Ok(())
}

/// Check actual creator custody and retained ownership before O_EXCL can
/// create a file. This is not a grant to bypass Mint's post-open recheck.
pub(crate) async fn owned_file_prepare_create<G, T>(guest: &mut G) -> Result<(), reverie::Error>
where
    G: Guest<Detcore<T>>,
    T: RecordOrReplay,
{
    require_policy(guest)?;
    let state = guest.thread_state();
    if state.parallel_local_write.is_some() {
        return Err(anyhow::anyhow!("logical-owned-file-create-during-native-custody").into());
    }
    let table = CreatorTable::capture(state)?;
    require_done(request(guest, Request::PrepareCreate { owner: table.owner }).await?)?;
    table.check(guest.thread_state())
}

pub(crate) async fn owned_file_close<G, T>(
    guest: &mut G,
    binding: DescriptorBinding,
) -> Result<(), reverie::Error>
where
    G: Guest<Detcore<T>>,
    T: RecordOrReplay,
{
    require_policy(guest)?;
    let state = guest.thread_state();
    if state.parallel_local_write.is_some()
        || state.parallel_owned_descriptors.get(&binding.slot.fd) != Some(&binding)
        || DescriptorBinding::from_thread_state(state, binding.slot.fd)? != binding
    {
        return Err(anyhow::anyhow!("logical-owned-file-close-state-mismatch").into());
    }
    // The ordinary close handler has already observed the real result and
    // still retains its descriptor metadata until this acknowledgement.
    require_done(request(guest, Request::Close(binding)).await?)?;
    if guest
        .thread_state_mut()
        .parallel_owned_descriptors
        .remove(&binding.slot.fd)
        != Some(binding)
    {
        return Err(anyhow::anyhow!("logical-owned-file-close-descriptor-changed").into());
    }
    Ok(())
}

/// Registry facts, not an execution grant. No local or global clock changes.
pub(crate) async fn owned_file_status<G, T>(
    guest: &mut G,
    open_file: Option<OpenFileId>,
) -> Result<(bool, bool, bool), reverie::Error>
where
    G: Guest<Detcore<T>>,
    T: RecordOrReplay,
{
    require_policy(guest)?;
    match request(guest, Request::Status(open_file)).await? {
        Response::Status {
            outstanding,
            owns,
            leased,
        } => Ok((outstanding, owns, leased)),
        other => Err(anyhow::anyhow!("logical-owned-file-expected-status: {other:?}").into()),
    }
}

pub(crate) async fn owned_file_access<G, T>(
    guest: &mut G,
    query: crate::parallel_access::Query,
) -> Result<crate::parallel_access::Decision, reverie::Error>
where
    G: Guest<Detcore<T>>,
    T: RecordOrReplay,
{
    require_policy(guest)?;
    let owner = LeaseOwner::from_thread_state(guest.thread_state())?;
    if query.owner != owner {
        return Err(anyhow::anyhow!("logical-owned-file-access-wrong-sender").into());
    }
    let response = request(guest, Request::Access(query)).await?;
    if LeaseOwner::from_thread_state(guest.thread_state())? != owner {
        return Err(anyhow::anyhow!("logical-owned-file-access-owner-changed").into());
    }
    match response {
        Response::Access(answer) => Ok(answer),
        other => Err(anyhow::anyhow!("logical-owned-file-access-wrong-response: {other:?}").into()),
    }
}

/// Internal actual-object check, under the scheduler's exclusive effect turn.
/// The frontend obtains `inode` from injected fstat, never a guest assertion.
pub(crate) async fn owned_file_input<G, T>(
    guest: &mut G,
    owner: LeaseOwner,
    inode: crate::types::RawInode,
) -> Result<(), reverie::Error>
where
    G: Guest<Detcore<T>>,
    T: RecordOrReplay,
{
    require_policy(guest)?;
    if LeaseOwner::from_thread_state(guest.thread_state())? != owner
        || guest.thread_state().parallel_local_write.is_some()
    {
        return Err(anyhow::anyhow!("logical-owned-input-unsettled-sender").into());
    }
    require_done(request(guest, Request::Input { owner, inode }).await?)?;
    if LeaseOwner::from_thread_state(guest.thread_state())? != owner {
        return Err(anyhow::anyhow!("logical-owned-input-owner-changed").into());
    }
    Ok(())
}

pub(crate) async fn owned_file_metadata<G, T>(
    guest: &mut G,
    query: crate::parallel_metadata::Query,
) -> Result<(), reverie::Error>
where
    G: Guest<Detcore<T>>,
    T: RecordOrReplay,
{
    require_policy(guest)?;
    let owner = LeaseOwner::from_thread_state(guest.thread_state())?;
    if query.owner != owner || guest.thread_state().parallel_local_write.is_some() {
        return Err(anyhow::anyhow!("logical-owned-file-metadata-unsettled-sender").into());
    }
    require_done(request(guest, Request::Metadata(query)).await?)?;
    if LeaseOwner::from_thread_state(guest.thread_state())? != owner {
        return Err(anyhow::anyhow!("logical-owned-file-metadata-owner-changed").into());
    }
    Ok(())
}

/// Capture and both rechecks use the same selected exclusive effect. These
/// acknowledgements grant no input, descriptor or successful metadata rights.
pub(crate) async fn owned_file_metadata_capture<G, T>(
    guest: &mut G,
    owner: LeaseOwner,
) -> Result<(), reverie::Error>
where
    G: Guest<Detcore<T>>,
    T: RecordOrReplay,
{
    require_policy(guest)?;
    let table = CreatorTable::capture(guest.thread_state())?;
    if table.owner != owner || guest.thread_state().parallel_local_write.is_some() {
        return Err(anyhow::anyhow!("logical-metadata-failure-unsettled-sender").into());
    }
    require_done(request(guest, Request::MetadataCapture { owner }).await?)?;
    table.check(guest.thread_state())
}

pub(crate) async fn owned_file_metadata_failure<G, T>(
    guest: &mut G,
    query: crate::parallel_owned::MetadataFailureQuery,
) -> Result<(), reverie::Error>
where
    G: Guest<Detcore<T>>,
    T: RecordOrReplay,
{
    require_policy(guest)?;
    let table = CreatorTable::capture(guest.thread_state())?;
    if table.owner != query.lookup.owner || guest.thread_state().parallel_local_write.is_some() {
        return Err(anyhow::anyhow!("logical-metadata-failure-unsettled-sender").into());
    }
    require_done(request(guest, Request::MetadataFailure(query)).await?)?;
    table.check(guest.thread_state())
}

pub(crate) async fn owned_file_permission<G, T>(
    guest: &mut G,
    query: crate::parallel_metadata::Query,
) -> Result<(), reverie::Error>
where
    G: Guest<Detcore<T>>,
    T: RecordOrReplay,
{
    require_policy(guest)?;
    let owner = LeaseOwner::from_thread_state(guest.thread_state())?;
    if query.owner != owner || guest.thread_state().parallel_local_write.is_some() {
        return Err(anyhow::anyhow!("logical-owned-file-access-unsettled-sender").into());
    }
    require_done(request(guest, Request::Permission(query)).await?)?;
    if LeaseOwner::from_thread_state(guest.thread_state())? != owner {
        return Err(anyhow::anyhow!("logical-owned-file-access-owner-changed").into());
    }
    Ok(())
}

pub(crate) async fn owned_file_permission_failure<G, T>(
    guest: &mut G,
    query: crate::parallel_metadata::Query,
) -> Result<(), reverie::Error>
where
    G: Guest<Detcore<T>>,
    T: RecordOrReplay,
{
    require_policy(guest)?;
    let owner = LeaseOwner::from_thread_state(guest.thread_state())?;
    if query.owner != owner || guest.thread_state().parallel_local_write.is_some() {
        return Err(anyhow::anyhow!("logical-owned-file-access-unsettled-sender").into());
    }
    require_done(request(guest, Request::PermissionFailure(query)).await?)?;
    if LeaseOwner::from_thread_state(guest.thread_state())? != owner {
        return Err(anyhow::anyhow!("logical-owned-file-access-owner-changed").into());
    }
    Ok(())
}

/// A noncandidate uses the ordinary ordered path. Once the original fd names
/// a minted lease, malformed arguments or stale identity refuse; they never
/// fall back to a less constrained native write.
pub(super) async fn owned_file_begin<G, T>(
    guest: &mut G,
    region: u64,
    endpoint: ComputeRegionEndpoint,
) -> Result<bool, reverie::Error>
where
    G: Guest<Detcore<T>>,
    T: RecordOrReplay,
{
    require_policy(guest)?;
    let Some(seccomp) = endpoint.seccomp() else {
        return Ok(false);
    };
    let original = seccomp.request();
    if original.number != Sysno::write as u64 {
        return Ok(false);
    }
    if original.abi
        != (NativeSyscallAbi::Linux {
            audit_arch: AUDIT_ARCH_X86_64,
        })
    {
        return Err(anyhow::anyhow!("logical-owned-file-write-abi").into());
    }
    let fd = i32::try_from(original.args[0])
        .map_err(|_| anyhow::anyhow!("logical-owned-file-write-fd-range"))?;
    let state = guest.thread_state();
    let Some(binding) = state.parallel_owned_descriptors.get(&fd).copied() else {
        return Ok(false);
    };
    let length = usize::try_from(original.args[2])
        .ok()
        .filter(|length| *length <= crate::parallel_files::MAX_OWNED_WRITE_LENGTH)
        .ok_or_else(|| anyhow::anyhow!("logical-owned-file-write-length"))?;
    if state.parallel_compute_wave != Some(region)
        || state.parallel_local_write.is_some()
        || seccomp.boundary() == 0
        || DescriptorBinding::from_thread_state(state, fd)? != binding
    {
        return Err(anyhow::anyhow!("logical-owned-file-begin-state-mismatch").into());
    }
    // Refuse a missing INFO sink before acquiring a ticket, not after a
    // successful write has become impossible to publish canonically.
    let capture = PendingInfo::new().map_err(anyhow::Error::new)?;
    let response = request(
        guest,
        Request::Begin {
            region,
            boundary: seccomp.boundary(),
            actual: endpoint.clock(),
            binding,
            length,
        },
    )
    .await?;
    let (grant, ticket) = match response {
        Response::Begin { grant, ticket } => (*grant, ticket),
        other => {
            return Err(anyhow::anyhow!("logical-owned-file-expected-begin: {other:?}").into());
        }
    };
    if grant.region != region
        || grant.boundary != seccomp.boundary()
        || grant.settlement.accounted_counter != endpoint.clock()
        || ticket.binding != binding
        || ticket.length != length
        || guest.thread_state().parallel_compute_wave != Some(region)
        || DescriptorBinding::from_thread_state(guest.thread_state(), fd)? != binding
    {
        return Err(anyhow::anyhow!("logical-owned-file-begin-grant-mismatch").into());
    }
    settle_logical_progress(guest, grant.settlement.clone())?;
    let state = guest.thread_state_mut();
    state.parallel_local_write = Some(LocalWrite {
        grant,
        ticket,
        request: original,
        capture,
        handling: false,
        attempted: false,
        completed: false,
    });
    state.parallel_compute_wave = None;
    Ok(true)
}

fn write_matches(original: NativeSyscallRequest, length: usize, call: Write) -> bool {
    let (number, args) = call.into_parts();
    original.abi
        == (NativeSyscallAbi::Linux {
            audit_arch: AUDIT_ARCH_X86_64,
        })
        && original.number == number as u64
        && original.args
            == [
                args.arg0 as u64,
                args.arg1 as u64,
                args.arg2 as u64,
                args.arg3 as u64,
                args.arg4 as u64,
                args.arg5 as u64,
            ]
        && length <= crate::parallel_files::MAX_OWNED_WRITE_LENGTH
        && usize::try_from(original.args[2]).ok() == Some(length)
}

pub(crate) async fn owned_file_write<G, T>(
    guest: &mut G,
    call: Write,
) -> Result<i64, reverie::Error>
where
    G: Guest<Detcore<T>>,
    T: RecordOrReplay,
{
    require_policy(guest)?;
    let state = guest.thread_state();
    let local = state
        .parallel_local_write
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("logical-owned-file-write-without-grant"))?;
    let binding = DescriptorBinding::from_thread_state(state, call.fd())?;
    if !local.handling
        || local.attempted
        || local.completed
        || state.parallel_compute_wave.is_some()
        || !write_matches(local.request, local.ticket.length, call)
        || local.ticket.binding != binding
        || state.parallel_owned_descriptors.get(&call.fd()) != Some(&binding)
    {
        return Err(anyhow::anyhow!("logical-owned-file-write-changed-or-repeated").into());
    }
    let ticket = local.ticket;
    // Preserve the ordinary write entry gate. Its restart errno is not a
    // valid successful local completion, so this profile refuses the run.
    if let Some(refused) = crate::syscalls::helpers::kernel_run_entry_refusal(guest)? {
        return Err(anyhow::anyhow!("logical-owned-file-entry-refused: {refused}").into());
    }
    guest
        .thread_state_mut()
        .parallel_local_write
        .as_mut()
        .ok_or_else(|| anyhow::anyhow!("logical-owned-file-write-grant-lost"))?
        .attempted = true;
    // Returning injection only: no restart/retry helper, tail injection,
    // record/replay substitution, or fabricated input authority.
    let result = guest.inject(call).await;
    let raw_result = match result {
        Ok(value) => value,
        Err(error) => -i64::from(error.into_raw()),
    };
    let binding_after = DescriptorBinding::from_thread_state(guest.thread_state(), call.fd())?;
    if binding_after != binding {
        return Err(anyhow::anyhow!("logical-owned-file-completion-descriptor-changed").into());
    }
    // Even a failed native result reaches the registry and revokes its lease;
    // it never escapes as errno 512 or releases custody through Ready.
    require_done(
        request(
            guest,
            Request::Complete {
                ticket,
                binding: binding_after,
                result: raw_result,
            },
        )
        .await?,
    )?;
    if !ticket.result_is_complete(raw_result) {
        return Err(anyhow::anyhow!("logical-owned-file-native-write-failed: {raw_result}").into());
    }
    let local = guest
        .thread_state_mut()
        .parallel_local_write
        .as_mut()
        .ok_or_else(|| anyhow::anyhow!("logical-owned-file-completion-grant-lost"))?;
    if local.ticket != ticket || !local.attempted || local.completed {
        return Err(anyhow::anyhow!("logical-owned-file-completion-mismatch").into());
    }
    local.completed = true;
    Ok(raw_result)
}

/// Called at the backend's real post-handler stopped boundary. The capture
/// stays retained across the controller wait; a late producer cannot turn an
/// extracted prefix into an apparently complete operation.
pub(super) async fn owned_file_ready<G, T>(guest: &mut G) -> Result<bool, reverie::Error>
where
    G: Guest<Detcore<T>>,
    T: RecordOrReplay,
{
    require_policy(guest)?;
    let Some(local) = guest.thread_state().parallel_local_write.as_ref() else {
        return Ok(false);
    };
    if !local.handling
        || !local.attempted
        || !local.completed
        || guest.thread_state().parallel_compute_wave.is_some()
    {
        return Err(anyhow::anyhow!("logical-owned-file-ready-before-completion").into());
    }
    let grant = local.grant.clone();
    let ticket = local.ticket;
    let capture = local.capture.clone();
    let actual = guest.read_clock().map_err(anyhow::Error::new)?;
    let records = capture.seal().map_err(anyhow::Error::new)?;
    let state = guest.thread_state();
    let ready = LogicalLocalReady {
        region: grant.region,
        boundary: grant.boundary,
        sequence: grant.sequence,
        time: state.thread_logical_time.clone(),
        accounted: state.committed_clock_value,
        actual,
        records,
    };
    let response = guest
        .send_rpc((
            state.thread_logical_time.clone(),
            state.mm_id,
            GlobalRequest::OwnedFile(Request::Ready(ready)),
        ))
        .await;
    capture.check_sealed().map_err(anyhow::Error::new)?;
    if response.0.is_some() {
        return Err(anyhow::anyhow!("logical-owned-file-ready-published-clock").into());
    }
    let next = match response.1 {
        GlobalResponse::LogicalCompute(result) => result.map_err(anyhow::Error::msg)?,
        other => {
            return Err(
                anyhow::anyhow!("logical-owned-file-ready-wrong-response: {other:?}").into(),
            );
        }
    };
    if next.region != grant.region
        || !guest
            .thread_state()
            .parallel_local_write
            .as_ref()
            .is_some_and(|local| {
                local.ticket == ticket && local.handling && local.attempted && local.completed
            })
    {
        return Err(anyhow::anyhow!("logical-owned-file-ready-grant-mismatch").into());
    }
    let amount = std::num::NonZeroU64::new(next.poll_after_rcbs)
        .ok_or_else(|| anyhow::anyhow!("logical-owned-file-ready-zero-poll"))?;
    let settlement = next
        .settlement
        .ok_or_else(|| anyhow::anyhow!("logical-owned-file-ready-missing-settlement"))?;
    if settlement.accounted_counter != actual {
        return Err(anyhow::anyhow!("logical-owned-file-ready-counter-mismatch").into());
    }
    settle_logical_progress(guest, settlement)?;
    guest.set_timer(reverie::TimerSchedule::Rcbs(amount.get()))?;
    let state = guest.thread_state_mut();
    state.parallel_compute_wave = Some(next.region);
    state.parallel_local_write = None;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use reverie::syscalls::SyscallArgs;

    use super::*;

    fn creator_state() -> crate::ThreadState<()> {
        let (config, _scheduler, proof) =
            crate::scheduler::parallel_runtime::owned_file_test_support::creator();
        let owner = proof.binding().owner;
        let mut state = crate::ThreadState::new(owner.thread, &config, ());
        state.detpid = Some(owner.process);
        state.mm_id = owner.mm;
        state.parallel_owned_task = Some(owner.lifetime);
        assert_eq!(LeaseOwner::from_thread_state(&state).unwrap(), owner);
        state
    }

    fn change_creator(state: &mut crate::ThreadState<()>, case: &str) {
        let other = crate::types::DetPid::from_raw(5);
        match case {
            "shared-thread" => state
                .file_metadata
                .lock()
                .unwrap()
                .join_holder(state.dettid),
            "shared-process" => state.file_metadata.lock().unwrap().join_holder(other),
            "unknown-holders" => {
                // An older/snapshot table without holder inventory is real
                // representable state, but never evidence of exclusivity.
                let mut value =
                    serde_json::to_value(&*state.file_metadata.lock().unwrap()).unwrap();
                assert!(value.as_object_mut().unwrap().remove("holders").is_some());
                *state.file_metadata.lock().unwrap() = serde_json::from_value(value).unwrap();
            }
            "wrong-files" => {
                state.file_metadata.lock().unwrap().files_id = crate::types::FilesId::initial(other)
            }
            "wrong-owner" => state.detpid = Some(other),
            "missing-owner" => state.parallel_owned_task = None,
            "replaced-table" => {
                let table = state.file_metadata.lock().unwrap().clone();
                state.file_metadata = std::sync::Arc::new(std::sync::Mutex::new(table));
            }
            _ => panic!("unknown test case {case}"),
        }
    }

    #[test]
    fn creator_table_requires_live_private_metadata_before_rpc() {
        let state = creator_state();
        CreatorTable::capture(&state).unwrap();
        for case in [
            "shared-thread",
            "shared-process",
            "unknown-holders",
            "wrong-files",
            "wrong-owner",
            "missing-owner",
        ] {
            let mut state = creator_state();
            change_creator(&mut state, case);
            assert!(CreatorTable::capture(&state).is_err(), "before RPC: {case}");
        }
    }

    #[test]
    fn creator_table_rechecks_owner_table_and_holders_after_rpc() {
        for case in [
            "shared-thread",
            "shared-process",
            "unknown-holders",
            "wrong-files",
            "wrong-owner",
            "missing-owner",
            "replaced-table",
        ] {
            let mut state = creator_state();
            let before = CreatorTable::capture(&state).unwrap();
            before.check(&state).unwrap();
            // These are the actual two checker calls used around each await,
            // including a changed holder inventory in the same Arc.
            change_creator(&mut state, case);
            assert!(before.check(&state).is_err(), "after RPC: {case}");
        }
    }

    #[test]
    fn local_write_keeps_all_original_operands_and_native_abi() {
        let original = NativeSyscallRequest {
            abi: NativeSyscallAbi::Linux {
                audit_arch: AUDIT_ARCH_X86_64,
            },
            number: Sysno::write as u64,
            args: [257, 0x1234_5678, 1, 19, 23, 29],
        };
        let call = |args: [u64; 6]| {
            Write::from(SyscallArgs::new(
                args[0] as usize,
                args[1] as usize,
                args[2] as usize,
                args[3] as usize,
                args[4] as usize,
                args[5] as usize,
            ))
        };
        assert!(write_matches(original, 1, call(original.args)));
        for index in 0..6 {
            let mut changed = original.args;
            changed[index] += 1;
            assert!(
                !write_matches(original, 1, call(changed)),
                "operand {index}"
            );
        }
        let mut changed = original;
        changed.abi = NativeSyscallAbi::Unverified;
        assert!(!write_matches(changed, 1, call(original.args)));
        changed.abi = NativeSyscallAbi::Linux {
            audit_arch: 0x4000_0003,
        };
        assert!(!write_matches(changed, 1, call(original.args)));
        changed = original;
        changed.number |= 0x4000_0000;
        assert!(!write_matches(changed, 1, call(original.args)));
        // Changing the retained ticket count is not an admission expansion.
        for length in [0, 2, 4096, u64::MAX] {
            changed = original;
            changed.args[2] = length;
            assert!(!write_matches(changed, 1, call(changed.args)));
        }
        for length in [0, 1, 2, 4096, crate::parallel_files::MAX_OWNED_WRITE_LENGTH] {
            changed = original;
            changed.args[2] = length as u64;
            assert!(write_matches(changed, length, call(changed.args)));
            for index in 0..6 {
                let mut altered = changed.args;
                altered[index] += 1;
                assert!(
                    !write_matches(changed, length, call(altered)),
                    "count={length} operand={index}"
                );
            }
        }
        for length in [
            crate::parallel_files::MAX_OWNED_WRITE_LENGTH + 1,
            usize::MAX,
        ] {
            changed = original;
            changed.args[2] = length as u64;
            assert!(!write_matches(changed, length, call(changed.args)));
        }
        // Linux, not a pre-read of a null buffer, decides a zero-count write.
        changed = original;
        changed.args[1] = 0;
        changed.args[2] = 0;
        assert!(write_matches(changed, 0, call(changed.args)));
    }
}
