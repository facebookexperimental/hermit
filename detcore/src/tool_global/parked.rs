/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

use reverie::Errno;

use super::*;

impl GlobalState {
    pub(super) async fn recv_request_resources(
        &self,
        from: Tid,
        pid: DetPid,
        resources: Resources,
        mm: Option<MmId>,
    ) -> (SchedulerRpcResult<ResumeStatus>, Option<LogicalTime>) {
        self.recv_grant_resources(from, pid, resources, mm, RpcOrigin::DirectRequestResources)
            .await
    }

    pub(super) async fn recv_grant_resources(
        &self,
        from: Tid,
        pid: DetPid,
        resources: Resources,
        mm: Option<MmId>,
        origin: RpcOrigin,
    ) -> (SchedulerRpcResult<ResumeStatus>, Option<LogicalTime>) {
        let (result, time, stack) = self
            .recv_resources_with_origin(from, pid, resources, mm, origin, ControlCapability::None)
            .await;
        assert!(
            stack.is_none(),
            "internal grants cannot consume boundary stack requests"
        );
        self.resource_grant_reply(from, result, time)
    }

    pub(super) fn resource_grant_reply(
        &self,
        from: Tid,
        result: SchedulerRpcResult<ResourceReply>,
        time: Option<LogicalTime>,
    ) -> (SchedulerRpcResult<ResumeStatus>, Option<LogicalTime>) {
        match result {
            SchedulerRpcResult::Continue(ResourceReply::Grant(status)) => {
                (SchedulerRpcResult::Continue(status), time)
            }
            SchedulerRpcResult::ThreadExited => (SchedulerRpcResult::ThreadExited, None),
            SchedulerRpcResult::Continue(ResourceReply::ObserveSignal(_)) => {
                self.sched.lock().unwrap().fail_parked(
                    DetTid::from_raw(from.as_raw()),
                    ProtocolFailure::UnexpectedControl,
                );
                (SchedulerRpcResult::ThreadExited, None)
            }
        }
    }

    pub(super) async fn recv_resume_parked(
        &self,
        from: Tid,
        mm: MmId,
        ticket: ResumeTicket,
        site: reverie::CallbackSignalSite,
    ) -> GlobalResponse {
        let tid = DetTid::from_raw(from.as_raw());
        let response = Ivar::new();
        let prepared = {
            let mut sched = self.lock_rpc_scheduler(false).await;
            match sched.parked_resume_resources(ticket, tid, mm, site) {
                Ok(resources) => {
                    let posted = sched.post_control(
                        tid,
                        mm,
                        ControlIntent::Resume {
                            ticket,
                            site,
                            response: response.clone(),
                        },
                    );
                    posted.map(|()| resources)
                }
                Err(error) => Err(error),
            }
        };
        let (pid, resources) = match prepared {
            Ok(value) => value,
            Err(error) => {
                self.sched.lock().unwrap().fail_parked(tid, error);
                return GlobalResponse::ThreadExited;
            }
        };
        let answer = response.await;
        match self
            .finish_resource_response(from, pid, resources, Some(mm), answer)
            .await
            .0
        {
            SchedulerRpcResult::Continue(reply) => GlobalResponse::ResumeParkedRequest(reply),
            SchedulerRpcResult::ThreadExited => GlobalResponse::ThreadExited,
        }
    }

    pub(super) async fn recv_signal_dequeued(
        &self,
        tid: DetTid,
        mm: MmId,
        guest_time: DetTime,
        pid: DetPid,
        identity: reverie::SignalTaskIdentity,
        dequeue: reverie::SignalDequeue,
    ) -> (Option<LogicalTime>, GlobalResponse) {
        let mut sched = self.lock_rpc_scheduler(true).await;
        let validation = sched
            .real_timers
            .validate_effect(pid, tid, mm, identity, dequeue.process);
        let result = validation.and_then(|live| {
            if live && !sched.backend_failed() {
                let mut clock = self.global_time.lock().unwrap();
                if self.cfg.logical_parallel_frontiers()
                    && sched.logical_effect_is_exclusive(tid).is_err()
                    && guest_time.as_nanos() > clock.as_nanos()
                {
                    crate::scheduler::exit_on_scheduler_refusal(
                        &"logical-frontier-signal-clock-without-effect",
                    );
                }
                clock.update_global_time(tid, guest_time.as_nanos(), guest_time.inherited_nanos());
            }
            sched.apply_signal_dequeue(pid, tid, dequeue)
        });
        if let Err(error) = result {
            sched.fail_parked(tid, ProtocolFailure::Timer(error));
        }
        let terminal = sched.backend_failed() || matches!(result, Ok(DequeueAck::Retired { .. }));
        (
            None,
            GlobalResponse::SignalDequeued {
                ack: result,
                terminal,
            },
        )
    }
}

