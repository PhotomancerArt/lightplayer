//! Single-owner actor around the [`StudioController`].
//!
//! One task owns the controller. Every input — user actions and timer-driven
//! refresh ticks — arrives as a [`StudioCommand`] on an ordered queue; the actor
//! drains a batch, coalesces redundant ticks, runs pending actions ahead of
//! ticks, executes, and emits **one change-gated snapshot** per processed batch.
//! This replaces the web crate's `Option<StudioController>` take/put,
//! generation counters, cancel flags, and 25 ms spin loops with queue semantics.
//!
//! # Preemption
//!
//! Preemption is class-driven priority, applied through the pull loop's explicit
//! [`CancelSignal`]. While a passive [`RefreshTick`](StudioCommand::RefreshTick)
//! pull is in flight, the actor concurrently watches the command queue; if a
//! command whose [`ActionClass`](crate::ActionClass) preempts a passive refresh
//! arrives, the actor flips the shared cancel flag. The pull observes it at the
//! next frame boundary and returns `Cancelled` cleanly (no dropped stream); the
//! preempting action then runs, and refresh resumes on the next tick.
//!
//! Priority is not starvation, so the rule has a floor. A live control is a
//! CONTINUOUS stream of foreground writes, and under the plain rule every one
//! of them cancelled the pull at its first frame boundary — the preview froze
//! for the whole drag. After
//! [`PASSIVE_PREEMPTIONS_BEFORE_PROMOTION`](crate::PASSIVE_PREEMPTIONS_BEFORE_PROMOTION)
//! consecutive cancels the next passive run is promoted to a foreground
//! action's [`PassiveStanding`], so only recovery work — which owns the
//! connection — still preempts it. Both passive lanes (the lens project pull
//! and the runtime cards' frame feeds) run at one standing per tick.
//!
//! # Runtime neutrality
//!
//! The loop is a plain `async fn` ([`StudioActor::run`]) with no runtime
//! dependency, so tests drive it with a bare waker and wasm drives it under
//! `spawn_local`. It builds the pull's [`ProgressDeadline`] from a caller-
//! supplied timer factory (native `sleep` / wasm `setTimeout`).

use core::future::Future;
use core::pin::pin;
use core::task::{Context, Poll};
use core::time::Duration;
use std::cell::{Cell, RefCell};
use std::rc::Rc;

use lpa_client::{CancelSignal, ProgressDeadline};

use crate::app::studio::console_command::ConsoleCommand;
use crate::app::studio::studio_command::StudioCommand;
use crate::app::studio::studio_view_channel::{
    CommandReceiver, CommandSender, StudioViewReceiver, StudioViewSender, command_channel,
    studio_view_channel,
};
use crate::core::log::take_pending_records;
use crate::{
    ControllerId, ProjectRefreshOutcome, RuntimeOp, SlotEditOp, StudioController, UiAction,
    UiLogDraft, UiLogLevel, UiLogOrigin, UiStudioView, UxUpdate, UxUpdateSink,
};

/// How long one awaited stage of a batch may hold the actor before the
/// trace says so ([`StudioActor::note_stage`]). A healthy stage is tens of
/// milliseconds; a second is already a card the user watches not move.
const ACTOR_STALL_MS: f64 = 1000.0;

/// The surface the UI holds after spawning the actor: a sender for commands, a
/// receiver for change-gated view snapshots, and a read-only cell carrying the
/// delay the UI timer should wait before the next `RefreshTick`. This is the
/// *entire* boundary the web crate sees — no controller handle, no take/put.
pub struct StudioHandle {
    /// Enqueue commands (user actions and refresh ticks).
    pub tx: CommandSender,
    /// Receive change-gated `UiStudioView` snapshots.
    pub view: StudioViewReceiver,
    /// Shared next-tick delay (cadence + backoff), maintained by the actor. The
    /// UI timer reads it each tick via [`StudioHandle::next_refresh_delay`], so
    /// no cadence policy lives in the view layer (Q3).
    pub delay: Rc<Cell<Duration>>,
}

impl StudioHandle {
    /// The delay the UI timer should wait before enqueuing the next
    /// [`StudioCommand::RefreshTick`]: the connection's cadence interval
    /// (data in core, per Q3) plus any active passive-refresh backoff. The web
    /// shell reads this each tick, so no cadence policy lives in the view layer.
    pub fn next_refresh_delay(&self) -> Duration {
        self.delay.get()
    }
}

/// A shared, single-threaded cancel flag handed to the pull loop.
///
/// The actor flips it when a preempting command arrives; the in-flight pull
/// observes it at a frame boundary. `Rc<Cell<bool>>` is enough because the actor
/// and its pull run on one task (`?Send`).
#[derive(Clone, Default)]
struct SharedCancel {
    cancelled: Rc<Cell<bool>>,
}

impl SharedCancel {
    fn new() -> Self {
        Self::default()
    }

    fn set(&self) {
        self.cancelled.set(true);
    }

    fn reset(&self) {
        self.cancelled.set(false);
    }
}

impl CancelSignal for SharedCancel {
    fn is_cancelled(&self) -> bool {
        self.cancelled.get()
    }
}

/// Construction options for secondary actors.
///
/// The global `log::` sink has ONE per-thread pending queue and
/// [`take_pending_records`] is a destructive `mem::take` — so exactly one
/// actor per thread may drain it. The app's main actor keeps the default
/// (`drain_logs: true`); every additional actor on the same thread (the
/// docs-sim hosts) must pass `drain_logs: false` or it silently steals
/// the main console's records.
#[derive(Clone, Copy, Debug)]
pub struct StudioActorOptions {
    /// Drain the global `log::` sink into this controller's console ring
    /// each batch. True for the app's single main actor only.
    pub drain_logs: bool,
}

impl Default for StudioActorOptions {
    fn default() -> Self {
        Self { drain_logs: true }
    }
}

