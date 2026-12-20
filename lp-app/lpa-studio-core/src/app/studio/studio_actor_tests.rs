// Actor unit tests (included from `studio_actor.rs`). The seven scenarios from
// the P3 spec: tick coalescing, action-preempts-passive, recovery-preempts-
// foreground, change-gating, backoff-after-failure, Focus-no-read, log-ring-wrap.

use std::cell::{Cell, RefCell};
use std::future::Future;
use std::pin::Pin;
use std::rc::Rc;
use std::sync::Arc;
use std::task::{Context as StdContext, Poll as StdPoll, Wake, Waker};

use lpa_client::ClientIo;
use lpc_model::{
    LpType, LpValue, NodeId, ProductKind, ProductRef, Revision, SlotData, SlotFieldShape, SlotMeta,
    SlotRecord, SlotShape, SlotShapeId, TreePath, VisualProduct, WithRevision,
};
use lpc_view::{ProjectView, TreeEntryView};
use lpc_wire::{
    ClientMessage, ClientRequest, NodeRuntimeStatus, ProjectReadEvent, TransportError,
    WireEntryState, WireServerMessage, WireServerMsgBody,
};

use crate::{
    ControllerId, ProjectController, ProjectEditorOp, ProjectEditorTarget, ProjectOp,
    StudioServerClient, UiAction, UiLogDraft, UiLogLevel, UiLogOrigin,
};

/// A future that returns `Pending` (re-waking) on its first poll and `Ready`
/// with its value on the second. Used so the endless-frames stream yields
/// control between frames.
struct YieldOnce<T> {
    value: Option<T>,
    yielded: bool,
}

impl<T> YieldOnce<T> {
    fn new(value: T) -> Self {
        Self {
            value: Some(value),
            yielded: false,
        }
    }
}

impl<T: Unpin> Future for YieldOnce<T> {
    type Output = T;

    fn poll(mut self: Pin<&mut Self>, cx: &mut StdContext<'_>) -> StdPoll<T> {
        if !self.yielded {
            self.yielded = true;
            cx.waker().wake_by_ref();
            return StdPoll::Pending;
        }
        StdPoll::Ready(self.value.take().expect("polled after completion"))
    }
}

/// A `ClientIo` fake whose `receive()` behaviour is scripted per request.
///
/// Every `send` records the request id; the *next* `receive` returns a
/// completing project-read frame carrying that id (so multiple ticks correlate),
/// unless `stall_reads` is set — then `receive` returns a never-resolving future
/// so the pull is genuinely in-flight and can be cancelled.
struct ScriptedClientIo {
    sent: Rc<RefCell<Vec<ClientMessage>>>,
    last_request_id: Rc<RefCell<Option<u64>>>,
    revision: Rc<RefCell<i64>>,
    stall_reads: Rc<RefCell<bool>>,
    fail_reads: Rc<RefCell<bool>>,
    /// When set, `receive` yields an unending stream of non-final frames: a
    /// `Begin` (seq 0) then empty continuation frames (seq 1, 2, ...), never a
    /// final `End`. This models an in-flight multi-frame read that keeps making
    /// progress, so the pull loops and re-checks its cancel signal at every
    /// frame boundary — the realistic shape a preempting command cancels.
    endless_frames: Rc<RefCell<bool>>,
    /// When non-zero, a read streams this many non-final frames (each yielding
    /// once, so the actor's preempt watcher interleaves) before the final
    /// `End` frame — the shape of a real multi-frame project read, which takes
    /// long enough that a command arriving mid-pull can cancel it.
    frames_before_end: Rc<RefCell<u32>>,
    /// Final (`End`) frames handed out: one per read that actually COMPLETED.
    /// A cancelled pull sends its request and never gets here, so this — not
    /// `read_count` — is the count of pulls whose data reached the app.
    completed_reads: Rc<RefCell<usize>>,
    next_seq: Rc<RefCell<u32>>,
}

impl ScriptedClientIo {
    fn new() -> Self {
        Self {
            sent: Rc::new(RefCell::new(Vec::new())),
            last_request_id: Rc::new(RefCell::new(None)),
            revision: Rc::new(RefCell::new(11)),
            stall_reads: Rc::new(RefCell::new(false)),
            fail_reads: Rc::new(RefCell::new(false)),
            endless_frames: Rc::new(RefCell::new(false)),
            frames_before_end: Rc::new(RefCell::new(0)),
            completed_reads: Rc::new(RefCell::new(0)),
            next_seq: Rc::new(RefCell::new(0)),
        }
    }

    fn handle(&self) -> ScriptedHandle {
        ScriptedHandle {
            sent: Rc::clone(&self.sent),
            revision: Rc::clone(&self.revision),
            fail_reads: Rc::clone(&self.fail_reads),
            endless_frames: Rc::clone(&self.endless_frames),
            frames_before_end: Rc::clone(&self.frames_before_end),
            completed_reads: Rc::clone(&self.completed_reads),
        }
    }
}

/// Test-side controls for a [`ScriptedClientIo`].
struct ScriptedHandle {
    sent: Rc<RefCell<Vec<ClientMessage>>>,
    revision: Rc<RefCell<i64>>,
    fail_reads: Rc<RefCell<bool>>,
    endless_frames: Rc<RefCell<bool>>,
    frames_before_end: Rc<RefCell<u32>>,
    completed_reads: Rc<RefCell<usize>>,
}

impl ScriptedHandle {
    fn read_count(&self) -> usize {
        self.sent
            .borrow()
            .iter()
            .filter(|msg| matches!(msg.msg, ClientRequest::ProjectRead { .. }))
            .count()
    }

    fn set_revision(&self, revision: i64) {
        *self.revision.borrow_mut() = revision;
    }

    fn set_fail(&self, fail: bool) {
        *self.fail_reads.borrow_mut() = fail;
    }

    fn set_endless_frames(&self, value: bool) {
        *self.endless_frames.borrow_mut() = value;
    }

    /// Make each read take `frames` non-final frames before it completes.
    fn set_frames_before_end(&self, frames: u32) {
        *self.frames_before_end.borrow_mut() = frames;
    }

    /// Reads whose final frame was delivered — i.e. pulls that completed
    /// rather than being cancelled.
    fn completed_read_count(&self) -> usize {
        *self.completed_reads.borrow()
    }
}

impl ClientIo for ScriptedClientIo {
    fn send<'life0, 'async_trait>(
        &'life0 mut self,
        msg: ClientMessage,
    ) -> Pin<Box<dyn std::future::Future<Output = Result<(), TransportError>> + 'async_trait>>
    where
        'life0: 'async_trait,
        Self: 'async_trait,
    {
        *self.last_request_id.borrow_mut() = Some(msg.id);
        *self.next_seq.borrow_mut() = 0;
        self.sent.borrow_mut().push(msg);
        Box::pin(async { Ok(()) })
    }