pub(crate) async fn signal_dequeued<G, T>(
    guest: &mut G,
    dequeue: reverie::SignalDequeue,
) -> Result<(), Errno>
where
    G: Guest<Detcore<T>>,
    T: RecordOrReplay,
{
    if guest.signal_control_mode() != reverie::BackendSignalControlMode::ToolControlled {
        return Ok(());
    }
    let current_identity = guest.signal_task_identity();
    let state = guest.thread_state();
    let identity = state.signal_task_identity.ok_or(Errno::EIO)?;
    if current_identity.is_some_and(|current| current != identity)
        || identity.process != dequeue.process
    {
        return Err(Errno::EIO);
    }
    let request = GlobalRequest::SignalDequeued {
        detpid: state.detpid.ok_or(Errno::EIO)?,
        identity,
        dequeue,
    };
    // This is consuming notification, not an ordinary request that can be
    // replaced by ThreadExited/tail injection after irreversible removal.
    let (_, response) = guest
        .send_rpc((state.thread_logical_time.clone(), state.mm_id, request))
        .await;
    match response {
        GlobalResponse::SignalDequeued {
            ack: Ok(DequeueAck::Applied { sequence } | DequeueAck::Retired { sequence }),
            ..
        } if sequence == dequeue.sequence => Ok(()),
        _ => Err(Errno::EIO),
    }
}

pub(crate) async fn terminate_protocol<G, T>(guest: &mut G, failure: ProtocolFailure) -> !
where
    G: Guest<Detcore<T>>,
    T: RecordOrReplay,
{
    let state = guest.thread_state();
    let _ = guest
        .send_rpc((
            state.thread_logical_time.clone(),
            state.mm_id,
            GlobalRequest::ParkedProtocolFailure(failure),
        ))
        .await;
    if let Some(context) = guest.parked_signal_failure_context() {
        let _ = guest.cancel_parked_signal(context).await;
    }
    // Existing backend supervision consumes the failure. No guest errno,
    // normal exit or retry can erase an irreversible publication/removal.
    futures::future::pending().await
}

pub(crate) async fn parked_wait_request<G, T>(
    guest: &mut G,
    resources: Resources,
    policy: ParkedWaitPolicy,
) -> ResumeStatus
where
    G: Guest<Detcore<T>>,
    T: RecordOrReplay,
{
    // Reverie decides whether this callback is a controlled parked site. A
    // backend without signal control, or one whose Tool did not opt into
    // signal dequeues, answers `None`, so no backend identity is checked here.
    let Some(site) = guest.parked_signal_site() else {
        // The unmodeled callback keeps its existing ordinary completion.
        // Process publication does not invent an interruption for this site.
        return resource_request(guest, resources).await;
    };
    capable_resource_request(
        guest,
        resources,
        ControlCapability::ParkedWait { policy, site },
    )
    .await
}

/// The serial KVM waitid handler lends its complete child selector while it
/// has no checked-out scratch or modified application signal mask.
pub(crate) async fn child_wait_request<G, T>(guest: &mut G, spec: ChildWaitSpec) -> ResumeStatus
where
    G: Guest<Detcore<T>>,
    T: RecordOrReplay,
{
    if !guest.config().backend.emulates_child_waits
        || guest.signal_control_mode() != reverie::BackendSignalControlMode::ToolControlled
    {
        terminate_protocol(guest, ProtocolFailure::Unsupported).await;
    }
    let Some(site) = guest.parked_signal_site() else {
        terminate_protocol(guest, ProtocolFailure::Unsupported).await;
    };
    let state = guest.thread_state();
    let parent = state.detpid.expect("registered process");
    let mut resources = Resources::new(state.dettid);
    resources.insert(ResourceID::WaitChild { parent, spec }, Permission::R);
    resources.fyi("wait-child-lifecycle");
    capable_resource_request(guest, resources, ControlCapability::ChildWait { site }).await
}

/// Only an actual original scalar read with a witnessed zero-effect EAGAIN
/// may lend its queued polling request to the parked signal protocol.
pub(crate) async fn polled_read_request<G, T>(
    guest: &mut G,
    call: reverie::syscalls::Read,
    resources: Resources,
) -> ResumeStatus
where
    G: Guest<Detcore<T>>,
    T: RecordOrReplay,
{
    // As in `parked_wait_request`, the Reverie query alone decides whether
    // this read has a controlled site.
    if resources.poll_attempt > 0
        && let Some(site) = guest.polled_read_signal_site(call)
    {
        return capable_resource_request(guest, resources, ControlCapability::PolledRead { site })
            .await;
    }
    resource_request(guest, resources).await
}