/// The actor: owns the controller and drives it from the command queue.
///
/// Tick policy is per session (runtime-pool P2): the passive pull follows
/// the LENS session, non-lens sessions get the slow status
/// heartbeat, and cadence/backoff live on the sessions themselves — the
/// controller derives the published delay as the minimum over sessions.
pub struct StudioActor<MakeTimer> {
    controller: StudioController,
    commands: CommandReceiver,
    view_out: StudioViewSender,
    /// Builds a fresh quiet-gap timer for a pull's [`ProgressDeadline`]. Native
    /// callers pass a `sleep`-backed factory; wasm callers a `setTimeout` one.
    make_timer: MakeTimer,
    /// Shared with the [`StudioHandle`]: the delay the UI timer waits before the
    /// next tick (min over sessions of cadence/heartbeat + backoff),
    /// refreshed each batch.
    delay: Rc<Cell<Duration>>,
    options: StudioActorOptions,
    /// Consecutive passive runs (project pull + card feeds) that ended in
    /// preemption. At [`PASSIVE_PREEMPTIONS_BEFORE_PROMOTION`] the next run is
    /// promoted to foreground standing so a continuous gesture stream — a
    /// live-control drag — cannot starve it. Reset by any run that got through.
    ///
    /// [`PASSIVE_PREEMPTIONS_BEFORE_PROMOTION`]: crate::PASSIVE_PREEMPTIONS_BEFORE_PROMOTION
    preempted_passive_runs: u8,
}

/// The standing an in-flight passive run holds against the command queue.
///
/// Both variants are the *existing* class semantics, just applied at
/// different priorities — there is no new preemption axis, only a promotion
/// between the two the class model already defines.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PassiveStanding {
    /// Normal standing: anything that preempts a passive refresh — every
    /// foreground action, every recovery action — cancels the run.
    Passive,
    /// Promoted after [`PASSIVE_PREEMPTIONS_BEFORE_PROMOTION`] consecutive
    /// preemptions: the run now has a foreground action's standing, so only
    /// what preempts a foreground action (recovery work, which owns the
    /// connection) cancels it. This is the starvation floor.
    ///
    /// [`PASSIVE_PREEMPTIONS_BEFORE_PROMOTION`]: crate::PASSIVE_PREEMPTIONS_BEFORE_PROMOTION
    Foreground,
}

impl PassiveStanding {
    /// Whether a queued command cancels a passive run holding this standing.
    fn preempted_by(self, command: &StudioCommand) -> bool {
        // A queued console command, tick, or shutdown does not preempt an
        // in-flight pull: console mutations are display-side and can wait for
        // the batch after the pull completes.
        // An attachment is synchronous installation work, same as console;
        // a cross-tab library ping is background gallery staleness;
        // settings are synchronous store mutations, same as console;
        // agent feedback is a synchronous mirror mutation, same as console.
        let StudioCommand::Action(action) = command else {
            return false;
        };
        match self {
            PassiveStanding::Passive => action.class().preempts_passive_refresh(),
            PassiveStanding::Foreground => action.class().preempts_foreground_action(),
        }
    }
}