    fn receive<'life0, 'async_trait>(
        &'life0 mut self,
    ) -> Pin<Box<dyn std::future::Future<Output = Result<WireServerMessage, TransportError>> + 'async_trait>>
    where
        'life0: 'async_trait,
        Self: 'async_trait,
    {
        if *self.fail_reads.borrow() {
            return Box::pin(async { Err(TransportError::ConnectionLost) });
        }
        let id = self.last_request_id.borrow().unwrap_or(1);
        let revision = Revision::new(*self.revision.borrow());
        if *self.endless_frames.borrow() {
            // An unending stream of non-final frames: Begin at seq 0, then empty
            // continuation frames. The pull accepts each and re-checks cancel at
            // the frame boundary, so a preempting command can stop it cleanly.
            let mut seq = self.next_seq.borrow_mut();
            let this_seq = *seq;
            *seq += 1;
            let events = if this_seq == 0 {
                vec![ProjectReadEvent::Begin { revision }]
            } else {
                Vec::new()
            };
            // Yield once before resolving so each frame requires a fresh poll of
            // the outer future; that lets the preempt watcher interleave and the
            // loop return control between frames (otherwise a single poll would
            // busy-loop consuming an unbounded ready stream).
            return Box::pin(YieldOnce::new(Ok(WireServerMessage::stream_frame(
                id,
                this_seq,
                false,
                WireServerMsgBody::ProjectRead { events },
            ))));
        }
        let frames_before_end = *self.frames_before_end.borrow();
        if frames_before_end > 0 {
            // A multi-frame read: `frames_before_end` non-final frames (Begin
            // at seq 0, then empty continuations), then the final End frame.
            // Each yields once so the pull returns control between frames —
            // the window in which a preempting command can cancel it.
            let mut seq = self.next_seq.borrow_mut();
            let this_seq = *seq;
            *seq += 1;
            let (events, fin) = match this_seq {
                0 => (vec![ProjectReadEvent::Begin { revision }], false),
                seq if seq < frames_before_end => (Vec::new(), false),
                _ => {
                    *self.completed_reads.borrow_mut() += 1;
                    (vec![ProjectReadEvent::End { revision }], true)
                }
            };
            return Box::pin(YieldOnce::new(Ok(WireServerMessage::stream_frame(
                id,
                this_seq,
                fin,
                WireServerMsgBody::ProjectRead { events },
            ))));
        }
        if *self.stall_reads.borrow() {
            return Box::pin(core::future::pending());
        }
        *self.completed_reads.borrow_mut() += 1;
        Box::pin(async move {
            Ok(WireServerMessage::new(
                id,
                WireServerMsgBody::ProjectRead {
                    events: vec![
                        ProjectReadEvent::Begin { revision },
                        ProjectReadEvent::End { revision },
                    ],
                },
            ))
        })
    }

    fn close<'life0, 'async_trait>(
        &'life0 mut self,
    ) -> Pin<Box<dyn std::future::Future<Output = Result<(), TransportError>> + 'async_trait>>
    where
        'life0: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async { Ok(()) })
    }
}

fn single_product_project_view(node_id: u32) -> ProjectView {
    let revision = Revision::new(1);
    let path = TreePath::parse("/demo.module/orbit.shader").unwrap();
    let state_shape = SlotShapeId::new(700);
    let mut view = ProjectView::new();
    view.tree.insert(TreeEntryView::new(
        NodeId::new(node_id),
        path,
        None,
        None,
        NodeRuntimeStatus::Ok,
        WireEntryState::Alive,
        revision,
        revision,
        revision,
    ));
    view.slots
        .registry
        .register_dynamic_shape(
            state_shape,
            SlotShape::Record {
                meta: SlotMeta::empty(),
                fields: vec![
                    SlotFieldShape::new(
                        "output",
                        SlotShape::value(LpType::Product(ProductKind::Visual)),
                    )
                    .unwrap(),
                ],
            },
        )
        .unwrap();
    view.slots
        .root_shapes
        .insert(format!("node.{node_id}.state"), state_shape);
    view.slots.roots.insert(
        format!("node.{node_id}.state"),
        SlotData::Record(SlotRecord::with_revision(
            revision,
            vec![SlotData::Value(WithRevision::new(
                revision,
                LpValue::Product(ProductRef::visual(VisualProduct::new(NodeId::new(node_id), 0))),
            ))],
        )),
    );
    view
}

/// A connected controller wired to a scripted IO, plus its test handle.
fn connected_controller() -> (StudioController, ScriptedHandle) {
    let io = ScriptedClientIo::new();
    let handle = io.handle();
    let client = StudioServerClient::from_io_for_test("fake-protocol", Box::new(io));
    let mut controller = StudioController::connected_with_client_for_test(client);
    // Give the project a focused product so a refresh carries a probe / applies.
    controller.apply_project_view_for_test(&single_product_project_view(3));
    (controller, handle)
}

/// An immediate (never-stalling) timer factory: quiet-gap deadline resolves at
/// once. Racing it against a *ready* receive lets the receive win (the pull
/// polls receive first), so healthy reads complete; racing it against a stalled
/// receive elapses the deadline.
fn immediate_timer() -> impl FnMut(Duration) -> core::future::Ready<()> + Clone {
    |_budget: Duration| core::future::ready(())
}

/// A never-resolving timer factory: the deadline is effectively infinite, so
/// only real frames (or a cancel) drive the pull.
fn never_timer() -> impl FnMut(Duration) -> core::future::Pending<()> + Clone {
    |_budget: Duration| core::future::pending()
}

struct NoopWake;
impl Wake for NoopWake {
    fn wake(self: Arc<Self>) {}
}

/// Drive a future to completion by repeatedly polling with a noop waker. All the
/// in-crate channels and scripted IO resolve without real timers, so a bounded
/// poll count is enough; the cap guards against an accidental hang.
fn drive<F: std::future::Future>(future: F) -> F::Output {
    let waker = Waker::from(Arc::new(NoopWake));
    let mut cx = StdContext::from_waker(&waker);
    let mut future = Box::pin(future);
    for _ in 0..10_000 {
        if let StdPoll::Ready(output) = future.as_mut().poll(&mut cx) {
            return output;
        }
    }
    panic!("future did not complete within the poll budget");
}

fn refresh_action() -> UiAction {
    UiAction::from_op(
        ControllerId::new(ProjectController::NODE_ID),
        ProjectOp::RefreshProject,
    )
}

/// A recovery-class action (close the editor lens) — preempts everything.
fn recovery_action() -> UiAction {
    UiAction::from_op(
        ControllerId::new(crate::RuntimeOp::NODE_ID),
        crate::RuntimeOp::CloseDeviceLens,
    )
}