pub(super) async fn capable_resource_request<G, T>(
    guest: &mut G,
    mut resources: Resources,
    capability: ControlCapability,
) -> ResumeStatus
where
    G: Guest<Detcore<T>>,
    T: RecordOrReplay,
{
    // A parked request publishes the guest's mask as an ordinary one does
    // (`resource_request`).
    resources.guest_signal_mask = publish_request_guest_mask(guest, &resources);
    // Direct parked callers bypass resource_request. Retain the local fact
    // across cancellation, as the ordinary request and exit paths do.
    resources.passes_descriptors_out |= guest.thread_state().passed_descriptors_out_unreported;
    let pid = guest.thread_state().detpid.expect("registered process");
    let response = send_and_update_time(
        guest,
        GlobalRequest::ParkedRequest(resources, pid, capability),
    )
    .await
    .1;
    let mut reply = match response {
        GlobalResponse::ParkedRequest(reply) => reply,
        _ => terminate_protocol(guest, ProtocolFailure::UnexpectedControl).await,
    };
    loop {
        let control = match reply {
            ResourceReply::Grant(ResumeStatus::Signaled(None))
                if matches!(capability, ControlCapability::ChildWait { .. }) =>
            {
                // The ordinary None constructor is task cancellation; the
                // RPC's incarnation/tombstone checks must consume it as
                // ThreadExited. Only a real caught observation may return
                // None to this child-wait caller as an interrupted syscall.
                terminate_protocol(guest, ProtocolFailure::UnexpectedControl).await
            }
            ResourceReply::Grant(status) => return status,
            ResourceReply::ObserveSignal(control) => *control,
        };
        if guest.parked_signal_site() != Some(control.site)
            || control.request.dettid != guest.thread_state().dettid
            || control.request.mm != guest.thread_state().mm_id
        {
            terminate_protocol(guest, ProtocolFailure::Identity).await;
        }
        let ticket = {
            let wait = control.continuation;
            let lease = control.lease;
            let observation = match guest.observe_parked_signal(control.site, lease).await {
                Ok(result) => result,
                Err(error) => terminate_protocol(guest, ProtocolFailure::Observation(error)).await,
            };
            let finish = match observation.stop {
                reverie::SignalObservationStop::NoEligibleSignal => {
                    ObservationFinish::ResumeSameWait
                }
                reverie::SignalObservationStop::Caught(selection) => {
                    ObservationFinish::InterruptForCaught {
                        selection,
                        // The removal the selection made.
                        dequeue: observation.steps.iter().rev().find_map(|step| match step {
                            reverie::SignalObservationStep::Caught { dequeue } => Some(*dequeue),
                            _ => None,
                        }),
                    }
                }
                reverie::SignalObservationStop::Fatal(selection) => {
                    ObservationFinish::Terminate { selection }
                }
            };
            let ack = match send_and_update_time(
                guest,
                GlobalRequest::FinishParkedObservation {
                    wait,
                    lease,
                    site: control.site,
                    finish,
                },
            )
            .await
            .1
            {
                GlobalResponse::FinishParkedObservation(Ok(ack)) => ack,
                GlobalResponse::FinishParkedObservation(Err(error)) => {
                    terminate_protocol(guest, error).await
                }
                _ => terminate_protocol(guest, ProtocolFailure::UnexpectedControl).await,
            };
            match (ack, finish) {
                (FinishAck::AwaitResume(ticket), ObservationFinish::ResumeSameWait) => ticket,
                (FinishAck::Interrupted, ObservationFinish::InterruptForCaught { .. }) => {
                    return ResumeStatus::Signaled(None);
                }
                (FinishAck::Terminate, ObservationFinish::Terminate { selection }) => {
                    match guest.terminate_from_parked_signal(selection).await {
                        Ok(never) => match never {},
                        Err(error) => {
                            terminate_protocol(guest, ProtocolFailure::Observation(error)).await
                        }
                    }
                }
                _ => terminate_protocol(guest, ProtocolFailure::UnexpectedControl).await,
            }
        };
        let Some(current_site) = guest.parked_signal_site() else {
            terminate_protocol(guest, ProtocolFailure::Identity).await;
        };
        reply = match send_and_update_time(
            guest,
            GlobalRequest::ResumeParkedRequest {
                ticket,
                current_site,
            },
        )
        .await
        .1
        {
            GlobalResponse::ResumeParkedRequest(reply) => reply,
            _ => terminate_protocol(guest, ProtocolFailure::UnexpectedControl).await,
        };
    }
}