impl<MakeTimer, Timer> StudioActor<MakeTimer>
where
    MakeTimer: FnMut(Duration) -> Timer + Clone + 'static,
    Timer: Future<Output = ()> + 'static,
{
    /// Create an actor plus the [`StudioHandle`] the UI keeps.
    ///
    /// `make_timer` is the platform timer factory used to build each pull's
    /// progress deadline. Call [`StudioActor::run`] to drive the loop (wasm:
    /// under `spawn_local`; tests: under a bare waker).
    pub fn new(controller: StudioController, make_timer: MakeTimer) -> (Self, StudioHandle) {
        Self::new_with_options(controller, make_timer, StudioActorOptions::default())
    }

    /// [`StudioActor::new`] with explicit [`StudioActorOptions`] — the
    /// docs-sim hosts use this to opt out of the global log-sink drain.
    pub fn new_with_options(
        mut controller: StudioController,
        make_timer: MakeTimer,
        options: StudioActorOptions,
    ) -> (Self, StudioHandle) {
        let (tx, commands) = command_channel();
        let (view_out, view) = studio_view_channel();
        // The session recorder's command feed: every command, stamped as it
        // is sent, into the device event log (skipped kinds and secret-safe
        // details: `studio_command_summary`).
        commands.set_send_observer({
            let recorder = controller.device_event_recorder();
            move |command| {
                if let Some((name, detail)) =
                    crate::app::studio::studio_command_summary::summarize_command(command)
                {
                    recorder.record(None, None, crate::DeviceEventKind::Command { name, detail });
                }
            }
        });
        // Agent run futures report progress (and stage edits) through the
        // same command queue the UI feeds; hand the controller a sender
        // before it takes ownership.
        controller.set_agent_command_sender(tx.clone());
        // The Graph's page applies its input to core's editor directly and
        // tells the actor what changed on the same queue.
        controller.set_graph_command_sender(tx.clone());
        // Access conversations (login on connect, device-store writes)
        // report back on the same queue.
        controller.set_access_command_sender(tx.clone());
        // The agent host bridge polls its engine-verdict cell on the SAME
        // platform timer the pull deadlines use (boxed for the dyn seam).
        let mut agent_timer = make_timer.clone();
        controller
            .set_agent_timer(move |delay| Box::pin(agent_timer(delay)) as crate::AgentTimerFuture);
        // The device effects layer waits on the SAME platform timer the pull
        // deadlines use, and pushes every link event, timer fire and port
        // arrival back onto THIS queue — which is what makes the fold
        // synchronous and invariant I7 structural rather than a rule someone
        // has to remember.
        let mut device_timer = make_timer.clone();
        controller.set_device_timer(move |delay| {
            Box::pin(device_timer(delay)) as crate::DeviceTimerFuture
        });
        controller.set_device_input_sink({
            let tx = tx.clone();
            move |input| tx.send(StudioCommand::Device(input))
        });
        // The initial project sync's progress deadline runs on the same
        // platform timer (see StudioController::set_sync_timer): without it a
        // device reset mid-read hangs "Syncing project" forever.
        let mut sync_timer = make_timer.clone();
        controller
            .set_sync_timer(move |delay| Box::pin(sync_timer(delay)) as crate::AgentTimerFuture);
        // Seed the shared delay from the controller's initial per-session
        // policy so the UI timer has a sane first interval before the
        // first batch runs.
        let delay = Rc::new(Cell::new(controller.next_refresh_interval()));
        let actor = Self {
            controller,
            commands,
            view_out,
            make_timer,
            delay: Rc::clone(&delay),
            options,
            preempted_passive_runs: 0,
        };
        (actor, StudioHandle { tx, view, delay })
    }

    /// Run the command loop until all senders drop or a
    /// [`StudioCommand::Shutdown`] is processed.
    ///
    /// Each iteration: await a coalesced command batch, plan it (coalesce ticks,
    /// order actions first), execute, then emit a snapshot if the
    /// controller's change gate says the view changed — once after the
    /// batch's actions, so a gesture's result never waits behind the tick,
    /// and once at the end.
    pub async fn run(mut self) {
        // Emit the initial view so the UI has a first snapshot before any command.
        self.emit_if_changed();

        while let Some(batch) = self.commands.recv_coalesced().await {
            if !self.process_batch(batch).await {
                break;
            }
        }
    }

    /// Process one coalesced batch. Returns `false` when a `Shutdown` was seen
    /// (the loop should stop after this batch is fully processed).
    async fn process_batch(&mut self, batch: Vec<StudioCommand>) -> bool {
        let plan = CommandPlan::from_batch(batch);

        // Console commands are synchronous state mutations with no async work;
        // apply them first (in queue order, never coalesced) so the batch's
        // final snapshot reflects the reshaped console. Actions run next
        // (preemption-as-priority); the coalesced tick runs after. Shutdown
        // only ends the loop after the batch is processed.
        if let Some(attachment) = plan.attach_library {
            self.controller.attach_library(attachment.0);
        }
        if plan.library_changed {
            self.controller.request_library_refresh();
        }
        if let Some(visible) = plan.page_visibility {
            self.controller.set_device_feeds_page_visible(visible);
        }
        if let Some(rows) = plan.account_boards {
            self.controller.set_account_boards(rows);
        }
        for answer in plan.account_answers {
            self.controller.account_board_answered(answer);
        }
        if !plan.account_pictures.is_empty() {
            self.controller
                .take_account_board_pictures(plan.account_pictures);
        }
        if let Some(reach) = plan.bluetooth_reach {
            self.controller.set_bluetooth_reach(reach);
        }
        for place in plan.places {
            self.controller.set_place(place);
        }
        for command in plan.console {
            self.controller.apply_console_command(command);
        }
        for command in plan.settings {
            self.controller.apply_settings_command(command);
        }
        for command in plan.access {
            self.controller.apply_access_command(command);
        }
        for command in plan.network {
            self.controller.apply_network_command(command);
        }
        for command in plan.project_stages {
            self.controller.apply_project_stage_command(command);
        }
        // Before the device folds: what other tabs hold is what this
        // batch's device inputs are read against.
        for (from, note) in plan.board_hold {
            self.controller.on_hold_note(from, note);
        }
        for event in plan.hold_edge {
            self.controller.on_hold_edge_event(event);
        }
        for feedback in plan.agent {
            self.controller.apply_agent_feedback(feedback);
        }
        if let Some(note) = plan.graph {
            self.controller.apply_graph_note(note);
        }
        // Device folds run BEFORE this batch's actions, and each is
        // synchronous (invariant I7 — the fold never awaits device IO). A
        // gesture that lands beside a burst of link events therefore acts on
        // evidence that already includes them, which is what stops a card
        // from being clicked in a state it has already left.
        for step in plan.device {
            match step {
                DeviceStep::Input(input) => self.controller.fold_device_input(input),
                DeviceStep::Hotplug(edge) => self.controller.note_device_hotplug(edge),
            }
        }
        // The one asynchronous half: registry writes the folds asked for.
        let stage = self.stage_started();
        self.controller.settle_device_records().await;
        self.note_stage("device-records", stage);
        let acted = !plan.actions.is_empty();
        for action in plan.actions {
            self.run_action(action).await;
        }
        // What the gestures did is published now, not after the tick's pull
        // and the graph and library settles: a rename's new name reaches its
        // card at once instead of waiting behind a slow wire read. The
        // batch's last snapshot still follows below (change-gated).
        if acted {
            self.emit_if_changed();
        }
        // A login step parked because the editor lens holds that board.s
        // wire runs through the lens.s own client (BLE M6).
        let stage = self.stage_started();
        self.controller.run_access_lens_step().await;
        self.note_stage("access-step", stage);
        // The same for a Wi‑Fi step.
        let stage = self.stage_started();
        self.controller.run_network_lens_step().await;
        self.note_stage("network-step", stage);
        if plan.tick {
            // One tick command fans into the lens-bound project pull plus
            // the slow per-session status heartbeats. Heartbeats issue no
            // wire operation (they drain session-buffered logs and surface
            // state changes), so each session still sees at most one wire
            // op per batch.
            //
            // Both passive lanes (project pull, card feeds) run at ONE
            // standing, decided before the tick: either both are ordinary
            // passive work, or — after a starving run of preemptions — both
            // are promoted for this tick, so a drag cannot freeze the
            // project preview and the runtime cards' ▶ feeds independently.
            let standing = self.passive_standing();
            let stage = self.stage_started();
            let refresh_preempted = self.run_refresh_tick(standing).await;
            self.note_stage("project-pull", stage);
            self.controller.run_due_heartbeats();
            // LAST in the tick: the card frame feed is a picture, and
            // nothing structural should wait behind one. A no-op unless a
            // card is showing its ▶ tab on a running runtime.
            let stage = self.stage_started();
            let feed_preempted = self.run_card_feed_tick(standing).await;
            self.note_stage("card-feed", stage);
            self.note_passive_run_end(refresh_preempted || feed_preempted);
        }
        // The Graph: open the project on it, or bring it back in step with
        // its files, while it is the place.
        let stage = self.stage_started();
        self.controller.settle_graph().await;
        self.note_stage("graph", stage);
        // Re-hydrate the gallery / release closed projects' locks when due
        // (attach or LibraryChanged with no action in the batch; actions
        // settle inside dispatch).
        let stage = self.stage_started();
        self.controller.settle_library().await;
        self.note_stage("library", stage);

        self.emit_if_changed();
        self.publish_refresh_delay();
        if plan.shutdown {
            // A running sim is a worker, and a worker nobody terminates
            // outlives the page that started it. The LAST thing this loop
            // does is stop the ones this tab (or this docs host) started.
            self.controller.power_off_sims();
        }
        !plan.shutdown
    }

    /// Refresh the shared next-tick delay the UI timer reads: the minimum
    /// over sessions of lens cadence (tightened during a post-apply verdict
    /// chase, plus that session's backoff) and heartbeat due-times — all
    /// core policy on the controller. Called after each processed batch so
    /// a lens change, a chase window, or a backoff bump takes effect on
    /// the next tick.
    fn publish_refresh_delay(&self) {
        self.delay.set(self.controller.next_refresh_interval());
    }

    /// Dispatch a user action through the controller.
    ///
    /// Progressive updates emitted while a long action runs are forwarded to the
    /// view channel so intermediate state reaches the UI mid-op (matching the
    /// retired web `apply_update` path). A `View` snapshot replaces the live
    /// view; an `Activity` update mutates the latest live view in place (via
    /// [`UiStudioView::apply_activity`]) and republishes it; a `Log` is appended
    /// to that live view. The final change-gated snapshot is still emitted by
    /// `process_batch`.
    async fn run_action(&mut self, action: UiAction) {
        let publisher = self.view_out.publisher();
        // The controller's stamping clock, shared so progressive `Log` drafts
        // get real timestamps: these entries never pass through `push_log`
        // (the producer already buffered a copy for the ring).
        let clock = self.controller.clock();
        // The live view the progressive updates mutate. `Activity`/`Log` updates
        // are deltas against the most recent full `View` snapshot.
        let live: Rc<RefCell<Option<UiStudioView>>> = Rc::new(RefCell::new(None));
        let updates = UxUpdateSink::new({
            let live = Rc::clone(&live);
            move |update| match update {
                UxUpdate::View(view) => {
                    *live.borrow_mut() = Some(view.clone());
                    publisher.send(view);
                }
                UxUpdate::Activity {
                    target,
                    status,
                    activity,
                } => {
                    let mut live = live.borrow_mut();
                    if let Some(view) = live.as_mut() {
                        view.apply_activity(&target, status, activity);
                        publisher.send(view.clone());
                    }
                }
                UxUpdate::Log(draft) => {
                    if let Some(view) = live.borrow_mut().as_mut() {
                        let entry = draft.clone().stamp(clock());
                        // `push_live` applies the view's carried filter state,
                        // keeping the live view consistent with the change-gated
                        // snapshot that will replace it.
                        view.console.push_live(entry);
                        publisher.send(view.clone());
                    }
                }
            }
        });
        let recorder = self.controller.device_event_recorder();
        let name = crate::app::studio::studio_command_summary::action_name(&action);
        let started = recorder.now();
        let result = self.controller.dispatch_with_updates(action, updates).await;
        let elapsed_ms = (recorder.now() - started) * 1000.0;
        recorder.record(
            None,
            None,
            crate::DeviceEventKind::Action {
                name,
                outcome: if result.is_ok() { "ok" } else { "error" }.to_string(),
                elapsed_ms,
                error: result
                    .as_ref()
                    .err()
                    .map(|error| error.message().to_string()),
            },
        );
        match result {
            Ok(outcome) => {
                for notice in outcome.notices {
                    self.controller_log(UiLogDraft::from_notice(notice));
                }
            }
            Err(error) => {
                // A tier refusal opens the password sheet with its reason,
                // rather than ending as one more log line (BLE M6).
                self.controller.note_action_error(&error);
                self.controller_log(UiLogDraft::from_error(error));
            }
        }
    }

    /// The recorder's clock at the start of one awaited stage of a batch.
    fn stage_started(&self) -> f64 {
        self.controller.device_event_recorder().now()
    }

    /// Write a [`DeviceEventKind::Stall`] when the stage that began at
    /// `started` held the actor for [`ACTOR_STALL_MS`] or more.
    ///
    /// The actor runs one batch at a time, and device inputs are folded at
    /// the start of a batch: a slow await anywhere in one keeps every link
    /// event, and every identify deadline, queued behind it. The trace then
    /// shows a card that reads "Identifying" and nothing else, which is how
    /// a 13 s wait at page load looked on 2026-12-19
    /// (docs/defects/2026-12-19-device-inputs-wait-behind-a-slow-batch.ai.md).
    /// This names the stage and counts what waited.
    ///
    /// [`DeviceEventKind::Stall`]: crate::DeviceEventKind::Stall
    fn note_stage(&self, stage: &'static str, started: f64) {
        let recorder = self.controller.device_event_recorder();
        let elapsed_ms = (recorder.now() - started) * 1000.0;
        if elapsed_ms < ACTOR_STALL_MS {
            return;
        }
        let waiting = self.commands.count_matching(|command| {
            matches!(
                command,
                StudioCommand::Device(_) | StudioCommand::DeviceHotplug(_)
            )
        });
        recorder.record(
            None,
            None,
            crate::DeviceEventKind::Stall {
                stage: stage.to_string(),
                elapsed_ms,
                waiting,
            },
        );
    }

    /// The standing this tick's passive work holds: promoted once a gesture
    /// stream has cancelled [`PASSIVE_PREEMPTIONS_BEFORE_PROMOTION`] runs in a
    /// row, so preemption stays a priority rule and never becomes starvation.
    ///
    /// [`PASSIVE_PREEMPTIONS_BEFORE_PROMOTION`]: crate::PASSIVE_PREEMPTIONS_BEFORE_PROMOTION
    fn passive_standing(&self) -> PassiveStanding {
        if self.preempted_passive_runs >= crate::PASSIVE_PREEMPTIONS_BEFORE_PROMOTION {
            PassiveStanding::Foreground
        } else {
            PassiveStanding::Passive
        }
    }

    /// Fold this tick's outcome into the promotion tally: a preempted run
    /// counts toward the floor, and any run that got through resets it.
    fn note_passive_run_end(&mut self, preempted: bool) {
        self.preempted_passive_runs = if preempted {
            self.preempted_passive_runs.saturating_add(1)
        } else {
            0
        };
    }

    /// Run one passive refresh tick as a cancellable, deadline-bounded pull,
    /// concurrently watching the queue so a preempting command cancels it.
    ///
    /// Returns whether the pull was cut short by a preempting command.
    async fn run_refresh_tick(&mut self, standing: PassiveStanding) -> bool {
        let cancel = SharedCancel::new();
        cancel.reset();
        let deadline =
            ProgressDeadline::new(crate::PASSIVE_REFRESH_DEADLINE, self.make_timer.clone());

        // Race the pull against "a preempting command arrived". The pull borrows
        // the controller; the watcher only peeks the queue and flips `cancel`.
        let outcome = {
            let pull = self
                .controller
                .refresh_loaded_project_tick_gated(deadline, &cancel);
            let watch = watch_for_preempt(&self.commands, &cancel, standing);
            pull_while_watching(pull, watch).await
        };
        let preempted = matches!(outcome, Ok(Some(ProjectRefreshOutcome::Cancelled)));

        // Completion-based pacing: any attempt that RAN (synced, failed,
        // timed out, or found nothing to refresh) stamps its completion so
        // the next pull is due one gap later. A bounced early tick (NotDue)
        // must not re-stamp — that would starve the pull — and a preempted
        // pull keeps its old stamp so the redo is prompt.
        let completed = !matches!(
            outcome,
            Ok(Some(ProjectRefreshOutcome::NotDue)) | Ok(Some(ProjectRefreshOutcome::Cancelled))
        );

        // A pull the board did not answer is judged on what its link said
        // WHILE it waited. The lens's tap queued those words (a stall, a
        // reset) behind this batch, so without this the failure would show
        // first and the "Reconnecting…" curtain a batch later — the red
        // flash of a Bluetooth board walked out of range (defect
        // 2026-10-06-a-board-out-of-range-flashes-a-transport-error).
        let unanswered = match &outcome {
            Ok(Some(ProjectRefreshOutcome::Synced(sync))) => !sync.synced && !sync.board_answered,
            Ok(Some(ProjectRefreshOutcome::TimedOut)) | Err(_) => true,
            Ok(_) => false,
        };
        if unanswered {
            self.fold_device_inputs_heard_during_the_pull().await;
        }

        match outcome {
            Ok(Some(ProjectRefreshOutcome::Synced(sync))) => {
                if sync.synced {
                    self.controller.record_passive_refresh_success();
                } else if sync.board_answered {
                    // The board answered (a refusal, a torn reply): back
                    // off, but it is no dead wire — don't close the editor.
                    self.controller.record_passive_refresh_answered_failure();
                } else {
                    // A recorded sync failure applies backoff, just like the
                    // retired web `delay_next_project_refresh` did.
                    self.controller.record_passive_refresh_failure();
                }
            }
            Ok(Some(ProjectRefreshOutcome::TimedOut)) => {
                self.controller
                    .mark_passive_project_refresh_failed("passive project refresh timed out");
                self.controller.record_passive_refresh_failure();
            }
            // A clean cancel (preempted) is not a failure: no backoff, no mark.
            Ok(Some(ProjectRefreshOutcome::Cancelled)) => {}
            // An early tick bounced off the pacing gate: nothing ran.
            Ok(Some(ProjectRefreshOutcome::NotDue)) => {}
            // Nothing to refresh (no loaded project / LightPlayer).
            Ok(None) => {}
            Err(error) => {
                self.controller
                    .mark_passive_project_refresh_failed(error.to_string());
                self.controller_log(UiLogDraft::from_error(error));
                self.controller.record_passive_refresh_failure();
            }
        }

        if completed {
            self.controller.note_passive_refresh_completed();
        }
        preempted
    }

    /// Fold the device inputs (and hotplug edges) queued since this batch
    /// began, in their order, ahead of the rest of the queue — the same
    /// precedence `process_batch` gives them over a batch's actions. The
    /// fold is synchronous (invariant I7); the registry writes it asked for
    /// are settled here, as a batch settles its own.
    async fn fold_device_inputs_heard_during_the_pull(&mut self) {
        let heard = self.commands.take_matching(|command| {
            matches!(
                command,
                StudioCommand::Device(_) | StudioCommand::DeviceHotplug(_)
            )
        });
        if heard.is_empty() {
            return;
        }
        for step in CommandPlan::from_batch(heard).device {
            match step {
                DeviceStep::Input(input) => self.controller.fold_device_input(input),
                DeviceStep::Hotplug(edge) => self.controller.note_device_hotplug(edge),
            }
        }
        self.controller.settle_device_records().await;
    }

    /// Run the due card frame feeds under the same preempt watch
    /// the lens pull uses: a feed is [`ActionClass::Passive`], so an
    /// arriving user gesture flips the cancel flag and the in-flight read
    /// ends at its next frame boundary rather than making the gesture wait
    /// for a dome frame.
    ///
    /// Returns whether a feed read was cut short by a preempting command.
    ///
    /// [`ActionClass::Passive`]: crate::ActionClass::Passive
    async fn run_card_feed_tick(&mut self, standing: PassiveStanding) -> bool {
        let cancel = SharedCancel::new();
        cancel.reset();
        let feeds = self
            .controller
            .run_due_device_feeds(self.make_timer.clone(), &cancel);
        let watch = watch_for_preempt(&self.commands, &cancel, standing);
        pull_while_watching(feeds, watch).await
    }

    /// The lens session's passive-refresh backoff delay (zero while
    /// healthy). Per-session since runtime-pool P2; the published delay
    /// already folds it in.
    pub fn refresh_backoff_delay(&self) -> Duration {
        self.controller.passive_refresh_backoff()
    }

    fn controller_log(&mut self, draft: UiLogDraft) {
        // Route action/error logs through the controller's bounded ring so the
        // cap lives in core. `push_log` stamps the draft and marks the view
        // dirty.
        self.controller.push_log(draft);
    }

    /// Drain the global `log::` sink queue, then emit a change-gated snapshot
    /// if the controller's view changed.
    ///
    /// This is the sink's **single drain point**: `emit_if_changed` runs once
    /// at loop start and once at the end of every processed batch — which
    /// covers every command batch and every refresh tick — so records logged
    /// *during* a batch land in that batch's own snapshot, and records logged
    /// between batches are picked up by the next one.
    fn emit_if_changed(&mut self) {
        if self.options.drain_logs {
            self.drain_log_sink();
        }
        if let Some(view) = self.controller.view_if_changed() {
            self.view_out.send(view);
        }
    }

    /// Move pending [`StudioLogSink`](crate::StudioLogSink) records into the
    /// controller ring: origin `Studio`, the record target as detail, stamped
    /// by the controller clock like every other draft. If the sink dropped
    /// records to overflow since the last drain, one Warn entry reporting the
    /// count is appended after the retained records.
    fn drain_log_sink(&mut self) {
        let (records, dropped) = take_pending_records();
        for record in records {
            self.controller.push_log(record.into_draft());
        }
        if dropped > 0 {
            self.controller.push_log(UiLogDraft::new(
                UiLogLevel::Warn,
                UiLogOrigin::Studio,
                format!("log sink dropped {dropped} records"),
            ));
        }
    }

    /// Drive exactly one coalesced batch (test-only), so a test can inspect
    /// state — e.g. backoff — after a single tick without ending the loop.
    #[cfg(test)]
    pub(crate) async fn run_one_batch_for_test(&mut self) {
        if let Some(batch) = self.commands.recv_coalesced().await {
            let _ = self.process_batch(batch).await;
        }
    }

    /// The owned controller (test-only), for e2e rows that interleave a
    /// controller-level step (e.g. a lens re-attach) between driven
    /// batches.
    #[cfg(test)]
    pub(crate) fn controller_mut_for_test(&mut self) -> &mut StudioController {
        &mut self.controller
    }
}