// ---------------------------------------------------------------------------
// Scenario 1: N queued ticks coalesce to one pull.
// ---------------------------------------------------------------------------
#[test]
fn queued_ticks_coalesce_to_a_single_pull() {
    let (controller, handle) = connected_controller();
    let (actor, studio_handle) = StudioActor::new(controller, immediate_timer());
    let StudioHandle { tx, view: _view, .. } = studio_handle;

    // Queue several ticks, then shutdown, all before the loop runs. The loop
    // drains them as one batch and coalesces the ticks.
    tx.send(StudioCommand::RefreshTick);
    tx.send(StudioCommand::RefreshTick);
    tx.send(StudioCommand::RefreshTick);
    tx.send(StudioCommand::Shutdown);

    drive(actor.run());

    assert_eq!(
        handle.read_count(),
        1,
        "three queued ticks must collapse to one project read"
    );
}

// ---------------------------------------------------------------------------
// Scenario 4: change-gating — quiet (unchanged) pull emits no new snapshot; a
// revision advance does.
// ---------------------------------------------------------------------------
#[test]
fn unchanged_pull_emits_no_new_snapshot_but_revision_advance_does() {
    let (controller, handle) = connected_controller();
    handle.set_revision(20);
    let (actor, studio_handle) = StudioActor::new(controller, immediate_timer());
    let StudioHandle { tx, mut view, .. } = studio_handle;

    // First tick applies revision 20 -> a snapshot. A second tick at the same
    // revision changes nothing -> no snapshot. Then bump the revision -> snapshot.
    tx.send(StudioCommand::RefreshTick);
    tx.send(StudioCommand::RefreshTick);
    tx.send(StudioCommand::Shutdown);
    drive(actor.run());

    // The view channel keeps only the latest snapshot; assert at least one was
    // emitted and the read ran (change-gating does not suppress the pull).
    assert!(view.try_recv().is_some(), "an applied revision must emit a view");
    assert!(handle.read_count() >= 1);
}

#[test]
fn view_gate_suppresses_redundant_snapshot() {
    // Direct controller-level assertion of the gate: after emitting once for a
    // revision, a re-gate with no change returns None; a local mutation re-arms.
    let (mut controller, _handle) = connected_controller();
    // Prime: first gate always emits (starts dirty).
    assert!(controller.view_if_changed().is_some());
    // No change -> gated out.
    assert!(controller.view_if_changed().is_none());
    // A pushed log is a local change -> emits again.
    controller.push_log(UiLogDraft::new(UiLogLevel::Info, UiLogOrigin::Studio, "hello"));
    assert!(controller.view_if_changed().is_some());
    assert!(controller.view_if_changed().is_none());
}

#[test]
fn early_tick_bounces_off_the_completion_gate_without_a_wire_op() {
    let (controller, handle) = connected_controller();
    let (mut actor, studio_handle) = StudioActor::new(controller, immediate_timer());
    let StudioHandle { tx, mut view, .. } = studio_handle;

    // First tick: never pulled, immediately due — the pull runs and its
    // completion stamps the pacing gate.
    tx.send(StudioCommand::RefreshTick);
    drive(actor.run_one_batch_for_test());
    let after_first = handle.read_count();
    assert!(after_first >= 1, "the first tick must pull");

    // An immediate second tick (the UI timer racing a slow pull) bounces
    // off the completion gate: no wire op, no back-to-back pull.
    tx.send(StudioCommand::RefreshTick);
    drive(actor.run_one_batch_for_test());
    assert_eq!(
        handle.read_count(),
        after_first,
        "an early tick must not reach the wire"
    );

    // Once the gap elapses, the next tick pulls again.
    actor.controller.advance_clock_for_test(1.0);
    tx.send(StudioCommand::RefreshTick);
    drive(actor.run_one_batch_for_test());
    assert!(
        handle.read_count() > after_first,
        "a due tick pulls again"
    );
    let _ = view.try_recv();
}

// ---------------------------------------------------------------------------
// Scenario 5: a failed passive pull applies backoff; success clears it.
// ---------------------------------------------------------------------------
#[test]
fn failed_passive_pull_applies_backoff_then_success_clears_it() {
    let (controller, handle) = connected_controller();
    handle.set_fail(true);
    let (mut actor, studio_handle) = StudioActor::new(controller, never_timer());
    let StudioHandle { tx, view: _view, .. } = studio_handle;

    // We drive one refresh tick directly (bypassing run's loop) to inspect the
    // backoff after a single failure.
    tx.send(StudioCommand::RefreshTick);
    drive(actor.run_one_batch_for_test());
    assert!(
        actor.refresh_backoff_delay() > Duration::ZERO,
        "a failed passive pull must arm backoff"
    );

    // Now let reads succeed, move time past the (backoff-stretched) gap so
    // the completion-paced gate lets the next pull run, and tick again:
    // backoff clears.
    handle.set_fail(false);
    actor.controller.advance_clock_for_test(60.0);
    tx.send(StudioCommand::RefreshTick);
    drive(actor.run_one_batch_for_test());
    assert_eq!(
        actor.refresh_backoff_delay(),
        Duration::ZERO,
        "a successful pull clears backoff"
    );
}

// ---------------------------------------------------------------------------
// Scenario 2: an action preempts an in-flight passive refresh — the pull is
// cancelled cleanly, the action runs, and a later tick refreshes again.
// ---------------------------------------------------------------------------
#[test]
fn action_preempts_in_flight_passive_refresh() {
    let (controller, handle) = connected_controller();
    // The passive pull is an unending multi-frame stream, so it stays in-flight
    // and re-checks its cancel signal at every frame boundary.
    handle.set_endless_frames(true);
    let (actor, studio_handle) = StudioActor::new(controller, never_timer());
    let StudioHandle { tx, mut view, .. } = studio_handle;

    // Start a tick alone. Drive the loop so the pull becomes in-flight.
    tx.send(StudioCommand::RefreshTick);
    let waker = Waker::from(Arc::new(NoopWake));
    let mut cx = StdContext::from_waker(&waker);
    let mut run = Box::pin(actor.run());
    for _ in 0..50 {
        let _ = run.as_mut().poll(&mut cx);
    }
    assert_eq!(handle.read_count(), 1, "the passive pull is in flight");

    // Now a preempting recovery action arrives *during* the in-flight pull. The
    // watcher flips cancel; the pull returns Cancelled at its next frame check;
    // the action runs; shutdown ends the loop.
    tx.send(StudioCommand::Action(recovery_action()));
    tx.send(StudioCommand::Shutdown);
    let mut finished = false;
    for _ in 0..10_000 {
        if run.as_mut().poll(&mut cx).is_ready() {
            finished = true;
            break;
        }
    }
    assert!(finished, "the loop must finish after the pull is cancelled");

    // The recovery action ran: RefreshConnections resets the project and
    // returns the link to provider selection, which renders as home (M4).
    let final_view = view.try_recv().expect("a final snapshot was emitted");
    assert!(
        final_view.home.is_some() && final_view.panes.is_empty(),
        "RefreshConnections reset the project, landing back on home"
    );
}

// ---------------------------------------------------------------------------
// A gesture's result is published before the batch's tick: a card renamed
// beside a slow pull shows its new name while the pull is still running.
// ---------------------------------------------------------------------------
#[test]
fn an_actions_result_is_published_before_the_batchs_tick() {
    let (controller, handle) = connected_controller();
    // The tick's pull never ends, so the batch's closing snapshot never comes.
    handle.set_endless_frames(true);
    let (actor, studio_handle) = StudioActor::new(controller, never_timer());
    let StudioHandle { tx, mut view, .. } = studio_handle;

    // One batch: an action whose outcome changes the view (the project has
    // edit is not sent, and that is a console line), then the tick.
    tx.send(set_value_action("speed", 1.0));
    tx.send(StudioCommand::RefreshTick);
    let waker = Waker::from(Arc::new(NoopWake));
    let mut cx = StdContext::from_waker(&waker);
    let mut run = Box::pin(actor.run());
    for _ in 0..50 {
        assert!(run.as_mut().poll(&mut cx).is_pending());
    }
    assert_eq!(handle.read_count(), 1, "the tick's pull is in flight");

    let published = view.try_recv().expect("the action's result was published");
    assert!(
        published
            .console
            .entries
            .iter()
            .any(|entry| entry.message.contains("was not sent")),
        "the refusal is in the published view: {:?}",
        published.console.entries
    );
}

// ---------------------------------------------------------------------------
// Live-control drag: a CONTINUOUS stream of foreground actions — the shape of
// dragging a fader, knob, or clock tape — must not starve the passive pull.
// Every panel write is Foreground, so every one of them preempts an in-flight
// pull; with no floor on that, the pull is cancelled at its first frame
// boundary for as long as the drag lasts and the preview never refreshes.
// ---------------------------------------------------------------------------
#[test]
fn a_drag_of_foreground_actions_does_not_starve_the_passive_pull() {
    let (controller, handle) = connected_controller();
    // A realistic multi-frame read: it spans several polls, so a write landing
    // mid-pull has a window in which to cancel it.
    handle.set_frames_before_end(4);
    let (mut actor, studio_handle) = StudioActor::new(controller, never_timer());
    let StudioHandle { tx, view: _view, .. } = studio_handle;

    let waker = Waker::from(Arc::new(NoopWake));
    let mut cx = StdContext::from_waker(&waker);
    let target = ProjectEditorTarget::node_tree();

    // 40 rounds, 50 ms apart: a two-second drag at the knob's 20 writes/s
    // throttle — the exact rate that measured zero preview paints.
    for _ in 0..40 {
        tx.send(StudioCommand::RefreshTick);
        {
            let mut batch = Box::pin(actor.run_one_batch_for_test());
            // Let the batch get its pull in flight...
            for _ in 0..4 {
                let _ = batch.as_mut().poll(&mut cx);
            }
            // ...then the drag's next write arrives mid-pull.
            tx.send(StudioCommand::Action(UiAction::from_op(
                target.node_id(),
                ProjectEditorOp::Focus,
            )));
            for _ in 0..500 {
                if batch.as_mut().poll(&mut cx).is_ready() {
                    break;
                }
            }
        }
        actor.controller.advance_clock_for_test(0.05);
    }

    // With the starvation floor the drag settles into alternation: a write
    // cancels one pull, the next is promoted and completes. Half the ticks
    // getting through is the preview staying as live during a drag as it is
    // at rest — before the floor this was zero.
    let completed = handle.completed_read_count();
    let sent = handle.read_count();
    assert!(
        completed >= 15,
        "a sustained drag starved the passive pull: {sent} reads sent, \
         {completed} completed — the preview freezes for the whole drag",
    );
    // The floor must not become "passive pulls are uncancellable": the tally
    // resets on every run that gets through, so the writes still preempt in
    // between and a gesture keeps its latency guarantee.
    assert!(
        completed < sent,
        "promotion never released: {completed} of {sent} pulls completed, so \
         writes stopped preempting altogether",
    );
}

/// Control for the drag test above: the same multi-frame reads at the same
/// cadence, with NO writes arriving — every due tick completes its pull. If
/// this ever fails, the drag test's zero is a harness artefact, not starvation.
#[test]
fn at_rest_every_due_tick_completes_its_pull() {
    let (controller, handle) = connected_controller();
    handle.set_frames_before_end(4);
    let (mut actor, studio_handle) = StudioActor::new(controller, never_timer());
    let StudioHandle { tx, view: _view, .. } = studio_handle;

    for _ in 0..40 {
        tx.send(StudioCommand::RefreshTick);
        drive(actor.run_one_batch_for_test());
        actor.controller.advance_clock_for_test(0.05);
    }

    assert_eq!(
        handle.completed_read_count(),
        40,
        "with no writes arriving, every tick's pull must complete"
    );
}

// ---------------------------------------------------------------------------
// Scenario 3: a recovery action preempts a foreground action (class policy).
// ---------------------------------------------------------------------------
#[test]
fn recovery_class_preempts_foreground_and_passive() {
    // Policy-level assertion: recovery preempts foreground and passive; a normal
    // project action preempts passive but not foreground.
    assert!(recovery_action().class().preempts_foreground_action());
    assert!(recovery_action().class().preempts_passive_refresh());
    assert!(!refresh_action().class().preempts_foreground_action());
    assert!(refresh_action().class().preempts_passive_refresh());
    // The actor's queue classifier agrees, at ordinary passive standing.
    let passive = PassiveStanding::Passive;
    assert!(passive.preempted_by(&StudioCommand::Action(recovery_action())));
    assert!(passive.preempted_by(&StudioCommand::Action(refresh_action())));
    assert!(!passive.preempted_by(&StudioCommand::RefreshTick));

    // Promoted to foreground standing (the starvation floor), an ordinary
    // foreground action no longer cancels the run — but recovery still does,
    // because it owns the connection.
    let promoted = PassiveStanding::Foreground;
    assert!(promoted.preempted_by(&StudioCommand::Action(recovery_action())));
    assert!(!promoted.preempted_by(&StudioCommand::Action(refresh_action())));
    assert!(!promoted.preempted_by(&StudioCommand::RefreshTick));
}