/// A planned batch: the console commands to apply (in queue order, never
/// coalesced), the ordered actions to run, whether a tick should run
/// (coalesced to at most one), and whether shutdown was requested.
struct CommandPlan {
    /// Device-model inputs and hotplug edges, in queue order. Never
    /// coalesced: an event stream's order is its meaning.
    device: Vec<DeviceStep>,
    console: Vec<ConsoleCommand>,
    /// Settings mutations/loads, applied synchronously in queue order
    /// (each is a distinct gesture or layer arrival; never coalesced).
    settings: Vec<crate::SettingsCommand>,
    access: Vec<crate::app::access::AccessCommand>,
    network: Vec<crate::app::network::NetworkCommand>,
    project_stages: Vec<crate::app::devices::ProjectStageCommand>,
    /// Hold-channel notes from other tabs, in queue order (never coalesced).
    board_hold: Vec<(crate::TabId, crate::HoldNote)>,
    /// The hold edge's answers and hold deadlines, in queue order.
    hold_edge: Vec<crate::HoldEdgeEvent>,
    /// Agent run feedback, applied synchronously in queue order (event
    /// order is the transcript order; never coalesced).
    agent: Vec<crate::AgentFeedback>,
    /// The Graph page's notes, merged: the actor reads the editor for
    /// what changed, so one note says it all.
    graph: Option<crate::app::graph::GraphNote>,
    actions: Vec<UiAction>,
    tick: bool,
    shutdown: bool,
    /// A library attachment to install before actions (at most one; the
    /// shell sends it once, ahead of any project action).
    attach_library: Option<crate::app::studio::studio_command::LibraryAttachment>,
    /// Coalesced cross-tab library-change pings: schedule one gallery
    /// re-hydration for the whole batch.
    library_changed: bool,
    /// The page's latest visibility edge in the batch (latest wins).
    page_visibility: Option<bool>,
    /// The browser's latest Bluetooth answer in the batch (latest wins).
    bluetooth_reach: Option<crate::BluetoothReach>,
    /// The account's latest `ListAccountBoards` answer in the batch (latest wins;
    /// `Some(None)` is signed out).
    account_boards: Option<Option<crate::AccountBoardRows>>,
    /// The account boards' pictures in the batch, in queue order.
    account_pictures: Vec<crate::AccountBoardPicture>,
    /// lightplayer.app's answers to the list's requests, in queue order.
    account_answers: Vec<crate::AccountBoardAnswer>,
    /// The page's place reports in the batch, in queue order. Never
    /// coalesced: a waiting Edit ends at the first report that moves the
    /// user to another page (`ConnectedBoard::note_page_moved`), so a move
    /// and a move back queued behind one long action must both be seen.
    /// Kept as latest-wins, the pair read as "no move" and the editor stayed
    /// up over the home page.
    places: Vec<crate::UiPlace>,
}