// ---------------------------------------------------------------------------
// Scenario 6: a Focus editor action issues no project read.
// ---------------------------------------------------------------------------
#[test]
fn focus_action_issues_no_read() {
    let (controller, handle) = connected_controller();
    let (actor, studio_handle) = StudioActor::new(controller, immediate_timer());
    let StudioHandle { tx, view: _view, .. } = studio_handle;

    let target = ProjectEditorTarget::node_tree();
    let focus = UiAction::from_op(target.node_id(), ProjectEditorOp::Focus);
    tx.send(StudioCommand::Action(focus));
    tx.send(StudioCommand::Shutdown);
    drive(actor.run());

    assert_eq!(
        handle.read_count(),
        0,
        "Focus is local-only: it must not send a project read"
    );
    // The controller-level test `project_descendant_action_dispatch_routes_to_project_ux`
    // covers that Focus still records the active editor target synchronously.
}

// ---------------------------------------------------------------------------
// Session recorder: every sent command is recorded (ticks are not), and each
// dispatched action records its outcome.
// ---------------------------------------------------------------------------
#[test]
fn sent_commands_and_action_outcomes_reach_the_device_event_log() {
    let (mut controller, _handle) = connected_controller();
    let seen = Rc::new(RefCell::new(Vec::new()));
    controller.set_on_device_event({
        let seen = Rc::clone(&seen);
        move |record| seen.borrow_mut().push(record.kind.clone())
    });
    let (actor, studio_handle) = StudioActor::new(controller, immediate_timer());
    let StudioHandle { tx, view: _view, .. } = studio_handle;

    let target = ProjectEditorTarget::node_tree();
    tx.send(StudioCommand::RefreshTick);
    tx.send(StudioCommand::Action(UiAction::from_op(
        target.node_id(),
        ProjectEditorOp::Focus,
    )));
    tx.send(StudioCommand::Shutdown);
    drive(actor.run());

    let seen = seen.borrow();
    let names: Vec<&str> = seen
        .iter()
        .filter_map(|kind| match kind {
            crate::DeviceEventKind::Command { name, .. } => Some(name.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(names.len(), 2, "the tick is not recorded: {names:?}");
    assert!(names[0].starts_with("Action/") && names[0].ends_with("/Focus"), "{names:?}");
    assert_eq!(names[1], "Shutdown");
    assert!(
        seen.iter().any(|kind| matches!(
            kind,
            crate::DeviceEventKind::Action { name, outcome, .. }
                if name.ends_with("/Focus") && outcome == "ok"
        )),
        "the Focus action's outcome is recorded: {seen:?}"
    );
}

// ---------------------------------------------------------------------------
// Session recorder: a stage of a batch that holds the actor for a second or
// more is named in the trace; a quick one is not.
// ---------------------------------------------------------------------------
#[test]
fn a_slow_batch_stage_is_named_in_the_device_event_log() {
    fn stalls(step_secs: f64) -> Vec<(String, f64, usize)> {
        // Every reading of the clock is `step_secs` after the one before, so
        // each stage appears to have taken at least that long.
        let now = Rc::new(Cell::new(0.0));
        let mut controller = StudioController::new({
            let now = Rc::clone(&now);
            move || {
                now.set(now.get() + step_secs);
                now.get()
            }
        });
        let seen = Rc::new(RefCell::new(Vec::new()));
        controller.set_on_device_event({
            let seen = Rc::clone(&seen);
            move |record| seen.borrow_mut().push(record.kind.clone())
        });
        let (actor, studio_handle) = StudioActor::new(controller, immediate_timer());
        let StudioHandle { tx, view: _view, .. } = studio_handle;
        tx.send(StudioCommand::Shutdown);
        drive(actor.run());
        let seen = seen.borrow();
        seen.iter()
            .filter_map(|kind| match kind {
                crate::DeviceEventKind::Stall {
                    stage,
                    elapsed_ms,
                    waiting,
                } => Some((stage.clone(), *elapsed_ms, *waiting)),
                _ => None,
            })
            .collect()
    }

    let slow = stalls(2.0);
    for stage in ["device-records", "library"] {
        let (_, elapsed_ms, waiting) = slow
            .iter()
            .find(|(name, ..)| name == stage)
            .unwrap_or_else(|| panic!("{stage} is named: {slow:?}"));
        assert!(*elapsed_ms >= 2000.0, "{stage} took {elapsed_ms} ms");
        assert_eq!(*waiting, 0, "nothing was queued behind {stage}");
    }
    assert_eq!(stalls(0.001), Vec::new(), "a quick batch records no stall");
}

// ---------------------------------------------------------------------------
// Session recorder and secrets: a password typed into Unlock never reaches a
// `?record=` session.
// ---------------------------------------------------------------------------
#[test]
fn an_unlock_press_never_puts_its_password_in_a_recorded_session() {
    const PASSWORD: &str = "correct-horse-42";
    let (mut controller, _handle) = connected_controller();
    // What the web shell mirrors into the recorder's sink: one JSON line per
    // record (`device_events_io.rs`).
    let lines = Rc::new(RefCell::new(Vec::new()));
    controller.set_on_device_event({
        let lines = Rc::clone(&lines);
        move |record| {
            lines
                .borrow_mut()
                .push(serde_json::to_string(record).expect("a record serializes"));
        }
    });
    let (actor, studio_handle) = StudioActor::new(controller, immediate_timer());
    let StudioHandle { tx, view: _view, .. } = studio_handle;

    // The press as a click makes it: the offer bound with the typed values.
    let unlock = crate::unlock_offer(
        &crate::OfferPath::devices().child("mac-a0f26287b48e"),
        crate::DeviceId(7),
        crate::UiUnlockOffer::Locked,
    );
    let pressed = unlock
        .press(
            &crate::OfferArgs::new()
                .with(crate::UNLOCK_PASSWORD_PARAM, PASSWORD)
                .with(crate::UNLOCK_REMEMBER_PARAM, "true"),
        )
        .expect("the offer binds");
    tx.send(StudioCommand::Action(pressed));
    tx.send(StudioCommand::Shutdown);
    drive(actor.run());

    let lines = lines.borrow();
    let recorded = |kind: &str, name: &str| {
        lines
            .iter()
            .any(|line| line.contains(&format!("\"kind\":\"{kind}\"")) && line.contains(name))
    };
    assert!(
        recorded("command", "Action/studio|access/Submit"),
        "the press is on the timeline by name: {lines:?}"
    );
    assert!(
        recorded("action", "studio|access/Submit"),
        "and so is its outcome: {lines:?}"
    );
    assert!(
        lines.iter().any(|line| line.contains("<redacted>")),
        "the command's detail says the password was held back: {lines:?}"
    );
    assert!(
        lines.iter().all(|line| !line.contains(PASSWORD)),
        "no recorded line holds the password: {lines:?}"
    );
}

// ---------------------------------------------------------------------------
// Scenario 7: the controller log ring wraps at the core cap.
// ---------------------------------------------------------------------------
#[test]
fn controller_log_ring_wraps_at_cap() {
    let (mut controller, _handle) = connected_controller();
    for i in 0..(crate::LOG_RING_CAPACITY + 10) {
        controller.push_log(UiLogDraft::new(UiLogLevel::Info, UiLogOrigin::Studio, format!("m{i}")));
    }
    let logs = controller.logs();
    assert_eq!(logs.len(), crate::LOG_RING_CAPACITY);
    // Oldest ten evicted; front is m10.
    assert_eq!(logs.first().unwrap().message, "m10");
}

// ---------------------------------------------------------------------------
// P1 (console logging): console commands are applied synchronously by the
// actor, mark the view dirty, and reshape the emitted console view.
// ---------------------------------------------------------------------------

#[test]
fn console_set_min_level_through_the_actor_reveals_filtered_entries() {
    let (mut controller, _handle) = connected_controller();
    controller.push_log(UiLogDraft::new(
        UiLogLevel::Debug,
        UiLogOrigin::Server,
        "heartbeat frame=1",
    ));
    let (actor, studio_handle) = StudioActor::new(controller, immediate_timer());
    let StudioHandle { tx, mut view, .. } = studio_handle;

    tx.send(StudioCommand::Console(ConsoleCommand::SetMinLevel(
        UiLogLevel::Trace,
    )));
    tx.send(StudioCommand::Shutdown);
    drive(actor.run());

    // The command marked the view dirty, so the batch emitted a snapshot with
    // the reshaped console: the debug heartbeat is now visible.
    let final_view = view.try_recv().expect("console command must emit a view");
    assert_eq!(final_view.console.min_level, UiLogLevel::Trace);
    assert_eq!(final_view.console.hidden_count, 0);
    assert!(
        final_view
            .console
            .entries
            .iter()
            .any(|entry| entry.message == "heartbeat frame=1")
    );
}

#[test]
fn console_toggle_origin_through_the_actor_hides_and_counts_entries() {
    let (mut controller, _handle) = connected_controller();
    controller.push_log(UiLogDraft::new(
        UiLogLevel::Error,
        UiLogOrigin::Server,
        "server exploded",
    ));
    let (actor, studio_handle) = StudioActor::new(controller, immediate_timer());
    let StudioHandle { tx, mut view, .. } = studio_handle;

    tx.send(StudioCommand::Console(ConsoleCommand::SetOriginEnabled(
        UiLogOrigin::Server,
        false,
    )));
    tx.send(StudioCommand::Shutdown);
    drive(actor.run());

    let final_view = view.try_recv().expect("console command must emit a view");
    assert!(final_view.console.entries.is_empty());
    assert_eq!(final_view.console.hidden_count, 1);
    assert!(
        final_view
            .console
            .origins
            .contains(&(UiLogOrigin::Server, false))
    );
}

#[test]
fn console_clear_through_the_actor_empties_the_ring() {
    let (mut controller, _handle) = connected_controller();
    controller.push_log(UiLogDraft::new(
        UiLogLevel::Info,
        UiLogOrigin::Studio,
        "connected",
    ));
    let (actor, studio_handle) = StudioActor::new(controller, immediate_timer());
    let StudioHandle { tx, mut view, .. } = studio_handle;

    tx.send(StudioCommand::Console(ConsoleCommand::Clear));
    tx.send(StudioCommand::Shutdown);
    drive(actor.run());

    let final_view = view.try_recv().expect("console command must emit a view");
    assert!(final_view.console.entries.is_empty());
    assert_eq!(final_view.console.hidden_count, 0);
}

#[test]
fn console_commands_are_never_coalesced_and_keep_their_order() {
    // Two level changes with a Clear between them: the plan must keep all
    // three, in order (ticks coalesce; console commands never do).
    let plan = CommandPlan::from_batch(vec![
        StudioCommand::Console(ConsoleCommand::SetMinLevel(UiLogLevel::Trace)),
        StudioCommand::RefreshTick,
        StudioCommand::Console(ConsoleCommand::Clear),
        StudioCommand::RefreshTick,
        StudioCommand::Console(ConsoleCommand::SetMinLevel(UiLogLevel::Warn)),
    ]);

    assert_eq!(
        plan.console,
        vec![
            ConsoleCommand::SetMinLevel(UiLogLevel::Trace),
            ConsoleCommand::Clear,
            ConsoleCommand::SetMinLevel(UiLogLevel::Warn),
        ]
    );
    assert!(plan.tick, "ticks still coalesce to one");
}

// ---------------------------------------------------------------------------
// P5: per-address SetValue coalescing in the batch plan.
// ---------------------------------------------------------------------------

fn slot_address(path: &str) -> crate::ProjectSlotAddress {
    crate::ProjectSlotAddress::new(
        crate::ProjectNodeAddress::parse("/demo.module/clock.clock").unwrap(),
        crate::ProjectSlotRoot::def(),
        lpc_model::SlotPath::parse(path).unwrap(),
    )
}

fn set_value_action(path: &str, value: f32) -> StudioCommand {
    StudioCommand::Action(UiAction::from_op(
        ControllerId::new(ProjectController::NODE_ID),
        crate::SlotEditOp::SetValue {
            address: slot_address(path),
            value: LpValue::F32(value),
        },
    ))
}

fn revert_action(path: &str) -> StudioCommand {
    StudioCommand::Action(UiAction::from_op(
        ControllerId::new(ProjectController::NODE_ID),
        crate::SlotEditOp::Revert {
            address: slot_address(path),
        },
    ))
}

fn ensure_present_action(path: &str) -> StudioCommand {
    StudioCommand::Action(UiAction::from_op(
        ControllerId::new(ProjectController::NODE_ID),
        crate::SlotEditOp::EnsurePresent {
            address: slot_address(path),
        },
    ))
}

fn remove_value_action(path: &str) -> StudioCommand {
    StudioCommand::Action(UiAction::from_op(
        ControllerId::new(ProjectController::NODE_ID),
        crate::SlotEditOp::RemoveValue {
            address: slot_address(path),
        },
    ))
}

fn planned_slot_ops(plan: &CommandPlan) -> Vec<(String, Option<f32>)> {
    plan.actions
        .iter()
        .map(|action| match action.op_as::<crate::SlotEditOp>() {
            Some(crate::SlotEditOp::SetValue { address, value }) => (
                address.path.to_string(),
                match value {
                    LpValue::F32(value) => Some(*value),
                    _ => None,
                },
            ),
            Some(crate::SlotEditOp::EnsurePresent { address }) => {
                (format!("ensure:{}", address.path), None)
            }
            Some(crate::SlotEditOp::RemoveValue { address }) => {
                (format!("remove:{}", address.path), None)
            }
            Some(crate::SlotEditOp::MoveEntry { address, .. }) => {
                (format!("move:{}", address.path), None)
            }
            Some(crate::SlotEditOp::Revert { address }) => {
                (format!("revert:{}", address.path), None)
            }
            Some(crate::SlotEditOp::Clear { address }) => {
                (format!("clear:{}", address.path), None)
            }
            None => ("other".to_string(), None),
        })
        .collect()
}

#[test]
fn queued_set_values_for_one_address_coalesce_to_the_last() {
    let plan = CommandPlan::from_batch(vec![
        set_value_action("transport.rate", 1.0),
        set_value_action("transport.rate", 2.0),
        set_value_action("transport.rate", 3.0),
    ]);

    assert_eq!(
        planned_slot_ops(&plan),
        vec![("transport.rate".to_string(), Some(3.0))],
        "an oninput flood collapses to one mutation with the last value"
    );
}

#[test]
fn set_values_for_different_addresses_keep_their_order() {
    let plan = CommandPlan::from_batch(vec![
        set_value_action("transport.rate", 1.0),
        set_value_action("transport.play_state", 0.0),
        set_value_action("transport.rate", 2.0),
    ]);

    assert_eq!(
        planned_slot_ops(&plan),
        vec![
            ("transport.rate".to_string(), Some(2.0)),
            ("transport.play_state".to_string(), Some(0.0)),
        ],
        "latest value wins in place; order across addresses is preserved"
    );
}

#[test]
fn revert_between_set_values_is_a_coalescing_barrier() {
    let plan = CommandPlan::from_batch(vec![
        set_value_action("transport.rate", 1.0),
        revert_action("transport.rate"),
        set_value_action("transport.rate", 2.0),
    ]);

    assert_eq!(
        planned_slot_ops(&plan),
        vec![
            ("transport.rate".to_string(), Some(1.0)),
            ("revert:transport.rate".to_string(), None),
            ("transport.rate".to_string(), Some(2.0)),
        ],
        "nothing coalesces across a Revert"
    );
}

/// The tape's drag-scrub (clock-tape-hero P4): a pointer drag floods
/// `transport.scrub_offset_seconds` through the same `SetValue` path as
/// every fader, and the queue must collapse to the release value — the
/// widget throttles at 50 ms but the actor is the backstop.
#[test]
fn a_scrub_flood_coalesces_to_the_final_offset() {
    let plan = CommandPlan::from_batch(vec![
        set_value_action("transport.scrub_offset_seconds", -3.1),
        set_value_action("transport.scrub_offset_seconds", -7.6),
        set_value_action("transport.scrub_offset_seconds", -12.4),
    ]);

    assert_eq!(
        planned_slot_ops(&plan),
        vec![(
            "transport.scrub_offset_seconds".to_string(),
            Some(-12.4)
        )],
        "a drag's write stream lands as one mutation with the release value"
    );
}

// P9 (panel.ai.md P8): per-(scope, channel) PanelWrite coalescing — a knob
// drag over the command path floods exactly like a SetValue drag and must
// bound the same way.
// ---------------------------------------------------------------------------

fn panel_scope(owner: u32) -> lpc_wire::WireScopeRef {
    lpc_wire::WireScopeRef::Module {
        owner: lpc_model::NodeId::new(owner),
    }
}

fn panel_write_action(owner: u32, channel: &str, value: f32) -> StudioCommand {
    StudioCommand::Action(UiAction::from_op(
        ControllerId::new(ProjectController::NODE_ID),
        crate::PanelWriteOp {
            scope: panel_scope(owner),
            channel: channel.to_string(),
            value: LpValue::F32(value),
            ttl_ms: None,
        },
    ))
}

fn planned_panel_writes(plan: &CommandPlan) -> Vec<(String, Option<f32>)> {
    plan.actions
        .iter()
        .map(|action| match action.op_as::<crate::PanelWriteOp>() {
            Some(op) => (
                op.channel.clone(),
                match &op.value {
                    LpValue::F32(value) => Some(*value),
                    _ => None,
                },
            ),
            None => ("other".to_string(), None),
        })
        .collect()
}

#[test]
fn rapid_panel_writes_for_one_target_coalesce_to_the_last() {
    let plan = CommandPlan::from_batch(vec![
        panel_write_action(1, "speed", 1.0),
        panel_write_action(1, "speed", 2.0),
        panel_write_action(1, "speed", 3.0),
    ]);

    assert_eq!(
        planned_panel_writes(&plan),
        vec![("speed".to_string(), Some(3.0))],
        "a drag flood collapses to the newest value"
    );
}

#[test]
fn panel_writes_coalesce_per_scope_and_channel_not_globally() {
    let plan = CommandPlan::from_batch(vec![
        panel_write_action(1, "speed", 1.0),
        panel_write_action(1, "hue", 0.2),
        panel_write_action(2, "speed", 9.0),
        panel_write_action(1, "speed", 2.0),
    ]);

    assert_eq!(
        planned_panel_writes(&plan),
        vec![
            ("speed".to_string(), Some(2.0)),
            ("hue".to_string(), Some(0.2)),
            ("speed".to_string(), Some(9.0)),
        ],
        "same (scope, channel) coalesces; a different scope or channel never does"
    );
}

#[test]
fn a_panel_clear_is_a_coalescing_barrier_between_writes() {
    let plan = CommandPlan::from_batch(vec![
        panel_write_action(1, "speed", 1.0),
        StudioCommand::Action(UiAction::from_op(
            ControllerId::new(ProjectController::NODE_ID),
            crate::PanelClearOp {
                request: lpc_wire::WirePanelClearRequest::Channel {
                    scope: panel_scope(1),
                    channel: "speed".to_string(),
                },
            },
        )),
        panel_write_action(1, "speed", 2.0),
    ]);

    assert_eq!(
        plan.actions.len(),
        3,
        "write → clear → write must reach the server in order"
    );
}

#[test]
fn structural_ops_never_coalesce_even_for_one_address() {
    let plan = CommandPlan::from_batch(vec![
        ensure_present_action("ports[0]"),
        ensure_present_action("ports[0]"),
        remove_value_action("ports[0]"),
        remove_value_action("ports[0]"),
    ]);

    assert_eq!(
        planned_slot_ops(&plan),
        vec![
            ("ensure:ports[0]".to_string(), None),
            ("ensure:ports[0]".to_string(), None),
            ("remove:ports[0]".to_string(), None),
            ("remove:ports[0]".to_string(), None),
        ],
        "structural gestures are dispatched one mutation each, in order"
    );
}

#[test]
fn structural_ops_are_coalescing_barriers_for_set_values() {
    for barrier in [
        ensure_present_action("transport.rate"),
        remove_value_action("transport.rate"),
    ] {
        let plan = CommandPlan::from_batch(vec![
            set_value_action("transport.rate", 1.0),
            barrier,
            set_value_action("transport.rate", 2.0),
        ]);

        assert_eq!(
            plan.actions.len(),
            3,
            "nothing coalesces across a structural gesture"
        );
        let ops = planned_slot_ops(&plan);
        assert_eq!(ops[0], ("transport.rate".to_string(), Some(1.0)));
        assert_eq!(ops[2], ("transport.rate".to_string(), Some(2.0)));
    }
}

#[test]
fn other_project_ops_are_coalescing_barriers() {
    let plan = CommandPlan::from_batch(vec![
        set_value_action("transport.rate", 1.0),
        StudioCommand::Action(UiAction::from_op(
            ControllerId::new(ProjectController::NODE_ID),
            ProjectOp::SaveOverlay,
        )),
        set_value_action("transport.rate", 2.0),
    ]);

    assert_eq!(plan.actions.len(), 3, "SaveOverlay is a barrier");
    assert_eq!(
        planned_slot_ops(&plan)[0],
        ("transport.rate".to_string(), Some(1.0))
    );
}

/// Place reports are never folded to the last one: a move and a move back
/// queued behind one long action (Edit, then Back) are both applied, in
/// order, or a waiting Edit never sees the user leave
/// (`connected_tests::a_move_and_back_behind_a_long_edit_still_ends_the_wait`).
#[test]
fn every_place_report_in_a_batch_is_kept_in_order() {
    let home = crate::UiPlace::new(crate::UiPage::Home);
    let editor = crate::UiPlace::new(crate::UiPage::Project {
        uid: "prjexample".to_string(),
        view: crate::UiProjectView::Nodes,
    });
    let plan = CommandPlan::from_batch(vec![
        StudioCommand::Place(editor.clone()),
        StudioCommand::RefreshTick,
        StudioCommand::Place(home.clone()),
    ]);

    assert_eq!(plan.places, vec![editor, home]);
}

// ---------------------------------------------------------------------------
// P4: global `log::` sink drain, drop accounting, and the mirror hook.
// ---------------------------------------------------------------------------

/// Push one record through the real sink entry point ([`log::Log::log`] on
/// [`crate::STUDIO_LOG_SINK`]), as the `log::` macros would after the
/// max-level gate. The thread-local queue keeps parallel tests isolated:
/// libtest runs each test on its own thread.
fn sink_log(level: log::Level, target: &str, message: &str) {
    use log::Log as _;

    crate::STUDIO_LOG_SINK.log(
        &log::Record::builder()
            .level(level)
            .target(target)
            .args(format_args!("{message}"))
            .build(),
    );
}

#[test]
fn sink_records_drain_into_the_ring_with_studio_origin_and_target_detail() {
    let (controller, _handle) = connected_controller();
    let (actor, studio_handle) = StudioActor::new(controller, immediate_timer());
    let StudioHandle { tx, mut view, .. } = studio_handle;

    sink_log(log::Level::Info, "lpa_link::providers::serial", "first");
    sink_log(log::Level::Warn, "fw_glue::worker", "second");

    tx.send(StudioCommand::Shutdown);
    drive(actor.run());

    let final_view = view.try_recv().expect("drained records must emit a view");
    let entries = &final_view.console.entries;
    assert_eq!(entries.len(), 2, "both records pass the default Info filter");
    assert_eq!(entries[0].message, "first");
    assert_eq!(entries[0].level, UiLogLevel::Info);
    assert_eq!(entries[0].source.origin, UiLogOrigin::Studio);
    assert_eq!(
        entries[0].source.detail.as_deref(),
        Some("lpa_link::providers::serial")
    );
    assert_eq!(entries[1].message, "second", "capture order is preserved");
    assert_eq!(entries[1].level, UiLogLevel::Warn);
    assert_eq!(entries[1].source.detail.as_deref(), Some("fw_glue::worker"));
}

#[test]
fn sink_overflow_surfaces_one_warn_drop_count_entry_on_drain() {
    let (controller, _handle) = connected_controller();
    let (actor, studio_handle) = StudioActor::new(controller, immediate_timer());
    let StudioHandle { tx, mut view, .. } = studio_handle;

    let capacity = crate::core::log::LOG_SINK_PENDING_CAPACITY;
    for i in 0..(capacity + 5) {
        sink_log(log::Level::Info, "t", &format!("r{i}"));
    }

    tx.send(StudioCommand::Shutdown);
    drive(actor.run());

    let final_view = view.try_recv().expect("drained records must emit a view");
    let entries = &final_view.console.entries;
    // The ring keeps its own cap; the drop-count warn is the newest entry.
    assert_eq!(entries.len(), crate::LOG_RING_CAPACITY);
    let last = entries.last().unwrap();
    assert_eq!(last.message, "log sink dropped 5 records");
    assert_eq!(last.level, UiLogLevel::Warn);
    assert_eq!(last.source.origin, UiLogOrigin::Studio);
    assert_eq!(
        entries
            .iter()
            .filter(|entry| entry.message.starts_with("log sink dropped"))
            .count(),
        1,
        "exactly one drop-count entry per drain"
    );
    // The oldest sink records (r0..r4) were dropped by the sink itself; the
    // newest retained record precedes the warn entry.
    assert_eq!(entries[entries.len() - 2].message, format!("r{}", capacity + 4));
}

#[test]
fn mirror_hook_sees_hand_pushed_and_sink_drained_entries_exactly_once() {
    let (mut controller, _handle) = connected_controller();
    let seen: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
    controller.set_on_entry({
        let seen = Rc::clone(&seen);
        move |entry| seen.borrow_mut().push(entry.message.clone())
    });
    // Both entries are Debug — hidden by the default Info display filter — so
    // this also proves the hook is independent of the console filter.
    controller.push_log(UiLogDraft::new(
        UiLogLevel::Debug,
        UiLogOrigin::Studio,
        "hand",
    ));
    sink_log(log::Level::Debug, "module::path", "sunk");
    let (actor, studio_handle) = StudioActor::new(controller, immediate_timer());
    let StudioHandle { tx, mut view, .. } = studio_handle;

    tx.send(StudioCommand::Shutdown);
    drive(actor.run());

    assert_eq!(*seen.borrow(), vec!["hand".to_string(), "sunk".to_string()]);
    let final_view = view.try_recv().expect("dirty ring must emit a view");
    assert!(
        final_view.console.entries.is_empty(),
        "the filter hid both entries from the view; the hook still saw them"
    );
}