/// One planned device step: fold an input, or make the effects layer look.
enum DeviceStep {
    Input(lpa_devices::Input),
    Hotplug(crate::app::studio::studio_command::DeviceHotplug),
}

impl CommandPlan {
    fn from_batch(batch: Vec<StudioCommand>) -> Self {
        let mut device = Vec::new();
        let mut console = Vec::new();
        let mut settings = Vec::new();
        let mut access = Vec::new();
        let mut network = Vec::new();
        let mut project_stages = Vec::new();
        let mut board_hold = Vec::new();
        let mut hold_edge = Vec::new();
        let mut agent = Vec::new();
        let mut graph: Option<crate::app::graph::GraphNote> = None;
        let mut actions = Vec::new();
        let mut tick = false;
        let mut shutdown = false;
        let mut attach_library = None;
        let mut library_changed = false;
        let mut page_visibility = None;
        let mut bluetooth_reach = None;
        let mut account_boards = None;
        let mut account_pictures = Vec::new();
        let mut account_answers = Vec::new();
        let mut places = Vec::new();
        for command in batch {
            match command {
                StudioCommand::AttachLibrary(attachment) => attach_library = Some(attachment),
                StudioCommand::Device(input) => device.push(DeviceStep::Input(input)),
                StudioCommand::DeviceHotplug(edge) => device.push(DeviceStep::Hotplug(edge)),
                StudioCommand::LibraryChanged => library_changed = true,
                StudioCommand::BoardHold { from, note } => board_hold.push((from, note)),
                StudioCommand::HoldEdge(event) => hold_edge.push(event),
                StudioCommand::PageVisibility { visible } => page_visibility = Some(visible),
                StudioCommand::BluetoothReach(reach) => bluetooth_reach = Some(reach),
                StudioCommand::AccountBoards(rows) => account_boards = Some(rows),
                StudioCommand::AccountBoardPictures(pictures) => account_pictures.extend(pictures),
                StudioCommand::AccountBoardAnswered(answer) => account_answers.push(answer),
                StudioCommand::Place(reported) => places.push(reported),
                StudioCommand::Action(action) => push_action_coalesced(&mut actions, action),
                // Not a local console mutation: a runtime-level change is
                // a server round-trip, so convert it into the equivalent
                // runtime action here and let it ride the normal async
                // action path.
                StudioCommand::Console(ConsoleCommand::SetDeviceLogLevel(level)) => {
                    push_action_coalesced(
                        &mut actions,
                        UiAction::from_op(
                            ControllerId::new(RuntimeOp::NODE_ID),
                            RuntimeOp::SetLogLevel { level },
                        ),
                    );
                }
                // Never coalesced: each console command is a distinct user
                // gesture whose relative order matters (e.g. Clear between
                // two level changes).
                StudioCommand::Console(command) => console.push(command),
                StudioCommand::Graph(note) => {
                    let merged = graph.get_or_insert_with(Default::default);
                    merged.edited |= note.edited;
                    merged.selected |= note.selected;
                }
                StudioCommand::Settings(command) => settings.push(command),
                StudioCommand::Access(command) => access.push(command),
                StudioCommand::Network(command) => network.push(command),
                StudioCommand::ProjectStage(command) => project_stages.push(command),
                StudioCommand::Agent(feedback) => agent.push(feedback),
                // Coalesce: many queued ticks collapse to one pull.
                StudioCommand::RefreshTick => tick = true,
                StudioCommand::Shutdown => shutdown = true,
            }
        }
        Self {
            device,
            console,
            settings,
            access,
            network,
            project_stages,
            board_hold,
            hold_edge,
            agent,
            graph,
            actions,
            tick,
            shutdown,
            attach_library,
            library_changed,
            page_visibility,
            bluetooth_reach,
            account_boards,
            account_pictures,
            account_answers,
            places,
        }
    }
}

/// Queue an action into the plan, coalescing `SlotEditOp::SetValue` per slot
/// address so an `oninput` flood collapses to one mutation.
///
/// The rule is deliberately dumb: scanning back from the tail, while the
/// queued actions are still `SetValue`s, a queued `SetValue` for the **same
/// address** is replaced in place by the newer one (latest value wins, order
/// otherwise preserved). Any other action — a `Revert`, a structural gesture
/// (`EnsurePresent`/`RemoveValue`), `SaveOverlay`, or an unrelated op — never
/// coalesces and is a barrier: nothing coalesces across it. Structural ops
/// change what a path *means*, so each queued gesture must reach the server
/// in order.
fn push_action_coalesced(actions: &mut Vec<UiAction>, action: UiAction) {
    // Supersede (D4) inside one batch. Two clicks that land before the
    // actor wakes must behave exactly like two clicks across batches: the
    // newest wins. Without this the older open would run to completion
    // first (it starts with the newest generation already recorded, so it
    // never sees itself as stale) and the user would watch the wrong
    // project open before theirs did.
    //
    // Only a PURE open is dropped — a create-and-open carries a catalog
    // transaction no later click repeats — and only off the tail, so an
    // unrelated action between two opens is a barrier like everywhere else
    // in this function.
    if action
        .op_as::<crate::HomeOp>()
        .is_some_and(crate::HomeOp::opens_a_project)
        && let Some(queued) = actions.last_mut()
        && queued
            .op_as::<crate::HomeOp>()
            .is_some_and(crate::HomeOp::is_pure_open)
    {
        *queued = action;
        return;
    }
    if let Some(op) = action.op_as::<crate::PanelWriteOp>() {
        // Panel writes coalesce per (scope, channel) with the same
        // tail-scan rule: a knob-drag flood collapses to the newest value,
        // and any non-PanelWrite action is a barrier (a queued clear must
        // reach the server between two writes, in order).
        let key = (op.scope, op.channel.clone());
        for queued in actions.iter_mut().rev() {
            match queued.op_as::<crate::PanelWriteOp>() {
                Some(queued_op) => {
                    if (queued_op.scope, queued_op.channel.clone()) == key {
                        *queued = action;
                        return;
                    }
                }
                _ => break,
            }
        }
        actions.push(action);
        return;
    }
    let Some(SlotEditOp::SetValue { address, .. }) = action.op_as::<SlotEditOp>() else {
        actions.push(action);
        return;
    };
    let address = address.clone();
    for queued in actions.iter_mut().rev() {
        match queued.op_as::<SlotEditOp>() {
            Some(SlotEditOp::SetValue {
                address: queued_address,
                ..
            }) => {
                if *queued_address == address {
                    *queued = action;
                    return;
                }
            }
            // A Revert (or any non-SetValue action) is a barrier.
            _ => break,
        }
    }
    actions.push(action);
}

/// Peek the command queue (without consuming) for a command that preempts a
/// passive run holding `standing`, and flip `cancel` when one appears. Resolves
/// once it has requested cancellation, or stays pending while no preempting
/// command is queued.
async fn watch_for_preempt(
    commands: &CommandReceiver,
    cancel: &SharedCancel,
    standing: PassiveStanding,
) {
    core::future::poll_fn(|cx: &mut Context<'_>| {
        if commands.peek_any(|command| standing.preempted_by(command)) {
            cancel.set();
            return Poll::Ready(());
        }
        commands.register_waker(cx.waker());
        Poll::Pending
    })
    .await
}

/// Drive `pull` to completion while polling `watch` alongside it. `watch` never
/// resolves the outer future — its only job is the cancel side effect — so once
/// the pull finishes we return its outcome.
async fn pull_while_watching<PullFut, WatchFut>(pull: PullFut, watch: WatchFut) -> PullFut::Output
where
    PullFut: Future,
    WatchFut: Future<Output = ()>,
{
    let mut pull = pin!(pull);
    let mut watch = pin!(watch);
    let mut watch_done = false;
    core::future::poll_fn(move |cx: &mut Context<'_>| {
        // Poll the watcher first so a preempting command sets the cancel flag
        // before we next poll the pull (which checks it at its frame boundary).
        // Once the watcher resolves (it has requested cancellation) we stop
        // polling it — polling a completed future would panic.
        if !watch_done && watch.as_mut().poll(cx).is_ready() {
            watch_done = true;
        }
        pull.as_mut().poll(cx)
    })
    .await
}

/// Poll a future once with a no-op waker and return its output if ready.
///
/// Test-only helper shared with the view-channel tests: the in-crate channels
/// resolve synchronously when data is queued, so a single poll suffices.
#[cfg(test)]
pub(crate) fn poll_now<F: Future>(future: F) -> Option<F::Output> {
    use std::sync::Arc;
    use std::task::{Wake, Waker};

    struct NoopWake;
    impl Wake for NoopWake {
        fn wake(self: Arc<Self>) {}
    }

    let waker = Waker::from(Arc::new(NoopWake));
    let mut cx = Context::from_waker(&waker);
    let mut future = pin!(future);
    match future.as_mut().poll(&mut cx) {
        Poll::Ready(output) => Some(output),
        Poll::Pending => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    include!("studio_actor_tests.rs");

    /// How a scripted board answers one project read.
    #[derive(Clone, Copy)]
    enum Reply {
        /// A clean `Begin`/`End` read.
        Good,
        /// The board's heap-headroom refusal: a terminal `Error` frame.
        Refused,
        /// Frame 0 was torn on the wire, so frame 1 arrives first.
        TornFirstFrame,
        /// Nobody answered: the transport reports the wire gone.
        Lost,
    }

    /// A `ClientIo` that answers each project read with the next scripted
    /// [`Reply`] (a clean read once the script runs out).
    struct ReplyScriptIo {
        script: Rc<RefCell<std::collections::VecDeque<Reply>>>,
        pending: Option<(u64, Reply)>,
    }

    impl ClientIo for ReplyScriptIo {
        fn send<'life0, 'async_trait>(
            &'life0 mut self,
            msg: ClientMessage,
        ) -> Pin<Box<dyn Future<Output = Result<(), TransportError>> + 'async_trait>>
        where
            'life0: 'async_trait,
            Self: 'async_trait,
        {
            let reply = self.script.borrow_mut().pop_front().unwrap_or(Reply::Good);
            self.pending = Some((msg.id, reply));
            Box::pin(async { Ok(()) })
        }

        fn receive<'life0, 'async_trait>(
            &'life0 mut self,
        ) -> Pin<Box<dyn Future<Output = Result<WireServerMessage, TransportError>> + 'async_trait>>
        where
            'life0: 'async_trait,
            Self: 'async_trait,
        {
            let (id, reply) = self.pending.take().unwrap_or((1, Reply::Good));
            let revision = Revision::new(11);
            let read = |events| WireServerMsgBody::ProjectRead { events };
            let message = match reply {
                Reply::Good => WireServerMessage::new(
                    id,
                    read(vec![
                        ProjectReadEvent::Begin { revision },
                        ProjectReadEvent::End { revision },
                    ]),
                ),
                Reply::Refused => WireServerMessage::stream_frame(
                    id,
                    0,
                    true,
                    read(vec![ProjectReadEvent::Error {
                        message: "read refused: heap headroom too low".to_string(),
                    }]),
                ),
                Reply::TornFirstFrame => {
                    WireServerMessage::stream_frame(id, 1, false, read(Vec::new()))
                }
                Reply::Lost => return Box::pin(async { Err(TransportError::ConnectionLost) }),
            };
            Box::pin(async move { Ok(message) })
        }

        fn close<'life0, 'async_trait>(
            &'life0 mut self,
        ) -> Pin<Box<dyn Future<Output = Result<(), TransportError>> + 'async_trait>>
        where
            'life0: 'async_trait,
            Self: 'async_trait,
        {
            Box::pin(async { Ok(()) })
        }
    }

    /// PLAYFUL choker prod recording, 2026-09-26 (+168 s to +178 s): two
    /// pulls the board refused (low heap), then one whose first frame tore
    /// on the wire. Each was the board ANSWERING, yet together they made
    /// the three-in-a-row that closed the editor as a "dead wire". Answers
    /// back off; they never close the lens. Silence still does.
    #[test]
    fn a_board_that_answers_badly_is_no_dead_wire() {
        let script = Rc::new(RefCell::new(std::collections::VecDeque::from([
            // #849 makes a refused refresh fail (and back off) without a
            // heavier since=0 resync: one read per refused tick.
            Reply::Refused,
            Reply::Refused,
            Reply::TornFirstFrame,
        ])));
        let io = ReplyScriptIo {
            script: Rc::clone(&script),
            pending: None,
        };
        let client = StudioServerClient::from_io_for_test("fake-protocol", Box::new(io));
        let mut controller = StudioController::connected_with_client_for_test(client);
        controller.apply_project_view_for_test(&single_product_project_view(3));
        let (mut actor, studio_handle) = StudioActor::new(controller, never_timer());
        let StudioHandle {
            tx, view: _view, ..
        } = studio_handle;
        let tick = |actor: &mut StudioActor<_>| {
            actor.controller.advance_clock_for_test(60.0);
            tx.send(StudioCommand::RefreshTick);
            drive(actor.run_one_batch_for_test());
        };
        let closed_log = |actor: &StudioActor<_>| {
            actor
                .controller
                .logs()
                .iter()
                .any(|entry| entry.message.contains("stopped answering the editor"))
        };

        for _ in 0..3 {
            tick(&mut actor);
        }
        assert!(script.borrow().is_empty(), "every scripted reply was read");
        assert!(
            actor.controller.runtime_pool_for_test().lens().is_some(),
            "answers are no dead wire: the editor stays open"
        );
        assert!(!closed_log(&actor), "no close is logged");
        assert!(
            actor.refresh_backoff_delay() > Duration::ZERO,
            "a failed answer still backs off"
        );

        // The next read works, and nothing was lost.
        tick(&mut actor);
        assert_eq!(actor.refresh_backoff_delay(), Duration::ZERO);
        assert!(actor.controller.runtime_pool_for_test().lens().is_some());

        // Silence is still a dead wire: three unanswered pulls close it.
        script
            .borrow_mut()
            .extend([Reply::Lost, Reply::Lost, Reply::Lost]);
        for _ in 0..3 {
            tick(&mut actor);
        }
        assert!(actor.controller.runtime_pool_for_test().lens().is_none());
        assert!(closed_log(&actor));
    }
}
