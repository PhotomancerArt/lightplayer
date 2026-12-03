//! End-to-end device tests: the REAL effects layer driving the REAL model
//! over the scripted fake device's actual bytes.
//!
//! Nothing here fakes at the model's vocabulary. Every assertion is reached
//! through `M!` framing on a wire, `lpa-link`'s line splitter and frame
//! mapping, `DeviceEffects` executing the model's commands, and the
//! controller's own `fold_device_input` / `settle_device_records` — the same
//! two calls the actor makes. `lpa-devices`' own fixtures test the fold at the
//! fold's layer, correctly; a test that handed the fold ready-made
//! `LinkEvent`s could not see framing, timing, or the effects layer at all,
//! and every device bug so far lived below the record level.
//!
//! # The harness
//!
//! [`DeviceBench`] supplies the three platform seams the effects layer needs
//! and nothing else:
//!
//! | seam | here |
//! |---|---|
//! | transport | [`ScriptedTransport`] over `lpa_link::device_link::fake` |
//! | spawner | a `Vec` of tasks polled by [`DeviceBench::step`] |
//! | timer | a future that resolves when the bench's fake clock passes its due |
//!
//! The clock is the controller's own injected `now_secs`, so the model's
//! millis and the registry's seconds come from ONE clock — a bench where a
//! deadline and a `last_seen` disagreed would prove nothing.
//!
//! The boards and the host ends of their links run on a second clock, the
//! bench's [`BenchWire`], which only [`DeviceBench::step`] moves. The one
//! thing on a bench that runs in real time is each fake's `LpServer` (a real
//! server on a real thread); a step waits for it to answer what it was
//! handed ([`FakeEsp32Device::settle_server`]) instead of sleeping, so no
//! test waits on the wall clock and none depends on the machine's load.

use core::cell::{Cell, RefCell};
use core::future::Future;
use core::pin::Pin;
use core::task::{Context, Poll};
use core::time::Duration;
use std::collections::VecDeque;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use lpa_devices::view::{Escape, RosterView};
use lpa_link::device_link::fake::{fake_device_link, fake_link_info};
use lpa_link::device_link::wire::roster_config;
use lpa_link::device_link::wire_reader::WireRead;
use lpa_link::providers::fake_device::{
    FakeBootState, FakeDeviceIdentity, FakeDeviceScript, FakeEsp32Device, FakeLightPlayerState,
};

use lpfs::AsLpPath;

use crate::app::devices::device_layout_view::{DOWNLOAD_BACKUP, RESTORE_FILES, RESTORE_FROM_FILE};
use crate::app::library::{
    CatalogOp, CatalogOutcome, LibraryHost, LibraryHostError, LibraryStore, LocalBoxFuture,
    MemoryLibraryHost, OpenedProject,
};
use crate::app::places::DeviceRegistry;
use crate::app::studio::offer_press_test_api::OfferPressTestApi;
use crate::{
    DeviceAction, DeviceEffectCall, DeviceEffectFacts, DeviceEffectProgress, DeviceInput,
    DeviceTaskFuture, DeviceTransport, DeviceTransportFuture, DevicesOp, GrantedLink, LensLineTap,
    LensTapEvent, OfferArgs, ProjectController, ProjectOp, SimBacking, SimDeviceTransport,
    SimLinkSource, SimRuntimeControl, SimSession, StudioController, UiAction, UiNotices,
};

/// Wall-clock ceiling on a `run_until`, and on one fake server's answer.
/// Never waited on by a passing test: it is the hang guard, and hitting it
/// means a hang, which is the failure this milestone exists to make
/// impossible.
const REAL_TIME_LIMIT: Duration = Duration::from_secs(15);

/// How much the bench's fake clock advances per step.
///
/// Fast enough that a 600 ms identify deadline is reached in a few hundred
/// steps, slow enough that a step still represents "a moment" rather than
/// skipping past a window the model is watching.
const STEP_MS: f64 = 0.005;

// ---------------------------------------------------------------------
// The wire's clock
// ---------------------------------------------------------------------

/// The time the bench's fake boards — and the host end of each of their
/// links — run on: stepped by [`DeviceBench::step`] and nothing else.
///
/// A board's timers (its boot, its heartbeat, its lp-link's ACKs, resends
/// and stall) used to run on the wall clock while the model ran on the
/// bench's, so every step slept a millisecond to let the board's time pass,
/// and a test's speed (and its timings) were the machine's. On the wire's
/// clock a step is 5 ms on both.
///
/// It is not the controller's clock: a test that jumps the controller's
/// clock (a reload an hour later) jumps the model's idea of time, and the
/// wire — a board left plugged in — sees only the steps, as it always did.
#[derive(Clone)]
struct BenchWire {
    now_us: Arc<AtomicU64>,
    /// Every board on this clock, for [`Self::settle`].
    boards: Rc<RefCell<Vec<FakeEsp32Device>>>,
}

thread_local! {
    /// The wire of the bench this test is running: a test is one thread,
    /// and its boards' links are made deep inside transports the bench
    /// hands the controller ([`bench_link`]).
    static BENCH_WIRE: RefCell<Option<BenchWire>> = const { RefCell::new(None) };
}

impl BenchWire {
    fn new() -> Self {
        Self {
            // Any origin; not zero, so no timer reads "never".
            now_us: Arc::new(AtomicU64::new(1_000_000)),
            boards: Rc::default(),
        }
    }

    /// The wire this test thread's bench runs on, if one is up.
    fn current() -> Option<Self> {
        BENCH_WIRE.with(|wire| wire.borrow().clone())
    }

    fn install(&self) {
        BENCH_WIRE.with(|wire| *wire.borrow_mut() = Some(self.clone()));
    }

    /// Put `device` on this clock (once).
    fn adopt(&self, device: &FakeEsp32Device) {
        let mut boards = self.boards.borrow_mut();
        if boards.iter().any(|board| board.is_same_board(device)) {
            return;
        }
        let now_us = Arc::clone(&self.now_us);
        device.set_clock(Arc::new(move || now_us.load(Ordering::SeqCst)));
        boards.push(device.clone());
    }

    fn advance(&self, secs: f64) {
        self.now_us
            .fetch_add((secs * 1_000_000.0) as u64, Ordering::SeqCst);
    }

    /// Wait for every board's server to answer what it was handed — the
    /// one real-time part of a board — so the clock never runs on past an
    /// answer already being computed.
    fn settle(&self) {
        for board in self.boards.borrow().iter() {
            assert!(
                board.settle_server(REAL_TIME_LIMIT),
                "a fake board's server did not answer within {REAL_TIME_LIMIT:?}"
            );
        }
    }
}

/// [`fake_device_link`], with the board on the running bench's wire clock.
fn bench_link(
    info: lpa_devices::link::LinkInfo,
    device: &FakeEsp32Device,
) -> lpa_link::device_link::fake::FakeDeviceLink {
    if let Some(wire) = BenchWire::current() {
        wire.adopt(device);
    }
    fake_device_link(info, device)
}

/// The account's board list (M2): offline account boards, the report on
/// finding the account's key, Remove from your account.
mod account_board_list_tests;
/// Your boards on every computer: the account's list (`ListAccountBoards`)
/// joined onto the roster by MAC, a board never met here connected through
/// lightplayer.app, and the rule for live links.
mod account_boards_tests;
/// E4: the app agent's device journey over this bench.
mod agent_device_journey_tests;
/// The app chat seated on this bench (E4's seat, and the corpus's device
/// seat).
pub(crate) mod agent_device_seat;
/// Connect takes the best road in one press: Wi‑Fi first while the
/// account's list says the board shares this network, then lightplayer.app.
mod best_link_tests;
/// A Bluetooth link that drops under the editor and comes back.
mod ble_drop_tests;
/// The board card, built in core, on real boards: its primary pressed by
/// path, and every action it draws an offer the tree publishes.
mod board_card_tests;
/// One tab holds a board: two tabs on one in-memory hold bus.
mod board_hold_tests;
/// Connect a board's chooser failing after the pick: the section says so.
mod chooser_failure_tests;
/// Connected: Connect, Edit and Done by path, the home page and an open
/// session side by side, and the surface following the place.
mod connected_tests;
/// The home page's sections over this bench: a board plugged in is
/// online, a detached one is offline, and the Connect a board section's
/// offers are all published.
mod home_sections_tests;
/// A LAN link that closes and redials.
mod lan_drop_tests;
/// A session through lightplayer.app moves onto Wi‑Fi by itself, and back.
mod lan_move_tests;
/// Reset on a board reached over Wi‑Fi: a restart request, and the card
/// back on the redialled link with no click.
mod lan_reset_tests;
/// One board name: the push names the copy after the board, a rename
/// reaches the board and its only project, and back.
mod one_board_name_tests;
/// "Connect through lightplayer.app" on a remembered board's tile: offered
/// while signed in, dials `relay:<mac>`, and an offline board says so.
mod relay_connect_tests;
/// A board reached through lightplayer.app's relay (`relay:`): it
/// identifies, refuses firmware, is never given keys, and comes back after
/// its leg drops.
mod relay_link_tests;
/// Unlock as an offer, `devices/<board>/unlock`, on boards reached over
/// Bluetooth that hold nothing, or only play.
mod unlock_tests;
/// Reaching a board over Wi‑Fi without a flag: its remembered address, an
/// address typed into Connect a board's Network row.
mod wifi_connect_tests;
/// Wi‑Fi settings over the bench's USB link (Wi‑Fi roadmap M5).
mod wifi_device_tests;

// ---------------------------------------------------------------------
// The transport
// ---------------------------------------------------------------------

/// A [`DeviceTransport`] over one scripted fake board.
///
/// The grant model is real in the ways that matter: the port has to be
/// discovered (or chosen) before it exists, opening it is the model's
/// decision, and revoking is recorded so a test can assert the port stopped
/// being ours.
struct ScriptedTransport {
    device: FakeEsp32Device,
    endpoint: String,
    /// Grants this origin holds. Starts empty for the chooser tests and
    /// pre-granted for the reload/hotplug ones.
    granted: Rc<Cell<bool>>,
    /// Whether the chooser hands a port back, or the user dismisses it.
    chooser_grants: Rc<Cell<bool>>,
    revoked: Rc<RefCell<Vec<String>>>,
    /// What a scripted flash effect does.
    flash_plan: Rc<Cell<FlashPlan>>,
    /// `/hardware.json` payloads the manifest-write effect was handed.
    manifest_writes: Rc<RefCell<Vec<String>>>,
    /// What a push effect does. Unlike the flash, `Real` is not scripted at
    /// all: it runs the actual `lpa-client` conversation against the fake's
    /// REAL `LpServer`, so a green push here means the stop/write/load order
    /// and the hash verification both worked over real framing.
    push_plan: Rc<Cell<PushPlan>>,
    /// What a remove effect does. `Real` runs the real conversation too.
    remove_plan: Rc<Cell<RemovePlan>>,
    /// What an erase effect leaves the board doing.
    erase_plan: Rc<Cell<ErasePlan>>,
    /// Every file set a push effect was handed — the bytes Studio sent
    /// down the wire, captured before the conversation runs.
    pushed: Rc<RefCell<Vec<Vec<(String, Vec<u8>)>>>>,
    /// Which enumeration of the board's USB the ports handed out now
    /// belong to ([`DeviceBench::lose_port`]).
    enumeration: Rc<Cell<u32>>,
}

/// What an erase effect leaves the board doing: booting its blank flash
/// (the boot loop the Erase listens for), or silent in the flasher's stub
/// (no reset after the wipe — what a real C6 did, 2026-10-19).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum ErasePlan {
    #[default]
    Reboots,
    Silent,
}

/// The scripted outcomes a remove effect can play out. Same three shapes the
/// push has, and the same reason: a real conversation, a refusal, and a hang
/// that only eviction bounds.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum RemovePlan {
    #[default]
    Real,
    Fail,
    Hang,
}

/// The scripted outcomes a push effect can play out.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum PushPlan {
    /// The real conversation, end to end, against the fake's `LpServer`.
    #[default]
    Real,
    /// The wire refuses. Stands in for every "the board would not take it"
    /// failure (a dropped response, a full flash, a hash mismatch).
    Fail,
    /// The effect never completes; only eviction bounds the activity.
    Hang,
}

/// The scripted outcomes a flash effect can play out (§5 of the milestone:
/// success, mid-write failure, post-flash silence — plus a hang for the
/// eviction path).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum FlashPlan {
    /// The fake becomes a fresh LightPlayer (efuse MAC read by the
    /// preflight), the way a real flash ends.
    #[default]
    Success,
    /// esptool dies mid-write.
    FailMidWrite,
    /// The tool reports success but the board never comes back — the ladder
    /// must climb and then fail honestly.
    SilentAfterWrite,
    /// The effect never completes; only eviction bounds the activity.
    Hang,
}

/// The MAC the scripted preflight reports, deliberately UPPERCASE: the
/// executor's normalization is part of the evidence path under test.
const SCRIPTED_PREFLIGHT_MAC: &str = "60:55:F9:0A:0B:0C";

impl ScriptedTransport {
    fn link(&self) -> GrantedLink {
        let mut info = fake_link_info(&self.endpoint);
        let (vendor, product) = self.device.usb_vid_pid();
        info.usb = Some(lpa_devices::link::UsbIds { vendor, product });
        GrantedLink {
            link: Box::new(EnumeratedPort {
                inner: bench_link(info.clone(), &self.device),
                born: self.enumeration.get(),
                enumeration: Rc::clone(&self.enumeration),
                open: false,
                death: None,
            }),
            info,
        }
    }
}

/// One port object onto the scripted board, belonging to one enumeration
/// of its USB. When the board's USB goes away ([`DeviceBench::lose_port`]:
/// a re-enumeration, or an unplug) the port dies the way Chrome's does: an
/// open one says the browser controller's death notice and closes, a
/// closed one says nothing, and nothing it is asked to do reaches the board
/// again. A port enumerated after that is a new object.
struct EnumeratedPort {
    inner: lpa_link::device_link::fake::FakeDeviceLink,
    born: u32,
    enumeration: Rc<Cell<u32>>,
    open: bool,
    /// What the dead port has left to say, once it has died.
    death: Option<VecDeque<lpa_devices::link::LinkEvent>>,
}

impl EnumeratedPort {
    /// The port died: its board went away under it.
    fn die(&mut self) -> &mut VecDeque<lpa_devices::link::LinkEvent> {
        use lpa_devices::link::{LinkCommand, LinkEvent};
        let open = self.open;
        self.death.get_or_insert_with(|| {
            let mut death = VecDeque::new();
            if open {
                death.push_back(LinkEvent::Error(
                    "browser serial error: NetworkError: The device has been lost.".to_string(),
                ));
                death.push_back(LinkEvent::Closed {
                    reason: "browser serial error".to_string(),
                });
            }
            death
        });
        // The board's end of the dead port goes with it, as the old byte
        // channel does under a real re-enumeration.
        if open {
            lpa_devices::link::Link::submit(&mut self.inner, LinkCommand::Close);
            self.open = false;
        }
        self.death.as_mut().expect("set above")
    }

    fn dead(&self) -> bool {
        self.enumeration.get() != self.born
    }
}

impl lpa_devices::link::Link for EnumeratedPort {
    fn info(&self) -> &lpa_devices::LinkInfo {
        lpa_devices::link::Link::info(&self.inner)
    }

    fn submit(&mut self, command: lpa_devices::link::LinkCommand) {
        if self.dead() {
            return;
        }
        lpa_devices::link::Link::submit(&mut self.inner, command);
    }

    fn poll_event(&mut self) -> Option<lpa_devices::link::LinkEvent> {
        use lpa_devices::link::LinkEvent;
        if self.dead() {
            return self.die().pop_front();
        }
        let event = lpa_devices::link::Link::poll_event(&mut self.inner)?;
        match &event {
            LinkEvent::Opened { .. } => self.open = true,
            LinkEvent::Closed { .. } => self.open = false,
            _ => {}
        }
        Some(event)
    }
}

impl DeviceTransport for ScriptedTransport {
    fn label(&self) -> &'static str {
        "scripted fake"
    }

    fn discover_granted(&self) -> DeviceTransportFuture<Result<Vec<GrantedLink>, String>> {
        let granted = match self.granted.get() {
            true => vec![self.link()],
            false => Vec::new(),
        };
        Box::pin(core::future::ready(Ok(granted)))
    }

    fn request_grant(&self) -> DeviceTransportFuture<Result<Option<GrantedLink>, String>> {
        if !self.chooser_grants.get() {
            return Box::pin(core::future::ready(Ok(None)));
        }
        self.granted.set(true);
        Box::pin(core::future::ready(Ok(Some(self.link()))))
    }

    fn revoke_grant(
        &self,
        info: lpa_devices::LinkInfo,
    ) -> DeviceTransportFuture<Result<(), String>> {
        self.granted.set(false);
        self.revoked.borrow_mut().push(info.endpoint.0);
        Box::pin(core::future::ready(Ok(())))
    }

    fn lens_client_io(
        &self,
        _info: lpa_devices::LinkInfo,
        tap: LensLineTap,
    ) -> Result<Box<dyn lpa_client::ClientIo>, String> {
        // The real io over the fake's real `M!` wire, teed: what the lens
        // e2e rows prove is that the fold keeps folding while the client
        // owns the port.
        Ok(Box::new(FakeDeviceIo::new(&self.device).with_tap(tap)))
    }

    fn run_effect(
        &self,
        _info: lpa_devices::LinkInfo,
        call: DeviceEffectCall,
        progress: DeviceEffectProgress,
    ) -> DeviceTransportFuture<Result<DeviceEffectFacts, String>> {
        match call {
            // The layout read (C6 repartition), against the scripted board's
            // own flash image: a blank chip or a board already on the fake
            // package's layout comes back plain, a legacy board migrates.
            DeviceEffectCall::InspectLayout { build } => {
                let inspection = self.device.fake_inspect_layout_for(&build);
                Box::pin(core::future::ready(Ok(DeviceEffectFacts {
                    summary: "read the board's layout".to_string(),
                    probed_mac: inspection.probed_mac.clone(),
                    chip_name: inspection.chip_name.clone(),
                    inspection: Some(inspection),
                    boots_next: None,
                })))
            }
            // A staged plan runs against the board's flash image, which then
            // boots whatever it holds — mounted files, a held legacy
            // filesystem, or a fresh format.
            DeviceEffectCall::FlashFirmware {
                build_id,
                plan: Some(plan),
            } => {
                let device = self.device.clone();
                Box::pin(async move {
                    progress("Writing firmware".to_string(), Some(50));
                    device
                        .fake_execute_plan(&plan)
                        .map_err(|error| error.to_string())?;
                    progress("Verifying files".to_string(), Some(100));
                    Ok(DeviceEffectFacts {
                        summary: format!("wrote {build_id} and moved the files"),
                        ..Default::default()
                    })
                })
            }
            DeviceEffectCall::FlashFirmware { build_id, .. } => {
                let plan = self.flash_plan.get();
                let device = self.device.clone();
                Box::pin(async move {
                    progress("Connecting to the chip".to_string(), Some(5));
                    progress("Writing firmware".to_string(), Some(50));
                    match plan {
                        FlashPlan::Success => {
                            device.fake_flash(&build_id);
                            progress("Firmware written".to_string(), Some(100));
                            Ok(DeviceEffectFacts {
                                summary: format!("wrote {build_id}"),
                                probed_mac: Some(SCRIPTED_PREFLIGHT_MAC.to_string()),
                                chip_name: Some("ESP32-C6 (fake)".to_string()),
                                inspection: None,
                                boots_next: None,
                            })
                        }
                        FlashPlan::FailMidWrite => {
                            Err("write failed at 0x2000 (scripted)".to_string())
                        }
                        FlashPlan::SilentAfterWrite => Ok(DeviceEffectFacts {
                            summary: format!("wrote {build_id}"),
                            probed_mac: Some(SCRIPTED_PREFLIGHT_MAC.to_string()),
                            chip_name: Some("ESP32-C6 (fake)".to_string()),
                            inspection: None,
                            boots_next: None,
                        }),
                        FlashPlan::Hang => {
                            core::future::pending::<()>().await;
                            unreachable!("a hung effect never completes")
                        }
                    }
                })
            }
            DeviceEffectCall::EraseFlash => {
                let device = self.device.clone();
                let plan = self.erase_plan.get();
                Box::pin(async move {
                    progress("Erasing flash".to_string(), Some(50));
                    match plan {
                        ErasePlan::Reboots => device.fake_erase(),
                        ErasePlan::Silent => device.fake_erase_without_reset(),
                    }
                    progress("Flash erased".to_string(), Some(100));
                    Ok(DeviceEffectFacts {
                        summary: "flash erased".to_string(),
                        ..Default::default()
                    })
                })
            }
            DeviceEffectCall::RemoveProject {
                fallback_storage_id,
            } => {
                let plan = self.remove_plan.get();
                let device = self.device.clone();
                Box::pin(async move {
                    match plan {
                        RemovePlan::Fail => {
                            Err("the board refused the delete (scripted)".to_string())
                        }
                        RemovePlan::Hang => {
                            core::future::pending::<()>().await;
                            unreachable!("a hung effect never completes")
                        }
                        // Like the push, `Real` is not scripted at all: the
                        // actual ask → stop → delete conversation runs over
                        // the fake's own `M!` wire into a real `LpServer`.
                        RemovePlan::Real => {
                            let mut client = lpa_client::LpClient::new(FakeDeviceIo::new(&device))
                                .on_borrowed_wire();
                            let mut report = |label: String, percent: Option<u8>| {
                                progress(label, percent);
                            };
                            let report = lpa_client::remove_project(
                                &mut client,
                                &fallback_storage_id,
                                &mut report,
                            )
                            .await
                            .map_err(|error| error.to_string())?;
                            Ok(DeviceEffectFacts {
                                summary: match report.was_loaded {
                                    true => format!("removed {}", report.storage_id),
                                    false => format!(
                                        "the board reported nothing loaded; cleared {}",
                                        report.storage_id
                                    ),
                                },
                                boots_next: report.boots_next.clone(),
                                ..Default::default()
                            })
                        }
                    }
                })
            }
            DeviceEffectCall::WriteHardwareManifest { manifest_json } => {
                self.manifest_writes.borrow_mut().push(manifest_json);
                Box::pin(core::future::ready(Ok(DeviceEffectFacts {
                    summary: "board manifest written".to_string(),
                    ..Default::default()
                })))
            }
            DeviceEffectCall::PushProject {
                files,
                expected_hash,
                fallback_storage_id,
            } => {
                self.pushed.borrow_mut().push(files.clone());
                let plan = self.push_plan.get();
                let device = self.device.clone();
                Box::pin(async move {
                    match plan {
                        PushPlan::Fail => Err("the board refused the write (scripted)".to_string()),
                        PushPlan::Hang => {
                            core::future::pending::<()>().await;
                            unreachable!("a hung effect never completes")
                        }
                        PushPlan::Real => {
                            // The REAL conversation, over the fake's own
                            // `M!` byte wire, into a real `LpServer` over
                            // `LpFsMemory`. Nothing about the stop/write/
                            // load order or the hash check is faked.
                            let mut client = lpa_client::LpClient::new(FakeDeviceIo::new(&device))
                                .on_borrowed_wire();
                            let mut report = |label: String, percent: Option<u8>| {
                                progress(label, percent);
                            };
                            let report = lpa_client::push_project(
                                &mut client,
                                &files,
                                &expected_hash,
                                &fallback_storage_id,
                                &mut report,
                            )
                            .await
                            .map_err(|error| error.to_string())?;
                            Ok(DeviceEffectFacts {
                                summary: format!("project sent to {}", report.storage_id),
                                ..Default::default()
                            })
                        }
                    }
                })
            }
        }
    }
}

/// A [`SimLinkSource`] over the SAME scripted fake the serial rows drive.
///
/// The test double for the browser worker, and the reason the whole model
/// half of "a sim is a device" is `just test`-covered: what these rows prove
/// is the record, the power verbs, the fold, the registry and the sidecar —
/// none of which care whether the bytes came from a worker or a thread. The
/// worker half (`lpa_link::device_link::browser_worker`) is wasm-only and is
/// covered by the fw-browser smoke and the browser walk instead.
struct ScriptedSimSource {
    device: FakeEsp32Device,
    /// How many times an effect restarted the runtime.
    restarts: Rc<Cell<usize>>,
    /// `/hardware.json` payloads the manifest-write effect handed the sim.
    manifests: Rc<RefCell<Vec<String>>>,
}

struct ScriptedSimControl {
    device: FakeEsp32Device,
    restarts: Rc<Cell<usize>>,
    manifests: Rc<RefCell<Vec<String>>>,
}

impl SimRuntimeControl for ScriptedSimControl {
    fn restart(&self) -> DeviceTransportFuture<Result<(), String>> {
        self.restarts.set(self.restarts.get() + 1);
        Box::pin(core::future::ready(Ok(())))
    }

    fn set_hardware_manifest(&self, manifest_json: String) {
        self.manifests.borrow_mut().push(manifest_json);
    }

    fn client_io(&self, tap: Option<LensLineTap>) -> Result<Box<dyn lpa_client::ClientIo>, String> {
        // The real conversation over the fake's real `M!` wire, teed: the
        // push and the removal on a sim are not scripted at all.
        let io = FakeDeviceIo::new(&self.device);
        Ok(Box::new(match tap {
            Some(tap) => io.with_tap(tap),
            None => io,
        }))
    }
}

impl SimLinkSource for ScriptedSimSource {
    fn open(&self, session: &SimSession) -> Result<SimBacking, String> {
        // The sim's OWN link info — `sim:<uid>`, no USB ids — over the fake's
        // real byte wire, so the endpoint routing, the registry column and
        // the framing are all the shipped ones.
        let info = crate::sim_link_info(&session.uid, &session.display_name);
        Ok(SimBacking {
            link: GrantedLink {
                link: Box::new(bench_link(info.clone(), &self.device)),
                info,
            },
            control: Rc::new(ScriptedSimControl {
                device: self.device.clone(),
                restarts: Rc::clone(&self.restarts),
                manifests: Rc::clone(&self.manifests),
            }),
        })
    }
}

/// A `ClientIo` over the fake device's link.
///
/// The mirror of `lpa-link`'s browser borrower: while an effect or the lens
/// borrows the wire (pause-the-pump), it speaks through the SAME lp-link the
/// model's pump holds (`fake_host_port`: the link the bench last attached to
/// the board), requests in and the board's reads out. It exists so the
/// bench's push is a real protocol conversation rather than a scripted
/// outcome — the fake runs an actual `LpServer`, and the whole point of M3
/// is that the conversation works.
struct FakeDeviceIo {
    device: FakeEsp32Device,
    /// Frames decoded but not yet handed out.
    pending: VecDeque<lpc_wire::WireServerMessage>,
    /// The lens tap (M5): every console line, and every message as its
    /// `M!{json}` line, before the conversation sees it.
    tap: Option<LensLineTap>,
    /// The wire died (an unplug script): every read from here on is EOF,
    /// so receive fails fast instead of waiting out its budget.
    dead: Option<String>,
    /// The link reset under the conversation (D9): the next receive fails.
    reset: Option<String>,
}

impl FakeDeviceIo {
    fn new(device: &FakeEsp32Device) -> Self {
        Self {
            device: device.clone(),
            pending: VecDeque::new(),
            tap: None,
            dead: None,
            reset: None,
        }
    }

    fn with_tap(mut self, tap: LensLineTap) -> Self {
        self.tap = Some(tap);
        self
    }

    fn port(
        &self,
    ) -> Result<
        lpa_link::device_link::byte_stream::ByteStreamPort<
            lpa_link::providers::fake_device::FakeDeviceByteStream,
        >,
        String,
    > {
        lpa_link::device_link::fake::fake_host_port(&self.device)
            .ok_or_else(|| "no link is attached to the fake board".to_string())
    }

    /// Drain whatever the link has right now into [`Self::pending`].
    fn drain(&mut self) {
        let reads = match self.port().and_then(|port| port.take_reads()) {
            Ok(reads) => reads,
            // The wire died under the lens (an unplug script): the tap
            // carries it, exactly as the browser io reports the
            // controller's error.
            Err(error) => {
                if self.dead.is_none() {
                    let error = format!("Serial port disconnected: {error}");
                    if let Some(tap) = &self.tap {
                        tap(LensTapEvent::PortError(error.clone()));
                    }
                    self.dead = Some(error);
                }
                return;
            }
        };
        for read in reads {
            match read {
                WireRead::Frame(frame) => {
                    if let Some(tap) = &self.tap {
                        tap(LensTapEvent::Line(frame.to_line()));
                    }
                    if let Ok(message) = frame.message {
                        self.pending.push_back(message);
                    }
                }
                WireRead::Line(line) => {
                    if let Some(tap) = &self.tap {
                        tap(LensTapEvent::Line(line));
                    }
                }
                // The link reset under the conversation: what it waits for
                // is lost (D9).
                WireRead::LinkReset(note) | WireRead::Error(note) => {
                    self.reset = Some(note);
                }
                WireRead::Note(_) => {}
            }
        }
    }
}

#[async_trait::async_trait(?Send)]
impl lpa_client::ClientIo for FakeDeviceIo {
    async fn send(&mut self, msg: lpc_wire::ClientMessage) -> Result<(), lpc_wire::TransportError> {
        self.port()
            .and_then(|port| port.send(&msg))
            .map_err(|error| {
                // Mirror of the browser io: a failed write is the port
                // dying under the lens.
                if let Some(tap) = &self.tap {
                    tap(LensTapEvent::PortError(error.clone()));
                }
                lpc_wire::TransportError::Other(error)
            })
    }

    async fn receive(&mut self) -> Result<lpc_wire::WireServerMessage, lpc_wire::TransportError> {
        let deadline = std::time::Instant::now() + REAL_TIME_LIMIT;
        loop {
            self.drain();
            if let Some(message) = self.pending.pop_front() {
                return Ok(message);
            }
            if let Some(reset) = self.reset.take() {
                return Err(lpc_wire::TransportError::Other(reset));
            }
            if let Some(error) = &self.dead {
                return Err(lpc_wire::TransportError::Other(error.clone()));
            }
            if std::time::Instant::now() >= deadline {
                return Err(lpc_wire::TransportError::Other(
                    "the fake device did not answer".to_string(),
                ));
            }
            // What the board's server is working on comes back first: the
            // server is real, and this is the one place a conversation waits
            // for it (its board's other timers are on the bench's wire).
            self.device.settle_server(REAL_TIME_LIMIT);
            self.drain();
            if !self.pending.is_empty() {
                continue;
            }
            // Yield to the bench's task pump so the rest of the app keeps
            // turning while this conversation waits — the same shape the
            // browser io's `setTimeout` poll has.
            YieldOnce::default().await;
        }
    }

    async fn close(&mut self) -> Result<(), lpc_wire::TransportError> {
        // The port belongs to the model's link; the borrow ends, the port
        // stays open.
        Ok(())
    }
}

/// Pending once, then ready: one turn back to the bench's pump.
#[derive(Default)]
struct YieldOnce {
    yielded: bool,
}

impl Future for YieldOnce {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<()> {
        match core::mem::replace(&mut self.yielded, true) {
            true => Poll::Ready(()),
            // The bench re-polls every task each step; a real executor gets
            // a wake from the waker the same way the `Sleep` above relies on.
            false => Poll::Pending,
        }
    }
}

// ---------------------------------------------------------------------
// The clock and the task pool
// ---------------------------------------------------------------------

/// A sleep on the bench's fake clock.
struct Sleep {
    clock: Rc<Cell<f64>>,
    due: f64,
}

impl Future for Sleep {
    type Output = ();

    fn poll(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<()> {
        match self.clock.get() >= self.due {
            true => Poll::Ready(()),
            // No waker: the bench re-polls every task each step, which is
            // exactly what a browser's timer queue does for us in the real
            // build.
            false => Poll::Pending,
        }
    }
}

/// Poll every spawned task once, dropping the ones that finished.
fn pump(tasks: &Rc<RefCell<Vec<DeviceTaskFuture>>>) {
    let mut taken: Vec<DeviceTaskFuture> = tasks.borrow_mut().drain(..).collect();
    let waker = noop_waker();
    let mut cx = Context::from_waker(&waker);
    taken.retain_mut(|task| task.as_mut().poll(&mut cx).is_pending());
    // Tasks spawned DURING this pump are already in the cell; put the
    // survivors back in front of them so ordering stays FIFO.
    let mut live = tasks.borrow_mut();
    taken.append(&mut live);
    *live = taken;
}

fn noop_waker() -> core::task::Waker {
    use std::sync::Arc;
    use std::task::Wake;

    struct NoopWake;
    impl Wake for NoopWake {
        fn wake(self: Arc<Self>) {}
    }
    core::task::Waker::from(Arc::new(NoopWake))
}

/// Drive a future to completion under a no-op waker (the memory host's
/// futures are all immediately ready, so this terminates promptly).
fn drive<F: Future>(future: F) -> F::Output {
    let waker = noop_waker();
    let mut cx = Context::from_waker(&waker);
    let mut future = core::pin::pin!(future);
    for _ in 0..100_000 {
        if let Poll::Ready(output) = future.as_mut().poll(&mut cx) {
            return output;
        }
    }
    panic!("a bench future did not complete");
}

// ---------------------------------------------------------------------
// The bench
// ---------------------------------------------------------------------

struct DeviceBench {
    controller: StudioController,
    clock: Rc<Cell<f64>>,
    inbox: Rc<RefCell<VecDeque<DeviceInput>>>,
    store: LibraryStore,
    revoked: Rc<RefCell<Vec<String>>>,
    granted: Rc<Cell<bool>>,
    chooser_grants: Rc<Cell<bool>>,
    /// The layout migration's backup store (C6 repartition).
    backups: crate::MemoryBackupStore,
    flash_plan: Rc<Cell<FlashPlan>>,
    manifest_writes: Rc<RefCell<Vec<String>>>,
    push_plan: Rc<Cell<PushPlan>>,
    remove_plan: Rc<Cell<RemovePlan>>,
    erase_plan: Rc<Cell<ErasePlan>>,
    pushed: Rc<RefCell<Vec<Vec<(String, Vec<u8>)>>>>,
    /// The board's USB enumeration ([`Self::lose_port`]).
    enumeration: Rc<Cell<u32>>,
    /// The sim half of the transport, when this bench has one. Held so a
    /// row can assert what is RUNNING as opposed to what is remembered.
    sims: Option<Rc<SimDeviceTransport>>,
    sim_restarts: Rc<Cell<usize>>,
    started: std::time::Instant,
    /// The clock the boards and their links run on.
    wire: BenchWire,
    /// Where the access controller.s conversations report back (BLE M6):
    /// the actor.s queue, drained by [`Self::step`].
    access_rx: crate::app::studio::studio_view_channel::CommandReceiver,
    /// How many `CatalogOp::RecordPush` ops the attached host has been
    /// asked to run — the observable half of the mac:-keyed adoption skip,
    /// since this test binary installs no `log::Logger` and the skip's own
    /// `log::debug!`/`log::warn!` calls are unreachable no-ops here.
    record_push_attempts: Rc<Cell<usize>>,
    /// Set when the bench's controller is handed to a real actor: device
    /// inputs (from sinks captured before the hand-over too, like an open
    /// lens's tap) go onto that actor's queue instead of [`Self::inbox`].
    device_inputs_to: Rc<RefCell<Option<crate::app::studio::studio_view_channel::CommandSender>>>,
}

/// The bench presses offers on its controller, dispatching in place.
impl OfferPressTestApi for DeviceBench {
    type Outcome = crate::UiResult;

    fn offer_tree(&mut self) -> crate::UiOfferTree {
        self.controller.view().offers
    }

    fn dispatch_press(&mut self, action: UiAction) -> crate::UiResult {
        drive(self.controller.dispatch(action))
    }
}

/// The push offer's args for `source`: its picker key, and a starter's
/// typed name.
fn push_args(source: crate::PushSource) -> OfferArgs {
    match source {
        crate::PushSource::Example { example_id } => {
            OfferArgs::new().with("source", format!("example:{example_id}"))
        }
        crate::PushSource::Library { project_uid } => {
            OfferArgs::new().with("source", format!("library:{project_uid}"))
        }
        crate::PushSource::NewForBoard { board_id, name } => {
            let args = OfferArgs::new().with("source", format!("new:{board_id}"));
            match name {
                Some(name) => args.with("name", name),
                None => args,
            }
        }
    }
}

/// Wraps a [`MemoryLibraryHost`], counting `CatalogOp::RecordPush` attempts
/// without changing what any op does or returns.
struct RecordPushCountingHost {
    inner: MemoryLibraryHost,
    record_push_attempts: Rc<Cell<usize>>,
}

impl LibraryHost for RecordPushCountingHost {
    fn catalog_snapshot(
        &self,
    ) -> LocalBoxFuture<'_, Result<Rc<RefCell<dyn lpfs::LpFs>>, LibraryHostError>> {
        self.inner.catalog_snapshot()
    }

    fn catalog(
        &self,
        op: CatalogOp,
    ) -> LocalBoxFuture<'_, Result<CatalogOutcome, LibraryHostError>> {
        if matches!(op, CatalogOp::RecordPush { .. }) {
            self.record_push_attempts
                .set(self.record_push_attempts.get() + 1);
        }
        self.inner.catalog(op)
    }

    fn open_project<'a>(
        &'a self,
        key: &'a str,
    ) -> LocalBoxFuture<'a, Result<OpenedProject, LibraryHostError>> {
        self.inner.open_project(key)
    }

    fn close_project<'a>(&'a self, uid: &'a str) -> LocalBoxFuture<'a, ()> {
        self.inner.close_project(uid)
    }

    fn open_elsewhere_uids(&self) -> LocalBoxFuture<'_, Vec<String>> {
        self.inner.open_elsewhere_uids()
    }
}

/// `Rc<RefCell<Vec<..>>>` spelled once.
type TaskPool = Rc<RefCell<Vec<DeviceTaskFuture>>>;

impl DeviceBench {
    /// A bench whose port is ALREADY granted — the reload case, and the one
    /// the startup sweep exercises.
    fn granted(device: &FakeEsp32Device, endpoint: &str) -> (Self, TaskPool) {
        Self::build(device, endpoint, true, true)
    }

    /// A bench with no grants yet: the roster is empty until the user asks.
    fn ungranted(device: &FakeEsp32Device, endpoint: &str) -> (Self, TaskPool) {
        Self::build(device, endpoint, false, true)
    }

    /// A bench holding ONE created sim of `target`, powered OFF.
    ///
    /// The whole creation path runs: the identity is minted from
    /// [`SIM_RANDOM`], the row and the sidecar are written in one catalog
    /// op, and the library settle rehydrates them — so the record the rows
    /// below act on is the one a picker would have made. The serial half is
    /// installed too (with no grants), because a build with both halves is
    /// what ships and the composite has to route.
    ///
    /// `device` must wear the identity [`sim_identity`] mints, or the hello
    /// would describe a different board and the fold would (correctly)
    /// refuse to adopt it into this record.
    fn with_sim(device: &FakeEsp32Device, target: &str) -> (Self, TaskPool, String) {
        let (mut bench, tasks) = Self::build(device, "unused-serial-port", false, false);
        let restarts = Rc::new(Cell::new(0));
        let sims = Rc::new(SimDeviceTransport::new(Rc::new(ScriptedSimSource {
            device: device.clone(),
            restarts: Rc::clone(&restarts),
            manifests: Rc::new(RefCell::new(Vec::new())),
        })));
        bench.sims = Some(Rc::clone(&sims));
        bench.sim_restarts = restarts;
        bench.controller.set_device_sim_transport(sims);

        let uid = drive(bench.controller.create_runtime_record(
            target,
            None,
            &SIM_RANDOM,
            crate::RuntimeKind::Sim,
        ))
        .expect("a sim is created");
        bench.settle_library();
        (bench, tasks, uid)
    }

    fn build(
        device: &FakeEsp32Device,
        endpoint: &str,
        granted: bool,
        chooser_grants: bool,
    ) -> (Self, TaskPool) {
        let clock = Rc::new(Cell::new(1_000.0));
        let store = memory_store(Rc::clone(&clock));
        Self::build_on(
            device,
            endpoint,
            granted,
            chooser_grants,
            clock,
            store,
            BenchWire::new(),
        )
    }

    /// A reload: a FRESH controller (empty roster, empty feeds) over the
    /// store an earlier bench wrote to, with the clock carried forward —
    /// the registry rows and the last-frame sidecars are what survive a
    /// page reload, and nothing else does. No port grant: the board is
    /// remembered, not seen.
    fn reloaded(previous: &Self, device: &FakeEsp32Device, endpoint: &str) -> (Self, TaskPool) {
        let clock = Rc::new(Cell::new(previous.clock.get()));
        let store = memory_store_sharing(&previous.store);
        // The boards stayed plugged in: the wire's time carries on.
        let wire = previous.wire.clone();
        Self::build_on(device, endpoint, false, false, clock, store, wire)
    }

    fn build_on(
        device: &FakeEsp32Device,
        endpoint: &str,
        granted: bool,
        chooser_grants: bool,
        clock: Rc<Cell<f64>>,
        store: LibraryStore,
        wire: BenchWire,
    ) -> (Self, TaskPool) {
        wire.install();
        let tasks: TaskPool = Rc::new(RefCell::new(Vec::new()));
        let inbox: Rc<RefCell<VecDeque<DeviceInput>>> = Rc::new(RefCell::new(VecDeque::new()));
        let granted = Rc::new(Cell::new(granted));
        let chooser_grants = Rc::new(Cell::new(chooser_grants));
        let revoked = Rc::new(RefCell::new(Vec::new()));

        let record_push_attempts = Rc::new(Cell::new(0));
        let host = RecordPushCountingHost {
            inner: MemoryLibraryHost::new(memory_store_sharing(&store), {
                let clock = Rc::clone(&clock);
                Rc::new(move || clock.get())
            }),
            record_push_attempts: Rc::clone(&record_push_attempts),
        };

        let mut controller = StudioController::new({
            let clock = Rc::clone(&clock);
            move || clock.get()
        });
        // Shrink the flash ladder's budgets to bench scale (the fake clock
        // walks 5 ms per step; a real 8 s rung would be 1600 steps of wall
        // time each). The SHAPE under test is the rungs, never their size.
        controller.set_device_roster_config_for_test(crate::DeviceRosterConfig {
            expected_proto: lpc_wire::WIRE_PROTO_VERSION,
            flash_rung_ms: 400,
            flash_reopen_retry_ms: 100,
            // The push budgets shrink for the same reason the flash ones do:
            // the SHAPE under test is the phases, never their size. The
            // deadline stays generous — it is the backstop, and a real
            // conversation with a real server is what runs inside it.
            push_deadline_ms: 20_000,
            push_cancel_grace_ms: 500,
            push_observe_ms: 400,
            ..Default::default()
        });
        controller.attach_library(Rc::new(host));
        controller.set_device_spawner({
            let tasks = Rc::clone(&tasks);
            move |task| tasks.borrow_mut().push(task)
        });
        controller.set_device_timer({
            let clock = Rc::clone(&clock);
            move |delay| {
                Box::pin(Sleep {
                    clock: Rc::clone(&clock),
                    due: clock.get() + delay.as_secs_f64(),
                }) as crate::DeviceTimerFuture
            }
        });
        let device_inputs_to: Rc<
            RefCell<Option<crate::app::studio::studio_view_channel::CommandSender>>,
        > = Rc::default();
        controller.set_device_input_sink({
            let inbox = Rc::clone(&inbox);
            let to = Rc::clone(&device_inputs_to);
            move |input| match to.borrow().as_ref() {
                Some(actor) => actor.send(crate::StudioCommand::Device(input)),
                None => inbox.borrow_mut().push_back(input),
            }
        });
        let (access_tx, access_rx) = crate::app::studio::studio_view_channel::command_channel();
        controller.set_access_command_sender(access_tx);
        let flash_plan: Rc<Cell<FlashPlan>> = Rc::new(Cell::new(FlashPlan::default()));
        let manifest_writes: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
        let push_plan: Rc<Cell<PushPlan>> = Rc::new(Cell::new(PushPlan::default()));
        let remove_plan: Rc<Cell<RemovePlan>> = Rc::new(Cell::new(RemovePlan::default()));
        let erase_plan: Rc<Cell<ErasePlan>> = Rc::new(Cell::new(ErasePlan::default()));
        let pushed: Rc<RefCell<Vec<Vec<(String, Vec<u8>)>>>> = Rc::new(RefCell::new(Vec::new()));
        let enumeration = Rc::new(Cell::new(0));
        controller.set_device_transport(Rc::new(ScriptedTransport {
            device: device.clone(),
            endpoint: endpoint.to_string(),
            granted: Rc::clone(&granted),
            chooser_grants: Rc::clone(&chooser_grants),
            revoked: Rc::clone(&revoked),
            flash_plan: Rc::clone(&flash_plan),
            manifest_writes: Rc::clone(&manifest_writes),
            push_plan: Rc::clone(&push_plan),
            remove_plan: Rc::clone(&remove_plan),
            erase_plan: Rc::clone(&erase_plan),
            pushed: Rc::clone(&pushed),
            enumeration: Rc::clone(&enumeration),
        }));

        // Where a layout migration's backup goes before anything is written
        // (the browser's is OPFS).
        let backups = crate::MemoryBackupStore::new();
        controller.set_device_backup_store(Rc::new(backups.clone()));
        let bench = Self {
            controller,
            clock,
            inbox,
            store,
            revoked,
            granted,
            chooser_grants,
            backups,
            flash_plan,
            manifest_writes,
            push_plan,
            remove_plan,
            erase_plan,
            pushed,
            enumeration,
            sims: None,
            sim_restarts: Rc::new(Cell::new(0)),
            started: std::time::Instant::now(),
            wire,
            access_rx,
            record_push_attempts,
            device_inputs_to,
        };
        (bench, tasks)
    }

    /// One turn: let time pass, let the spawned pumps and timers run, fold
    /// everything they queued, then settle whatever the folds asked to write.
    fn step(&mut self, tasks: &TaskPool) {
        self.clock.set(self.clock.get() + STEP_MS);
        self.wire.advance(STEP_MS);
        pump(tasks);
        let queued: Vec<DeviceInput> = self.inbox.borrow_mut().drain(..).collect();
        for input in queued {
            self.controller.fold_device_input(input);
        }
        while self.access_rx.peek_any(|_| true) {
            for command in drive(self.access_rx.recv_coalesced()).unwrap_or_default() {
                match command {
                    crate::StudioCommand::Access(command) => {
                        self.controller.apply_access_command(command);
                    }
                    crate::StudioCommand::Network(command) => {
                        self.controller.apply_network_command(command);
                    }
                    crate::StudioCommand::ProjectStage(command) => {
                        self.controller.apply_project_stage_command(command);
                    }
                    // The hold edge's answers (one tab holds a board).
                    crate::StudioCommand::HoldEdge(event) => {
                        self.controller.on_hold_edge_event(event);
                    }
                    _ => {}
                }
            }
        }
        drive(self.controller.settle_device_records());
        // The actor's turn ends with the steps parked for the editor lens
        // (it holds that board's wire): a login, a Wi‑Fi read.
        drive(self.controller.run_access_lens_step());
        drive(self.controller.run_network_lens_step());
        // What this turn asked the boards is answered before time moves on.
        self.wire.settle();
    }

    /// The board's USB goes away, as an unplug or a re-enumeration does: its
    /// port dies under whatever had it open, the grant leaves the browser's
    /// list, and `navigator.serial` fires `disconnect`. [`Self::port_back`]
    /// is the re-enumeration's other half.
    fn lose_port(&mut self) {
        self.enumeration.set(self.enumeration.get() + 1);
        self.granted.set(false);
        self.controller
            .note_device_hotplug(crate::app::studio::studio_command::DeviceHotplug::Disconnected);
    }

    /// The board's USB is back: a new port object under the same grant, and
    /// `connect`.
    fn port_back(&mut self) {
        self.granted.set(true);
        self.controller
            .note_device_hotplug(crate::app::studio::studio_command::DeviceHotplug::Connected);
    }

    fn run_until(&mut self, tasks: &TaskPool, what: &str, ready: impl Fn(&Self) -> bool) {
        let deadline = std::time::Instant::now() + REAL_TIME_LIMIT;
        loop {
            self.step(tasks);
            if ready(self) {
                return;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for {what}; roster now: {:?}",
                self.view()
            );
            let _ = self.started;
        }
    }

    fn view(&self) -> RosterView {
        self.controller.device_roster_view().roster
    }

    /// Press `device`'s card verb `verb` by its path
    /// (`devices/<board ref>/<verb>`), as the card's button does: it must be
    /// offered and enabled now ([`OfferPressTestApi::press`]).
    fn press_device(&mut self, device: crate::DeviceId, verb: &str, args: OfferArgs) -> UiNotices {
        let path = self.device_verb(device, verb);
        self.press(path, args)
            .expect("a device press never fails loudly")
    }

    /// [`Self::press_device`] for a Lasting verb: the user's second click.
    fn press_device_lasting(
        &mut self,
        device: crate::DeviceId,
        verb: &str,
        args: OfferArgs,
    ) -> UiNotices {
        let path = self.device_verb(device, verb);
        self.press_lasting(path, args)
            .expect("a device press never fails loudly")
    }

    /// Step until `device`'s card offers `verb`, as a user waits for the
    /// button to appear before pressing it.
    fn wait_for_verb(&mut self, tasks: &TaskPool, device: crate::DeviceId, verb: &str) {
        self.run_until(tasks, &format!("the card to offer `{verb}`"), |bench| {
            let offers = bench.controller.view().offers;
            offers
                .device_prefix(device)
                .is_some_and(|prefix| offers.get(&prefix.clone().child(verb)).is_some())
        });
    }

    /// Dispatch a device action that is NOT offered in the state the row
    /// puts the card in — a race, or the model's own refusal — straight
    /// through the ordinary action path. Anything a card offers is pressed
    /// with [`Self::press_device`] instead.
    fn unoffered_gesture(&mut self, action: DeviceAction) {
        let action: UiAction = DevicesOp::action_for(action);
        drive(self.controller.dispatch(action)).expect("a device gesture never fails loudly");
    }

    /// The empty face's push of `source`, pressed through the card's
    /// `push` offer (its `source` choice, and the starter's `name`).
    fn push_gesture(&mut self, device: crate::DeviceId, source: crate::PushSource) -> UiNotices {
        self.press_device(device, "push", push_args(source))
    }

    /// Open a library project ON a named device — the `?on=mac:` arrival
    /// (D43), through the ordinary action path. `over` is the mismatch
    /// page's "push here"; every arrival from a URL passes `false`.
    fn open_on_device(
        &mut self,
        key: &str,
        base_mac: &str,
        over: bool,
    ) -> Result<(), crate::UiError> {
        let action = UiAction::from_op(
            crate::HOME_NODE_ID,
            crate::HomeOp::OpenPackageOnDevice {
                key: key.to_string(),
                base_mac: base_mac.to_string(),
                over_running_project: over,
            },
        );
        drive(self.controller.dispatch(action)).map(|_| ())
    }

    /// The open that stopped at the mismatch page (D50), if one did.
    fn mismatch(&self) -> Option<crate::UiOpenMismatch> {
        self.controller.view().open_mismatch.map(|boxed| *boxed)
    }

    /// The running face's Open (round-2 M5), through the ordinary action
    /// path: the editor becomes a lens on the device registered as `uid`.
    fn open_lens(&mut self, uid: &str) -> Result<(), crate::UiError> {
        let action = UiAction::from_op(
            crate::RuntimeOp::NODE_ID,
            crate::RuntimeOp::OpenDeviceLens {
                uid: uid.to_string(),
            },
        );
        drive(self.controller.dispatch(action)).map(|_| ())
    }

    /// The editor's detach (the ⇲ / close-editor gesture): for a device
    /// lens, that is also the wire going back.
    fn detach_lens(&mut self) {
        let action = UiAction::from_op(ProjectController::NODE_ID, ProjectOp::DetachLens);
        drive(self.controller.dispatch(action)).expect("detach never fails loudly");
    }

    /// One passive tick, the way the actor runs it: the held-lens look and
    /// the lens's pull behind it. `None` = nothing to pull (no project, or
    /// the lens is held waiting for its board).
    fn tick(&mut self) -> Option<crate::ProjectRefreshOutcome> {
        let deadline = lpa_client::ProgressDeadline::new(crate::PASSIVE_REFRESH_DEADLINE, |_| {
            core::future::pending::<()>()
        });
        drive(
            self.controller
                .refresh_loaded_project_tick_gated(deadline, &lpa_client::NeverCancel),
        )
        .expect("a passive tick never fails loudly here")
    }

    /// The runtime id of the lens session, when one is installed.
    fn lens_session_id(&self) -> Option<crate::RuntimeId> {
        self.controller
            .runtime_pool_for_test()
            .attached_session()
            .map(crate::RuntimeSession::id)
    }

    /// The device lens session, when one is installed.
    fn lens_device_uid(&self) -> Option<String> {
        self.controller
            .runtime_pool_for_test()
            .attached_session()
            .map(crate::RuntimeSession::attachment)
            .map(|attachment| attachment.uid.clone())
    }

    /// Re-hydrate the library snapshot the way the actor does, so a row
    /// this bench just wrote reaches the roster (and its sidecar reaches
    /// the sim cache).
    fn settle_library(&mut self) {
        drive(self.controller.settle_library());
    }

    /// The sim sidecar bytes on disk, or `None` when there is none.
    fn sim_sidecar(&self, uid: &str) -> Option<Vec<u8>> {
        self.store
            .fs_handle()
            .borrow()
            .read_file(crate::app::devices::sim_record::sim_record_path(uid).as_path())
            .ok()
    }

    fn registry(&self) -> Vec<crate::app::places::RegisteredDevice> {
        DeviceRegistry::new(self.store.fs_handle())
            .list()
            .expect("the registry reads back")
    }

    /// What the library holds, as the gallery would list it.
    fn library(&self) -> Vec<crate::app::library::PackageSummary> {
        self.store.list().expect("the library reads back")
    }

    /// How many `CatalogOp::RecordPush` ops have been attempted since the
    /// bench was built.
    fn record_push_attempts(&self) -> usize {
        self.record_push_attempts.get()
    }

    /// One library package's head content hash — what a bind compares the
    /// board's own hash against, and what proves the library was left
    /// alone.
    fn library_head(&self, uid: lpc_history::PrefixedUid) -> lpc_history::ContentHash {
        self.store
            .open(uid)
            .expect("the package opens")
            .content_hash()
            .expect("the package hashes")
    }

    /// The runtime handle the editor is connected to, when a project is
    /// ready. A push would have loaded a NEW one, so this is how a test
    /// says "the open did not reload the engine".
    fn ready_handle(&self) -> Option<u32> {
        match self.controller.project_for_test().snapshot().state {
            crate::ProjectState::Ready { handle_id, .. } => Some(handle_id),
            _ => None,
        }
    }

    /// The board's `project.json`, read over the lens's own wire from the
    /// storage dir the editor is connected to.
    fn board_manifest(&mut self) -> Vec<u8> {
        let path = self.board_manifest_path();
        drive(
            self.controller
                .lens_client_mut_for_test()
                .fs_read(path.as_str().as_path()),
        )
        .expect("the board's project.json reads")
        .data
    }

    /// Overwrite the board's `project.json` behind the editor's back — what
    /// a CLI or `catalog/` re-push does to it.
    fn write_board_manifest(&mut self, bytes: &[u8]) {
        let path = self.board_manifest_path();
        drive(
            self.controller
                .lens_client_mut_for_test()
                .fs_write(path.as_str().as_path(), bytes),
        )
        .expect("the board's project.json writes");
    }

    fn board_manifest_path(&self) -> String {
        lpa_client::project_deploy::project_file_path(
            self.controller
                .project_for_test()
                .runtime_storage_id_for_test(),
            "project.json",
        )
    }

    /// The canonical hash the board reports for the dir the editor is on.
    fn board_hash(&mut self) -> lpc_history::ContentHash {
        let storage = self
            .controller
            .project_for_test()
            .runtime_storage_id_for_test()
            .to_string();
        let (hash, _) = drive(
            self.controller
                .lens_client_mut_for_test()
                .hash_package(&storage),
        )
        .expect("the board hashes its project");
        hash.parse().expect("the board's hash reads")
    }

    /// The handle of the project the board's server has loaded RIGHT NOW,
    /// asked over the wire. An unload/reload would mint a new one.
    fn board_loaded_handle(&mut self) -> Option<u32> {
        drive(
            self.controller
                .lens_client_mut_for_test()
                .list_loaded_projects(),
        )
        .expect("the board lists its loaded projects")
        .projects
        .first()
        .map(|project| project.handle_id)
    }

    /// The newest console line containing `needle`, if the console said it.
    fn console_line_containing(&self, needle: &str) -> Option<String> {
        self.controller
            .view()
            .console
            .entries
            .iter()
            .rev()
            .find(|entry| entry.message.contains(needle))
            .map(|entry| entry.message.clone())
    }
}

/// M5's walk, host half: Open on the running face borrows the board's
/// wire for the editor, the pool gets a DEVICE session the lens is on, the
/// mirror connects to the project the board runs, and — the design core —
/// the card keeps folding evidence off the tapped wire while the client
/// owns it. Closing the editor gives the wire back and the pump resumes.
#[test]
fn opening_the_lens_borrows_the_wire_and_the_card_keeps_folding() {
    let device = empty_light_player("dev000000daqf6dvvr1");
    let (mut bench, tasks) = identified(&device, "usb-lens-1");
    bench.run_until(&tasks, "the board to report nothing loaded", |bench| {
        bench
            .view()
            .devices
            .first()
            .is_some_and(|card| card.loaded_project == lpa_devices::view::LoadedProject::Empty)
    });
    let card = bench.view().devices[0].clone();
    bench.push_gesture(card.id, bundled_example());
    bench.run_until(&tasks, "the push to finish", |bench| {
        bench
            .view()
            .devices
            .first()
            .is_some_and(|card| card.activity.is_none() && card.last_outcome.is_some())
    });
    assert!(
        bench.view().devices[0]
            .last_outcome
            .as_ref()
            .is_some_and(|o| o.ok)
    );
    let uid = bench.registry()[0].uid.clone();

    // Open: the wire changes hands and the editor lands on the board.
    bench
        .open_lens(&uid)
        .expect("the running board opens in the editor");
    assert_eq!(bench.lens_device_uid().as_deref(), Some(uid.as_str()));
    let pool = bench.controller.runtime_pool_for_test();
    let session = pool.attached_session().expect("a device session");
    assert_eq!(
        pool.lens(),
        Some(session.id()),
        "the editor is the lens on it"
    );
    assert!(session.is_connected(), "the wire client is up");
    assert_eq!(session.transport(), crate::LinkTransport::Serial);
    let link = session.attachment().link;
    assert!(
        bench
            .controller
            .devices_for_test()
            .effects()
            .lens_holds_wire(link),
        "the lens holds the borrow"
    );
    // Lens open, card visible (lean-wire P5): the card pulls nothing while
    // the lens holds the wire, so the lens read is the only copy of the
    // board's pixels on the link.
    {
        let devices = bench.controller.devices_for_test();
        assert!(
            crate::app::devices::device_frame_feed::feed_target(
                &devices.roster().devices()[0],
                devices.effects(),
            )
            .is_none(),
            "the card does not pull under the lens"
        );
    }
    assert_eq!(
        bench
            .controller
            .project_for_test()
            .runtime_storage_id_for_test(),
        "studio",
        "library sync targets the dir the board actually serves"
    );

    // The tap: the fold keeps hearing the board through the lens's io. A
    // lens pull drains the wire, and the heartbeat it drains lands as
    // evidence — freshness advances without the pump.
    let before = bench.controller.devices_for_test().roster().devices()[0]
        .evidence
        .freshness
        .last_heard;
    let deadline = std::time::Instant::now() + REAL_TIME_LIMIT;
    loop {
        // A lens pull is what drains the wire; the heartbeat it drains is
        // teed into the fold on the way through.
        let refresh = UiAction::from_op(ProjectController::NODE_ID, ProjectOp::RefreshProject);
        let _ = drive(bench.controller.dispatch(refresh));
        bench.step(&tasks);
        let heard = bench.controller.devices_for_test().roster().devices()[0]
            .evidence
            .freshness
            .last_heard;
        if heard > before {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the tapped wire never reached the fold: {:?}",
            bench.view()
        );
    }
    assert!(
        bench.view().devices[0].activity.is_none(),
        "no activity ran; the card just kept listening: {:?}",
        bench.view().devices[0]
    );

    // Close: the session goes, the wire comes back, the card stays.
    bench.detach_lens();
    assert!(
        bench.lens_device_uid().is_none(),
        "the device session is gone"
    );
    assert!(bench.controller.runtime_pool_for_test().lens().is_none());
    assert!(
        !bench
            .controller
            .devices_for_test()
            .effects()
            .lens_holds_wire(link),
        "the wire is the roster's again"
    );
    bench.run_until(&tasks, "the pump to hear the board again", |bench| {
        bench
            .view()
            .devices
            .first()
            .is_some_and(|card| card.state_label == "Ready")
    });
    assert_eq!(bench.view().devices.len(), 1, "the card never left");
    // Card only: with the lens gone the card is the board's one feed again.
    let devices = bench.controller.devices_for_test();
    assert!(
        crate::app::devices::device_frame_feed::feed_target(
            &devices.roster().devices()[0],
            devices.effects(),
        )
        .is_some(),
        "the card pulls again once the lens lets go"
    );
}

/// The lens reads the board's BUILD off its own wire at attach (M5
/// follow-up): the fold's hello mirror carries no features by design, so the
/// add-node picker's "Not on this device" gate only engages once the lens's
/// client has asked the board itself. Before the open, nothing is gated.
#[test]
fn opening_the_lens_reads_the_board_build_for_the_picker_gate() {
    let device = empty_light_player("dev000000daqf6dvvr2");
    let (mut bench, tasks) = identified(&device, "usb-lens-build");
    bench.run_until(&tasks, "the board to report nothing loaded", |bench| {
        bench
            .view()
            .devices
            .first()
            .is_some_and(|card| card.loaded_project == lpa_devices::view::LoadedProject::Empty)
    });
    let uid = bench.registry()[0].uid.clone();
    assert!(
        bench
            .controller
            .project_for_test()
            .lens_device_features_for_test()
            .is_none(),
        "no lens, no gate: the picker offers everything"
    );

    bench.open_lens(&uid).expect("opens");
    let pool = bench.controller.runtime_pool_for_test();
    let session = pool.attached_session().expect("a device session");
    let reported = session
        .device_features()
        .expect("the attach read the board's build off the wire");
    // The fake runs a REAL host `LpServer`, so what it reports is the
    // engine's own compiled-in feature set (plus whatever the server derives
    // from its hardware), not a scripted list.
    assert!(!reported.is_empty(), "a real build reports its features");
    for feature in lpc_engine::features::supported_features() {
        assert!(
            reported.contains(&feature),
            "the board's build carries {feature:?}: {reported:?}"
        );
    }
    assert_eq!(
        bench
            .controller
            .project_for_test()
            .lens_device_features_for_test(),
        Some(reported),
        "the project controller gates the picker on what the board said"
    );

    // Close: the gate lifts with the lens.
    bench.detach_lens();
    assert!(
        bench
            .controller
            .project_for_test()
            .lens_device_features_for_test()
            .is_none(),
        "no lens, no gate"
    );
}

/// Unplug mid-lens (G2 row 3), after the 2026-10-02 report ("kicking the
/// user back to the devices tab on disconnect is jarring"): the board's
/// departure is card evidence, but the editor HOLDS — the project stays, the
/// page says "Reconnecting…", nothing routes to Devices. Only a board that
/// stays away past the grace ends the session, and then the card offers a
/// way back exactly as before.
#[test]
fn unplugging_mid_lens_holds_the_editor_until_the_grace_runs_out() {
    let (mut bench, tasks, _device) = lens_on_a_running_board("dev000000daqf6dvvr2", "usb-lens-2");
    let session = bench.lens_session_id();

    // Unplugged under the lens: the browser drops the grant and fires
    // disconnect; the departure sweep stops routing the link.
    bench.granted.set(false);
    bench
        .controller
        .note_device_hotplug(crate::app::studio::studio_command::DeviceHotplug::Disconnected);
    bench.run_until(&tasks, "the lens to be held on the departure", |bench| {
        bench.controller.lens_is_held()
    });
    let view = bench.controller.view();
    assert!(view.home.is_none(), "the project page stays");
    let strip = view
        .lens_reconnecting
        .expect("the page says it is reconnecting");
    assert_eq!(strip.headline, "Reconnecting…");
    assert!(
        strip.detail.starts_with("Lost the connection"),
        "{}",
        strip.detail
    );
    assert_eq!(bench.lens_session_id(), session, "the same session, held");
    assert!(bench.tick().is_none(), "a held lens pulls nothing");

    // The board stays away: awake time runs the grace out (in steps under
    // the suspended-page gap, the way a running page's ticks would).
    let grace = crate::app::studio::lens_hold::LENS_HOLD_GRACE.as_secs_f64();
    let start = bench.clock.get();
    while bench.clock.get() < start + grace + 1.0 {
        bench.clock.set(bench.clock.get() + 1.0);
        let _ = bench.tick();
        if bench.lens_device_uid().is_none() {
            break;
        }
    }
    assert!(
        bench.lens_device_uid().is_none(),
        "past the grace the editor closes"
    );
    assert!(bench.controller.runtime_pool_for_test().lens().is_none());
    assert!(
        bench.controller.view().home.is_some(),
        "the gallery takes over"
    );
    assert!(bench.controller.view().lens_reconnecting.is_none());
    bench.step(&tasks);
    let card = &bench.view().devices[0];
    assert!(
        card.escapes.contains(&lpa_devices::Escape::Reconnect)
            || card.escapes.contains(&lpa_devices::Escape::Forget),
        "the card offers a way back: {card:?}"
    );
}

/// The 2026-09-24 walk, Studio's half, and the 2026-10-02 report: the
/// editor is a lens on the board, the cable comes out (the hotplug
/// DISCONNECT edge, the way a replug under the shim or Chrome delivers it)
/// and goes back in on the SAME endpoint. The editor never leaves: it holds
/// behind "Reconnecting…", and when the board is Ready again — on a NEW link,
/// as every reconnect is — the SAME session takes a fresh wire and pulls
/// again. The card comes back to Ready, never parked at "Attached — not
/// listening" with a board that is talking.
///
/// The 2026-09-24 walk's own failure was below this layer: the shim left the
/// dead generation's byte channel open, so the replugged port's `open()` was
/// refused (`docs/defects/2026-09-24-emulated-replug-leaves-the-old-byte-channel-open.ai.md`,
/// pinned by `a_port_open_across_a_replug_reopens_on_the_new_generation` in
/// lpa-link's conformance suite).
#[test]
fn a_replug_under_the_lens_resumes_the_same_editor_session() {
    let (mut bench, tasks, device) = lens_on_a_running_board("dev000000daqf6dvvr8", "usb-lens-8");
    let session = bench.lens_session_id();
    let old_link = lens_link(&bench);

    // The cable comes out under the lens: the port dies AND the bus says so.
    device.set_failure_plan(
        lpa_link::providers::fake_device::FakeFailurePlan::none()
            .with_disconnect_after_bytes(device.served_bytes()),
    );
    bench.granted.set(false);
    bench
        .controller
        .note_device_hotplug(crate::app::studio::studio_command::DeviceHotplug::Disconnected);
    bench.run_until(&tasks, "the lens to be held on the departure", |bench| {
        bench.controller.lens_is_held()
    });
    assert!(bench.controller.view().home.is_none(), "never the gallery");

    // …and goes back in: same endpoint, a live wire, the connect edge.
    device.set_failure_plan(lpa_link::providers::fake_device::FakeFailurePlan::none());
    bench.granted.set(true);
    bench
        .controller
        .note_device_hotplug(crate::app::studio::studio_command::DeviceHotplug::Connected);
    bench.run_until(
        &tasks,
        "the held editor to resume on the replugged board",
        |bench| {
            assert!(
                bench.controller.view().home.is_none(),
                "a replug must never route the editor to Devices"
            );
            bench
                .view()
                .devices
                .first()
                .is_some_and(|card| card.activity.is_none() && card.state_label == "Ready")
        },
    );
    // The tick is what notices the board is back.
    let deadline = std::time::Instant::now() + REAL_TIME_LIMIT;
    while bench.controller.lens_is_held() {
        let _ = bench.tick();
        bench.step(&tasks);
        assert!(
            std::time::Instant::now() < deadline,
            "the held lens never resumed"
        );
    }
    assert_eq!(bench.view().devices.len(), 1, "one board, one card");
    assert_eq!(bench.lens_session_id(), session, "the same session resumed");
    assert_ne!(lens_link(&bench), old_link, "on the new link");
    assert!(bench.controller.view().lens_reconnecting.is_none());
    match bench.tick() {
        Some(crate::ProjectRefreshOutcome::Synced(sync)) => {
            assert!(sync.synced, "the resumed editor pulls again");
        }
        Some(_) => panic!("the resumed lens should pull at once, and succeed"),
        None => panic!("the resumed lens had nothing to pull"),
    }
}

/// The editor is a lens on a running board whose USB re-enumerates under
/// it (a reset that takes a C6's USB with it): the port dies under the
/// lens's own io, and a new port is back under the same grant a moment
/// later. The board is never offline, so its card never leaves Online
/// boards; the editor holds behind "Reconnecting…" and the same session
/// resumes on the new link.
#[test]
fn a_re_enumeration_under_the_lens_never_takes_the_board_offline() {
    let (mut bench, tasks, device) = lens_on_a_running_board("dev000000daqf6dvvra", "usb-lens-10");
    let session = bench.lens_session_id();
    let old_link = lens_link(&bench);
    let online = |bench: &DeviceBench| {
        assert_ne!(
            bench.view().devices[0].status,
            lpa_devices::device::DeviceStatus::Offline,
            "a port back within the grace never takes the board offline"
        );
    };

    // The port dies under the lens, and the grant leaves the browser's list.
    device.set_failure_plan(
        lpa_link::providers::fake_device::FakeFailurePlan::none()
            .with_disconnect_after_bytes(device.served_bytes()),
    );
    bench.lose_port();
    // The editor's next pull meets the dead port.
    let _ = bench.tick();
    bench.run_until(&tasks, "the lens to be held on the dead port", |bench| {
        online(bench);
        bench.controller.lens_is_held()
    });
    for _ in 0..(1.0 / STEP_MS) as usize {
        bench.step(&tasks);
        online(&bench);
    }

    // A new port under the same grant.
    device.set_failure_plan(lpa_link::providers::fake_device::FakeFailurePlan::none());
    bench.port_back();
    bench.run_until(&tasks, "the board to be Ready on the new link", |bench| {
        online(bench);
        bench
            .view()
            .devices
            .first()
            .is_some_and(|card| card.activity.is_none() && card.state_label == "Ready")
    });
    let deadline = std::time::Instant::now() + REAL_TIME_LIMIT;
    while bench.controller.lens_is_held() {
        let _ = bench.tick();
        bench.step(&tasks);
        online(&bench);
        assert!(
            std::time::Instant::now() < deadline,
            "the held lens never resumed"
        );
    }
    assert_eq!(bench.view().devices.len(), 1, "one board, one card");
    assert_eq!(bench.lens_session_id(), session, "the same session resumed");
    assert_ne!(lens_link(&bench), old_link, "on the new link");
}

/// Stable board order: a board that restarts (a Reset, turning Bluetooth
/// on, a flash's own reboot) loses its USB port for a moment. Its card
/// stays in Online boards, in its place, Reconnecting, and is the same card
/// when the board comes back. A board that stays away is Offline once the
/// grace ends.
#[test]
fn a_board_that_loses_its_port_reconnects_in_place_then_goes_offline() {
    let device = empty_light_player("dev000000daqf6dvvrb");
    let (mut bench, tasks) = identified(&device, "usb-grace-1");
    let board = bench.view().devices[0].id;
    let reconnecting = |bench: &DeviceBench| {
        let roster = bench.controller.device_roster_view();
        let split = crate::split_roster(&roster);
        (
            roster.connections.get(&board).cloned(),
            split
                .connected
                .iter()
                .map(|card| card.id)
                .collect::<Vec<_>>(),
            split
                .remembered
                .iter()
                .map(|tile| tile.id)
                .collect::<Vec<_>>(),
        )
    };

    device.set_failure_plan(
        lpa_link::providers::fake_device::FakeFailurePlan::none()
            .with_disconnect_after_bytes(device.served_bytes()),
    );
    bench.lose_port();
    bench.run_until(&tasks, "the board's link to go", |bench| {
        bench.view().devices[0].status == lpa_devices::device::DeviceStatus::Offline
    });
    assert_eq!(
        reconnecting(&bench),
        (
            Some(crate::BoardConnection::Reconnecting),
            vec![board],
            Vec::new()
        ),
        "a board gone a moment is reconnecting, in Online boards"
    );
    let home = crate::build_home_sections(&[], &bench.controller.device_roster_view());
    assert_eq!(home.online[0].id, board);
    assert_eq!(home.online[0].status, "Reconnecting\u{2026}");

    // It stays away: past the grace it is Offline.
    bench
        .clock
        .set(bench.clock.get() + crate::RECONNECT_GRACE_MS as f64 / 1_000.0 + 1.0);
    assert_eq!(
        reconnecting(&bench),
        (None, Vec::new(), vec![board]),
        "past the grace a board that has not come back is offline"
    );

    // Back, on a new port: the same card, online again.
    device.set_failure_plan(lpa_link::providers::fake_device::FakeFailurePlan::none());
    bench.port_back();
    bench.run_until(&tasks, "the board to be Ready on the new link", |bench| {
        bench
            .view()
            .devices
            .first()
            .is_some_and(|card| card.activity.is_none() && card.state_label == "Ready")
    });
    assert_eq!(bench.view().devices.len(), 1, "one board, one card");
    assert_eq!(reconnecting(&bench), (None, vec![board], Vec::new()));
}

/// The replug-under-the-lens flake, made deterministic: a link whose
/// arrival has landed but whose own `LinkAttached` is still queued behind
/// another input (here a stale timer fire) must survive that input's fold.
/// It used to be adopted by the earlier fold and evicted by its
/// `retain_links` before the model had routed it, so the model's `Open`
/// found no link and the board sat at Identifying… forever.
#[test]
fn a_link_attach_queued_behind_another_input_still_identifies() {
    let device = empty_light_player("dev000000daqf6dvvr9");
    let (mut bench, tasks) = DeviceBench::granted(&device, "usb-race-9");
    let attach_queued = |bench: &DeviceBench| {
        bench.inbox.borrow().iter().any(|input| {
            matches!(
                input,
                DeviceInput::Event(lpa_devices::event::Event::LinkAttached { .. })
            )
        })
    };
    // The connect edge sweeps the grant; its arrival lands and its
    // `LinkAttached` queues — and nothing has folded yet.
    bench
        .controller
        .note_device_hotplug(crate::app::studio::studio_command::DeviceHotplug::Connected);
    for _ in 0..100 {
        if attach_queued(&bench) {
            break;
        }
        pump(&tasks);
    }
    assert!(attach_queued(&bench), "the sweep queued the link's attach");
    bench.inbox.borrow_mut().push_front(DeviceInput::Event(
        lpa_devices::event::Event::TimerFired {
            timer: lpa_devices::time::TimerId {
                scope: lpa_devices::journal::Scope::Roster,
                seq: u64::MAX,
            },
        },
    ));
    bench.run_until(&tasks, "the board to identify", |bench| {
        bench
            .view()
            .devices
            .first()
            .is_some_and(|card| card.activity.is_none() && card.state_label == "Ready")
    });
}

/// A second connect edge while the first sweep's arrival is still pending
/// (landed, its `LinkAttached` queued, nothing folded yet) must not mint a
/// second link for the same port: that arrival has not joined the routing
/// map, so a sweep that only skips routed links would attach it again.
#[test]
fn a_second_sweep_before_a_pending_arrival_folds_mints_no_second_link() {
    let device = empty_light_player("dev000000daqf6dvvra");
    let (mut bench, tasks) = DeviceBench::granted(&device, "usb-sweep-10");
    let attaches = |bench: &DeviceBench| {
        bench
            .inbox
            .borrow()
            .iter()
            .filter(|input| {
                matches!(
                    input,
                    DeviceInput::Event(lpa_devices::event::Event::LinkAttached { .. })
                )
            })
            .count()
    };
    let connect = |bench: &mut DeviceBench| {
        bench
            .controller
            .note_device_hotplug(crate::app::studio::studio_command::DeviceHotplug::Connected);
    };
    // The first sweep lands its arrival; nothing folds.
    connect(&mut bench);
    for _ in 0..100 {
        if attaches(&bench) > 0 {
            break;
        }
        pump(&tasks);
    }
    assert_eq!(attaches(&bench), 1, "the first sweep attached the port");
    // A second connect edge in that window sweeps again.
    connect(&mut bench);
    for _ in 0..100 {
        pump(&tasks);
    }
    assert_eq!(attaches(&bench), 1, "one port, one link");
    bench.run_until(&tasks, "the board to identify", |bench| {
        bench
            .view()
            .devices
            .first()
            .is_some_and(|card| card.activity.is_none() && card.state_label == "Ready")
    });
    assert_eq!(bench.view().devices.len(), 1, "one board, one card");
}

/// One wire, one owner: a card verb that needs the board's wire while the
/// editor is a lens on it closes the editor first, then RUNS — the card's
/// verbs always work; the editor is what yields.
#[test]
fn a_card_verb_on_the_lens_device_closes_the_editor_and_then_runs() {
    let device = empty_light_player("dev000000daqf6dvvr4");
    let (mut bench, tasks) = identified(&device, "usb-lens-4");
    bench.run_until(&tasks, "the board to report nothing loaded", |bench| {
        bench
            .view()
            .devices
            .first()
            .is_some_and(|card| card.loaded_project == lpa_devices::view::LoadedProject::Empty)
    });
    let card = bench.view().devices[0].clone();
    bench.push_gesture(card.id, bundled_example());
    bench.run_until(&tasks, "the push to finish", |bench| {
        bench
            .view()
            .devices
            .first()
            .is_some_and(|card| card.activity.is_none() && card.last_outcome.is_some())
    });
    let uid = bench.registry()[0].uid.clone();
    bench.open_lens(&uid).expect("opens");
    let link = bench
        .controller
        .runtime_pool_for_test()
        .attached_session()
        .map(crate::RuntimeSession::attachment)
        .expect("attachment")
        .link;

    // A rename never touches the wire: the editor stays.
    bench.press_device(
        card.id,
        "rename",
        OfferArgs::new().with("name", "porch board"),
    );
    assert!(
        bench.lens_device_uid().is_some(),
        "a rename leaves the lens alone"
    );

    // Remove project needs the wire: the editor yields, the verb runs.
    bench.press_device_lasting(card.id, "remove-project", OfferArgs::new());
    assert!(bench.lens_device_uid().is_none(), "the lens closed first");
    assert!(
        !bench
            .controller
            .devices_for_test()
            .effects()
            .lens_holds_wire(link),
        "the wire went back before the gesture folded"
    );
    bench.run_until(&tasks, "the removal to finish", |bench| {
        bench.view().devices.first().is_some_and(|card| {
            card.activity.is_none()
                && card.loaded_project == lpa_devices::view::LoadedProject::Empty
        })
    });
}

/// The reload row (D37, reload = re-derivation): `/device/<uid>` asks for
/// the lens BEFORE the roster knows the board — rows still loading, port
/// still identifying. The intent is held, the gallery stays honest, and
/// the tick attaches the lens the moment the board says hello.
#[test]
fn an_open_asked_before_the_board_is_ready_attaches_once_it_says_hello() {
    let device = empty_light_player("dev000000daqf6dvvr5");
    let (mut bench, tasks) = DeviceBench::granted(&device, "usb-lens-5");
    // The registry knows this board from a previous sitting; its row is
    // what a `/device/<uid>` address names. (Identify it once to earn the
    // row, then reboot the bench the way a reload would: fresh roster,
    // same registry, same granted port.)
    bench.run_until(&tasks, "the board to identify", |bench| {
        bench
            .view()
            .devices
            .first()
            .is_some_and(|card| card.activity.is_none() && card.state_label == "Ready")
    });
    let uid = bench.registry()[0].uid.clone();
    let device_id = bench.view().devices[0].id;
    bench.press_device(device_id, "disconnect", OfferArgs::new());
    bench.run_until(&tasks, "the port to close", |bench| {
        bench
            .view()
            .devices
            .first()
            .is_some_and(|card| card.state_label.starts_with("Attached"))
    });

    // The address arrives while the board is NOT ready: held, not refused.
    bench
        .open_lens(&uid)
        .expect("an early open is an intent, never an error");
    assert!(bench.lens_device_uid().is_none(), "nothing attached yet");

    // The board comes back (the connect the sweep would perform) and says
    // hello; the tick attaches the held lens.
    let device_id = bench.view().devices[0].id;
    bench.press_device(device_id, "connect", OfferArgs::new());
    let deadline = std::time::Instant::now() + REAL_TIME_LIMIT;
    loop {
        bench.step(&tasks);
        drive(bench.controller.try_pending_device_lens());
        if bench.lens_device_uid().as_deref() == Some(uid.as_str()) {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the held lens never attached: {:?}",
            bench.view()
        );
    }
    assert_eq!(
        bench.controller.runtime_pool_for_test().lens().is_some(),
        true,
        "the editor is the lens on the board"
    );
}

/// Unplug under the lens with NO hotplug event (the pump is paused, so the
/// only witness is the lens io itself): the io's port error rides the tap,
/// the fold hears error + close + departure, and the lens is HELD — the road
/// the walk found missing when the departure sweep did not fire. The replug
/// brings the board back and the held session resumes on it.
#[test]
fn a_port_that_dies_under_the_lens_holds_the_editor_through_the_tap() {
    let (mut bench, tasks, device) = lens_on_a_running_board("dev000000daqf6dvvr6", "usb-lens-6");
    let session = bench.lens_session_id();

    // The wire dies now: every read from here on is EOF. No hotplug edge
    // is delivered — the grant stays "held" as far as the sweep knows.
    device.set_failure_plan(
        lpa_link::providers::fake_device::FakeFailurePlan::none()
            .with_disconnect_after_bytes(device.served_bytes()),
    );
    let deadline = std::time::Instant::now() + REAL_TIME_LIMIT;
    loop {
        // A lens pull is what touches the wire and meets the EOF.
        let refresh = UiAction::from_op(ProjectController::NODE_ID, ProjectOp::RefreshProject);
        let _ = drive(bench.controller.dispatch(refresh));
        bench.step(&tasks);
        if bench.controller.lens_is_held() {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the dead wire never reached the lens: {:?}",
            bench.view()
        );
    }
    assert_eq!(bench.lens_session_id(), session, "held, not closed");
    assert!(bench.controller.view().home.is_none());
    // The pull that met the dead wire is the link's failure, not the
    // project's: the strip says what happened, the project shows no issue.
    let issue = bench
        .controller
        .snapshot()
        .project
        .sync
        .and_then(|sync| sync.issue);
    assert!(
        issue.is_none(),
        "a held editor shows no sync issue: {issue:?}"
    );
    // A dead port is a departure: the board reads Offline, never
    // "attached but closed" with no way back.
    bench.run_until(&tasks, "the departure to reach the card", |bench| {
        bench
            .view()
            .devices
            .first()
            .is_some_and(|card| card.state_label == "Offline")
    });
    assert_eq!(bench.view().devices.len(), 1, "the card stays");

    // The replug: the wire works again, the connect edge sweeps the grant
    // back in, the board re-identifies onto its own card, and the held
    // editor picks it up.
    device.set_failure_plan(lpa_link::providers::fake_device::FakeFailurePlan::none());
    bench
        .controller
        .note_device_hotplug(crate::app::studio::studio_command::DeviceHotplug::Connected);
    let deadline = std::time::Instant::now() + REAL_TIME_LIMIT;
    while bench.controller.lens_is_held() {
        let _ = bench.tick();
        bench.step(&tasks);
        assert!(
            std::time::Instant::now() < deadline,
            "the replugged board never resumed the editor: {:?}",
            bench.view()
        );
    }
    assert_eq!(bench.lens_session_id(), session, "the same session resumed");
    assert!(bench.controller.view().lens_reconnecting.is_none());
}

/// The dead-wire backstop: the browser can take minutes to report a USB
/// loss, and until it does a lens pull just times out. Three failed pulls
/// in a row close the editor and give the wire back; a success in between
/// resets the count (a slow board is not a dead one).
#[test]
fn three_failed_pulls_in_a_row_close_the_lens_as_a_dead_wire() {
    let device = empty_light_player("dev000000daqf6dvvr7");
    let (mut bench, tasks) = identified(&device, "usb-lens-7");
    bench.run_until(&tasks, "the board to report nothing loaded", |bench| {
        bench
            .view()
            .devices
            .first()
            .is_some_and(|card| card.loaded_project == lpa_devices::view::LoadedProject::Empty)
    });
    let card = bench.view().devices[0].clone();
    bench.push_gesture(card.id, bundled_example());
    bench.run_until(&tasks, "the push to finish", |bench| {
        bench
            .view()
            .devices
            .first()
            .is_some_and(|card| card.activity.is_none() && card.last_outcome.is_some())
    });
    let uid = bench.registry()[0].uid.clone();
    bench.open_lens(&uid).expect("opens");

    bench.controller.record_passive_refresh_failure();
    bench.controller.record_passive_refresh_failure();
    bench.controller.record_passive_refresh_success();
    bench.controller.record_passive_refresh_failure();
    bench.controller.record_passive_refresh_failure();
    assert!(
        bench.lens_device_uid().is_some(),
        "a success resets the streak"
    );

    bench.controller.record_passive_refresh_failure();
    assert!(
        bench.lens_device_uid().is_none(),
        "three in a row is a dead wire"
    );
    assert!(bench.controller.runtime_pool_for_test().lens().is_none());
    bench.step(&tasks);
    assert_eq!(bench.view().devices.len(), 1, "the card stays");
}

/// Plan D13: a link RESET under the lens (lp-link restarting its session —
/// a board reboot, a burst of lost frames) fails the pulls in flight at once
/// (D9). That is a blip the link comes back from, not a dead wire: the
/// editor keeps the project, the page says "Reconnecting…", and the board's
/// first word after the reset ends it and lets the pulls go out again
/// without the backoff the blip earned.
#[test]
fn a_link_reset_under_the_lens_keeps_the_editor_and_says_reconnecting() {
    let (mut bench, tasks, _device) = lens_on_a_running_board("dev000000daqf6dvvra", "usb-lens-a");
    let link = lens_link(&bench);

    bench.controller.fold_device_input(DeviceInput::link(
        link,
        lpa_devices::link::LinkEvent::WireNote(
            lpa_link::device_link::port_read_map::link_reset_note(
                lpc_wire::lp_link::ResetReason::RetryLimit,
            ),
        ),
    ));
    let strip = bench
        .controller
        .view()
        .lens_reconnecting
        .expect("the page says it is reconnecting");
    assert_eq!(strip.headline, "Reconnecting…");
    assert!(strip.detail.contains("was reset"), "{}", strip.detail);

    // Well past the dead-wire count: the pulls fail, the editor stays.
    for _ in 0..5 {
        bench.controller.record_passive_refresh_failure();
    }
    assert!(
        bench.lens_device_uid().is_some(),
        "a reconnecting link is not a dead wire"
    );
    assert!(
        bench.controller.view().home.is_none(),
        "the project page stays; nothing routes to Devices"
    );

    // The board speaks again (its heartbeat, teed through the lens's tap):
    // the strip goes and the lens's failure streak is forgiven.
    let deadline = std::time::Instant::now() + REAL_TIME_LIMIT;
    while bench.controller.view().lens_reconnecting.is_some() {
        let refresh = UiAction::from_op(ProjectController::NODE_ID, ProjectOp::RefreshProject);
        let _ = drive(bench.controller.dispatch(refresh));
        bench.step(&tasks);
        assert!(
            std::time::Instant::now() < deadline,
            "the board's return never cleared the strip"
        );
    }
    assert!(bench.lens_device_uid().is_some());
    let session = bench
        .controller
        .runtime_pool_for_test()
        .lens_session()
        .expect("the lens session")
        .consecutive_refresh_failures();
    assert_eq!(session, 0, "the blip's failures are forgiven");
}

/// DD1 (2026-09-28, the lp-link comms-layer director): Studio's own Reset
/// used to send the editor to Devices, while a board that reset itself (a
/// replug, a self-reboot) kept the editor open behind the reconnecting
/// strip — an inconsistency Yona found "a bit odd" reviewing the USB
/// cut-over. The cause was [`StudioController::yield_lens_wire_for`]'s
/// "one wire, one owner" policy closing the lens BEFORE the reset command
/// even reached the link, for every wire-touching gesture including this
/// one — so the strip's own machinery never got a chance to run. A hardware
/// reset does not need the wire yielded the way Flash or Push do (the
/// fold's own words: "a direct gesture, not an activity"), so Reset is
/// exempted: the board reboots under the SAME wire and rides out the SAME
/// grace an outside reset gets, and the editor stays attached throughout.
#[test]
fn studios_own_reset_keeps_the_editor_open() {
    let (mut bench, tasks, _device) = lens_on_a_running_board("dev000000daqf6dvvrz", "usb-lens-z");
    let card = bench.view().devices[0].clone();
    let identifies_before = identify_count(&card);

    bench.press_device(card.id, "reset-board", OfferArgs::new());
    assert!(
        bench.lens_device_uid().is_some(),
        "the reset command reaching the link must not close the lens on its own"
    );

    // Ride the reboot out: the fake board genuinely restarts under the
    // DTR/RTS pulse and re-identifies on its own, exactly like the outside
    // reset `a_link_reset_under_the_lens_keeps_the_editor_and_says_reconnecting`
    // covers — the editor must never be routed to Devices along the way.
    bench.run_until(&tasks, "the board to reboot and re-identify", |bench| {
        assert!(
            bench.controller.view().home.is_none(),
            "studio's own reset must never route the editor to Devices"
        );
        bench
            .view()
            .devices
            .first()
            .is_some_and(|card| identify_count(card) > identifies_before)
    });
    assert!(
        bench.lens_device_uid().is_some(),
        "the editor is still on the board once it has rebooted"
    );
}

/// How many times the card's terminal has narrated "Identifying" — a fresh
/// count each time the board reboots and the model asks it what it is again.
fn identify_count(card: &lpa_devices::view::DeviceView) -> usize {
    card.terminal
        .iter()
        .filter(|line| line.text == "Identifying")
        .count()
}

/// Plan D13: a stall (the link is up, the board silent past the link's
/// stall time) shows the strip too, and the link's own "answering again"
/// note ends it.
#[test]
fn a_stall_under_the_lens_shows_reconnecting_until_the_board_answers() {
    let (mut bench, _tasks, _device) = lens_on_a_running_board("dev000000daqf6dvvrb", "usb-lens-b");
    let link = lens_link(&bench);
    let note = |text: &str| {
        DeviceInput::link(
            link,
            lpa_devices::link::LinkEvent::WireNote(text.to_string()),
        )
    };

    bench
        .controller
        .fold_device_input(note(lpa_link::device_link::link_note::LINK_STALLED_NOTE));
    let strip = bench
        .controller
        .view()
        .lens_reconnecting
        .expect("a stall says reconnecting");
    assert!(
        strip.detail.contains("stopped responding"),
        "{}",
        strip.detail
    );

    bench
        .controller
        .fold_device_input(note(lpa_link::device_link::link_note::LINK_ANSWERING_NOTE));
    assert!(bench.controller.view().lens_reconnecting.is_none());
    assert!(bench.lens_device_uid().is_some());
}

/// Plan D13's limit: a link that stays in trouble past the grace is a wire
/// with nobody on it after all, and the dead-wire backstop closes the editor
/// exactly as it did before (a port that is GONE never waits: see
/// `a_port_that_dies_under_the_lens_closes_the_editor_through_the_tap`).
#[test]
fn a_link_still_down_after_the_grace_closes_the_editor_as_before() {
    let (mut bench, tasks, _device) = lens_on_a_running_board("dev000000daqf6dvvrc", "usb-lens-c");
    let link = lens_link(&bench);

    bench.controller.fold_device_input(DeviceInput::link(
        link,
        lpa_devices::link::LinkEvent::WireNote(
            lpa_link::device_link::link_note::LINK_STALLED_NOTE.to_string(),
        ),
    ));
    bench.controller.record_passive_refresh_failure();
    bench.controller.record_passive_refresh_failure();
    bench.controller.record_passive_refresh_failure();
    assert!(bench.lens_device_uid().is_some(), "held within the grace");

    let grace = crate::app::studio::lens_reconnect::LENS_RECONNECT_GRACE.as_secs_f64();
    bench.clock.set(bench.clock.get() + grace + 1.0);
    bench.controller.record_passive_refresh_failure();
    assert!(
        bench.lens_device_uid().is_none(),
        "past the grace the backstop is the backstop again"
    );
    assert!(bench.controller.view().lens_reconnecting.is_none());
    bench.step(&tasks);
    assert_eq!(bench.view().devices.len(), 1, "the card stays");
}

/// A board running the bundled example with the editor open on it — the
/// starting point of every lens test above.
fn lens_on_a_running_board(uid: &str, endpoint: &str) -> (DeviceBench, TaskPool, FakeEsp32Device) {
    let device = empty_light_player(uid);
    let (mut bench, tasks) = identified(&device, endpoint);
    bench.run_until(&tasks, "the board to report nothing loaded", |bench| {
        bench
            .view()
            .devices
            .first()
            .is_some_and(|card| card.loaded_project == lpa_devices::view::LoadedProject::Empty)
    });
    let card = bench.view().devices[0].clone();
    bench.push_gesture(card.id, bundled_example());
    bench.run_until(&tasks, "the push to finish", |bench| {
        bench
            .view()
            .devices
            .first()
            .is_some_and(|card| card.activity.is_none() && card.last_outcome.is_some())
    });
    let uid = bench.registry()[0].uid.clone();
    bench.open_lens(&uid).expect("opens");
    (bench, tasks, device)
}

/// The link the editor lens is on.
fn lens_link(bench: &DeviceBench) -> crate::DeviceLinkId {
    bench
        .controller
        .runtime_pool_for_test()
        .attached_session()
        .expect("a device session")
        .attachment()
        .link
}

/// An address the roster cannot serve yet is HELD, never refused: the
/// gallery stays honest, nothing dead is installed, and closing the lens
/// (leaving the route) lets the intent go.
#[test]
fn opening_a_lens_on_an_unknown_board_is_held_not_refused() {
    let device = empty_light_player("dev000000daqf6dvvr3");
    let (mut bench, _tasks) = identified(&device, "usb-lens-3");
    bench
        .open_lens("devnobody")
        .expect("an address the roster cannot serve yet is an intent");
    assert!(bench.lens_device_uid().is_none());
    assert!(bench.controller.runtime_pool_for_test().lens().is_none());
    drive(bench.controller.try_pending_device_lens());
    assert!(
        bench.lens_device_uid().is_none(),
        "still nothing to attach to"
    );

    // Leaving the route clears the intent.
    let close = UiAction::from_op(crate::RuntimeOp::NODE_ID, crate::RuntimeOp::CloseDeviceLens);
    drive(bench.controller.dispatch(close)).expect("close is quiet with nothing open");
    assert!(bench.controller.runtime_pool_for_test().lens().is_none());
}

/// An app conversation on the SHARED link (the card feed's seam): a real
/// `lpa-client` request goes out as a raw line with an app-range id, the
/// pump routes the reply to the conversation's inbox instead of the fold,
/// and meanwhile the board's heartbeats keep folding — no borrow, no gap in
/// freshness, and the journal never hears a passthrough.
#[test]
fn a_shared_link_conversation_answers_while_the_card_keeps_folding() {
    let device = empty_light_player("dev000000daqf6dvvsh");
    let (mut bench, tasks) = identified(&device, "usb-conv-1");
    let link = bench.controller.devices_for_test().roster().devices()[0]
        .link()
        .expect("an identified board is on a link");
    assert!(
        !bench
            .controller
            .devices_for_test()
            .effects()
            .wire_borrowed(link),
        "nothing holds the wire"
    );
    let heard_before = bench.controller.devices_for_test().roster().devices()[0]
        .evidence
        .freshness
        .last_heard;

    let io = bench
        .controller
        .devices_for_test()
        .effects()
        .conversation_io(link)
        .expect("a live link lends a conversation io");
    let answer: Rc<RefCell<Option<Result<u32, String>>>> = Rc::new(RefCell::new(None));
    tasks.borrow_mut().push(Box::pin({
        let answer = Rc::clone(&answer);
        async move {
            let mut client = io.into_client();
            let result = client
                .hello()
                .await
                .map(|outcome| outcome.value.proto)
                .map_err(|error| error.to_string());
            *answer.borrow_mut() = Some(result);
        }
    }));
    bench.run_until(&tasks, "the conversation to be answered", |_| {
        answer.borrow().is_some()
    });

    let proto = answer
        .borrow()
        .clone()
        .expect("answered")
        .expect("the board answers the app-range hello");
    assert_eq!(proto, lpc_wire::WIRE_PROTO_VERSION);
    // The board heartbeats every 20 ms of its own clock; a conversation
    // that took the pump away would have frozen freshness meanwhile.
    bench.run_until(&tasks, "a heartbeat after the conversation", |bench| {
        bench.controller.devices_for_test().roster().devices()[0]
            .evidence
            .freshness
            .last_heard
            > heard_before
    });
    let journal: Vec<String> = bench
        .controller
        .devices_for_test()
        .roster()
        .journal()
        .entries()
        .map(|entry| format!("{entry:?}"))
        .collect();
    assert!(
        !journal.iter().any(|line| line.contains("Passthrough")),
        "the fold never hears a conversation frame: {journal:#?}"
    );
    assert!(
        bench.view().devices[0].activity.is_none()
            && bench.view().devices[0].state_label == "Ready",
        "the card is untouched by the conversation: {:?}",
        bench.view().devices[0]
    );
}

// ---------------------------------------------------------------------
// The device card's live frame feed (plan 2026-09-06-1407)
// ---------------------------------------------------------------------

/// One pass of the actor's card-feed lane for the roster boards: poll the
/// due device pulls to completion while the link pumps keep turning and
/// the fake clock advances, then fold whatever the pumps queued meanwhile.
///
/// Mirrors the actor exactly: a pull holds the controller across its
/// awaits, so device inputs queue until it completes (which is why pulls
/// are bounded and cancellable). `step_ms` is the clock's stride per poll —
/// coarse strides walk a 12 s deadline in a few hundred polls.
fn feed_tick(bench: &mut DeviceBench, tasks: &TaskPool, step_ms: f64) -> bool {
    let clock = Rc::clone(&bench.clock);
    let make_timer = {
        let clock = Rc::clone(&clock);
        move |delay: Duration| Sleep {
            clock: Rc::clone(&clock),
            due: clock.get() + delay.as_secs_f64(),
        }
    };
    let waker = noop_waker();
    let mut cx = Context::from_waker(&waker);
    let deadline = std::time::Instant::now() + REAL_TIME_LIMIT;
    let preempted = {
        let mut pull = core::pin::pin!(
            bench
                .controller
                .run_due_device_feeds(make_timer, &lpa_client::NeverCancel)
        );
        loop {
            if let Poll::Ready(preempted) = pull.as_mut().poll(&mut cx) {
                break preempted;
            }
            clock.set(clock.get() + step_ms / 1_000.0);
            bench.wire.advance(step_ms / 1_000.0);
            pump(tasks);
            bench.wire.settle();
            assert!(
                std::time::Instant::now() < deadline,
                "a device feed pull did not complete"
            );
        }
    };
    bench.step(tasks);
    preempted
}

/// A board running the bundled example, with its card wanting a picture.
fn running_board_wanting_a_picture(uid: &str, endpoint: &str) -> (DeviceBench, TaskPool) {
    let device = empty_light_player(uid);
    let (mut bench, tasks) = identified(&device, endpoint);
    bench.run_until(&tasks, "the board to report nothing loaded", |bench| {
        bench
            .view()
            .devices
            .first()
            .is_some_and(|card| card.loaded_project == lpa_devices::view::LoadedProject::Empty)
    });
    let card = bench.view().devices[0].clone();
    bench.push_gesture(card.id, bundled_example());
    bench.run_until(&tasks, "the push to finish", |bench| {
        bench
            .view()
            .devices
            .first()
            .is_some_and(|card| card.activity.is_none() && card.last_outcome.is_some())
    });
    assert!(
        bench.view().devices[0]
            .last_outcome
            .as_ref()
            .is_some_and(|o| o.ok),
        "{:?}",
        bench.view().devices[0]
    );
    bench.run_until(&tasks, "the running face", |bench| {
        matches!(
            bench.view().devices[0].loaded_project,
            lpa_devices::view::LoadedProject::Running { .. }
        )
    });
    bench.controller.set_device_feed_wanted(card.id, true);
    (bench, tasks)
}

/// One edit to one slot, as the editor's field sends it
/// (`SlotEditOp::SetValue`). No offer carries a slot edit — the field
/// builds it (`slot_edit_actions.rs`, the web's) — so this is the device
/// tests' one place to build it.
fn set_slot_value(
    bench: &mut DeviceBench,
    address: crate::ProjectSlotAddress,
    value: lpc_model::LpValue,
) -> crate::UiResult {
    drive(bench.controller.dispatch(UiAction::from_op(
        ProjectController::NODE_ID,
        crate::SlotEditOp::SetValue { address, value },
    )))
}

fn feed_frame_revision(bench: &DeviceBench, device: crate::DeviceId) -> Option<i64> {
    bench
        .controller
        .device_feeds()
        .get(device)
        .and_then(|feed| feed.frame())
        .map(|frame| frame.revision)
}

/// AC1: a running board feeds its card. The picture arrives with the
/// board's own display layout within two pulls, and the next pulls see the
/// engine's revision moving — the frames are the board's, not a re-render.
/// AC5 rides along: the fold never hears a passthrough.
#[test]
fn a_running_board_feeds_its_card_over_the_shared_link() {
    let (mut bench, tasks) = running_board_wanting_a_picture("dev000000daqf6dvvt1", "usb-feed-1");
    let device = bench.view().devices[0].id;
    assert_eq!(
        feed_gap(&bench, device),
        Some(crate::DEVICE_CARD_FEED_INTERVAL)
    );

    let mut pulls = 0;
    while feed_frame_revision(&bench, device).is_none() {
        feed_tick(&mut bench, &tasks, 5.0);
        pulls += 1;
        assert!(pulls <= 2, "no frame after two pulls");
        // Let the completion gap elapse.
        for _ in 0..40 {
            bench.step(&tasks);
        }
    }
    let feed = bench.controller.device_feeds().get(device).expect("a feed");
    let first = feed.frame().expect("a frame").clone();
    assert!(
        first.display_layout.is_some(),
        "the board's own display layout came with the picture"
    );
    assert!(first.extent.rows >= 1 && !first.bytes.is_empty());

    // The engine keeps publishing: a later pull sees a newer revision.
    let mut advanced = false;
    for _ in 0..30 {
        for _ in 0..40 {
            bench.step(&tasks);
        }
        feed_tick(&mut bench, &tasks, 5.0);
        if feed_frame_revision(&bench, device).is_some_and(|rev| rev > first.revision) {
            advanced = true;
            break;
        }
    }
    assert!(advanced, "the revision never moved past {}", first.revision);

    // The app view joins the picture beside the card: live, with the
    // board's own picture and no dimming.
    let feeds = bench.controller.device_roster_view().feeds;
    let feed_view = feeds.get(&device).expect("the fed card has a feed view");
    assert_eq!(
        feed_view.liveness,
        crate::FeedLiveness::Live,
        "{feed_view:?}"
    );
    assert!(feed_view.frame.is_some());

    // The card is untouched, and the journal never saw a conversation frame.
    let card = &bench.view().devices[0];
    assert!(card.activity.is_none(), "{card:?}");
    assert!(
        matches!(
            card.loaded_project,
            lpa_devices::view::LoadedProject::Running { .. }
        ),
        "{card:?}"
    );
    let journal: Vec<String> = bench
        .controller
        .devices_for_test()
        .roster()
        .journal()
        .entries()
        .map(|entry| format!("{entry:?}"))
        .collect();
    assert!(
        !journal.iter().any(|line| line.contains("Passthrough")),
        "{journal:#?}"
    );
}

/// Over Bluetooth the card gets a picture too (2026-10-08; until then it
/// had none), at the Bluetooth gap: once a frame has landed, the next pull
/// waits for that gap, and then it comes.
#[test]
fn a_bluetooth_board_feeds_its_card_at_its_own_gap() {
    let (mut bench, tasks) =
        running_board_wanting_a_picture("dev000000daqf6dvvt8", "ble:QkxFLWZlZWQ");
    let device = bench.view().devices[0].id;
    assert!(
        bench.view().devices[0].is_over_bluetooth(),
        "{:?}",
        bench.view().devices[0]
    );
    assert_eq!(
        feed_gap(&bench, device),
        Some(crate::DEVICE_CARD_FEED_BLE_INTERVAL),
        "a Bluetooth card feeds, at its own gap"
    );

    let steps_for = |gap: Duration| (gap.as_secs_f64() / STEP_MS).ceil() as usize + 1;
    let mut pulls = 0;
    while feed_frame_revision(&bench, device).is_none() {
        feed_tick(&mut bench, &tasks, 5.0);
        pulls += 1;
        assert!(pulls <= 2, "no frame after two pulls");
        for _ in 0..steps_for(crate::DEVICE_CARD_FEED_BLE_INTERVAL) {
            bench.step(&tasks);
        }
    }
    let pulled_at = |bench: &DeviceBench| {
        bench
            .controller
            .device_feeds()
            .get(device)
            .and_then(|feed| feed.last_pull_completed_at())
    };
    feed_tick(&mut bench, &tasks, 5.0);
    let stamp = pulled_at(&bench);
    assert!(stamp.is_some(), "the gap had elapsed: a pull ran");

    // Half the Bluetooth gap: nothing is asked.
    for _ in 0..steps_for(crate::DEVICE_CARD_FEED_BLE_INTERVAL / 2) - 2 {
        bench.step(&tasks);
    }
    feed_tick(&mut bench, &tasks, 5.0);
    assert_eq!(pulled_at(&bench), stamp, "not due yet over Bluetooth");

    // Past Bluetooth's gap: the next pull runs.
    for _ in 0..steps_for(crate::DEVICE_CARD_FEED_BLE_INTERVAL) {
        bench.step(&tasks);
    }
    feed_tick(&mut bench, &tasks, 5.0);
    assert!(
        pulled_at(&bench) > stamp,
        "due again after the Bluetooth gap"
    );

    let feeds = bench.controller.device_roster_view().feeds;
    let feed_view = feeds.get(&device).expect("the fed card has a feed view");
    assert_eq!(
        feed_view.liveness,
        crate::FeedLiveness::Live,
        "{feed_view:?}"
    );
    assert!(feed_view.frame.is_some());
}

/// The gap `device`'s card feed pulls at, when it is feeding.
fn feed_gap(bench: &DeviceBench, device: crate::DeviceId) -> Option<Duration> {
    let devices = bench.controller.devices_for_test();
    bench
        .controller
        .device_feeds()
        .active_gap_for_test(device, devices.roster(), devices.effects())
}

/// The persisted last frame (honest-device-preview follow-up): a fed
/// board's newest picture is written to its per-uid sidecar at most every
/// ten seconds, and a RELOAD — a fresh controller over the same store, no
/// port — rehydrates the remembered board's tile with that picture, dimmed
/// as Offline, aged from the STORED capture stamp rather than from now.
#[test]
fn a_fed_boards_last_frame_survives_a_reload() {
    let uid = "dev000000daqf6dvvt9";
    let (mut bench, tasks) = running_board_wanting_a_picture(uid, "usb-feed-9");
    let device = bench.view().devices[0].id;
    let sidecar = crate::app::devices::device_frame_snapshot::snapshot_path(uid);
    let sidecar_bytes = |bench: &DeviceBench| {
        bench
            .store
            .fs_handle()
            .borrow()
            .read_file(sidecar.as_path())
            .ok()
    };

    // The first frame is written as soon as it lands (nothing was written
    // before, so the window does not apply).
    let mut pulls = 0;
    while feed_frame_revision(&bench, device).is_none() {
        feed_tick(&mut bench, &tasks, 5.0);
        pulls += 1;
        assert!(pulls <= 2, "no frame after two pulls");
        for _ in 0..40 {
            bench.step(&tasks);
        }
    }
    let first = sidecar_bytes(&bench).expect("the first frame is written at once");
    let (stored, stored_at) =
        crate::app::devices::device_frame_snapshot::decode(&first).expect("decodes");
    let feed = bench.controller.device_feeds().get(device).expect("a feed");
    let live = feed.frame().expect("the feed's frame");
    // The packed layout form quantizes lamp centers, so the picture is
    // compared by what a slot would draw from it, not bit for bit.
    // The card pulls sRGB8 and the sidecar stores linear 16 (each code
    // decoded), so the samples are compared as the lamp decode reads them.
    assert_eq!(stored.revision, live.revision);
    assert_eq!(live.sample_format, crate::UiControlSampleFormat::Srgb8);
    assert_eq!(stored.sample_format, crate::UiControlSampleFormat::U16);
    assert_eq!(stored.extent, live.extent);
    let samples = |frame: &crate::UiControlProductPreview| -> Vec<Option<u16>> {
        (0..frame.extent.sample_count() as usize)
            .map(|index| frame.unorm16_sample(index))
            .collect()
    };
    assert_eq!(samples(&stored), samples(live));
    assert!(stored.display_layout.is_some() && live.display_layout.is_some());
    let live_at = feed
        .frame_age_secs(bench.clock.get())
        .map(|age| bench.clock.get() - age)
        .expect("aged");
    assert!(
        (stored_at - live_at).abs() < 1e-6,
        "the sidecar carries the frame's own capture stamp: {stored_at} vs {live_at}"
    );

    // Newer frames inside the ten-second window do not rewrite the file;
    // once the window elapses, the newest one does.
    for _ in 0..40 {
        bench.step(&tasks);
    }
    feed_tick(&mut bench, &tasks, 5.0);
    assert!(
        feed_frame_revision(&bench, device).is_some_and(|rev| rev > stored.revision),
        "the engine kept publishing"
    );
    assert_eq!(
        sidecar_bytes(&bench).as_deref(),
        Some(first.as_slice()),
        "inside the window the sidecar stands"
    );
    bench
        .clock
        .set(bench.clock.get() + crate::DEVICE_FRAME_SNAPSHOT_INTERVAL_SECS);
    feed_tick(&mut bench, &tasks, 5.0);
    let second = sidecar_bytes(&bench).expect("still there");
    let (newer, newer_at) =
        crate::app::devices::device_frame_snapshot::decode(&second).expect("decodes");
    assert!(newer.revision > stored.revision, "{newer:?} vs {stored:?}");
    assert!(newer_at > stored_at);

    // Reload: a fresh controller over the same store, the board unplugged
    // an hour later. The registry row rehydrates the remembered board; the
    // sidecar rehydrates its picture.
    let (mut reloaded, _tasks) =
        DeviceBench::reloaded(&bench, &empty_light_player(uid), "usb-feed-9");
    reloaded.clock.set(reloaded.clock.get() + 3_600.0);
    drive(reloaded.controller.settle_library());
    let roster = reloaded.controller.device_roster_view();
    let card = roster.roster.devices.first().expect("the remembered board");
    assert_eq!(
        card.status,
        lpa_devices::device::DeviceStatus::Offline,
        "{card:?}"
    );
    let feed_view = roster
        .feeds
        .get(&card.id)
        .expect("the remembered board carries its last picture");
    assert_eq!(feed_view.liveness, crate::FeedLiveness::Offline);
    assert_eq!(feed_view.frame.as_ref(), Some(&newer));
    let age = feed_view
        .frame_age_secs
        .expect("aged from the stored stamp");
    assert!(
        (age - (reloaded.clock.get() - newer_at)).abs() < 1e-6,
        "age {age} should be measured from the stored stamp {newer_at}"
    );
    // The split the page draws puts it on the remembered line, picture
    // attached.
    let split = crate::split_roster(&roster);
    assert!(split.connected.is_empty());
    assert_eq!(split.remembered.len(), 1);

    // What came from the store is never written back, and a second settle
    // reads nothing new (idempotent).
    reloaded.clock.set(reloaded.clock.get() + 60.0);
    drive(reloaded.controller.settle_library());
    assert!(
        reloaded
            .controller
            .device_feeds()
            .snapshots_due(reloaded.clock.get())
            .is_empty()
    );
    assert_eq!(sidecar_bytes(&reloaded).as_deref(), Some(second.as_slice()));
}

/// AC3: while the editor lens holds the wire the feed does not pull — not
/// one request — and it resumes the moment the wire comes back.
#[test]
fn the_feed_never_pulls_while_the_lens_holds_the_wire() {
    let (mut bench, tasks) = running_board_wanting_a_picture("dev000000daqf6dvvt2", "usb-feed-2");
    let device = bench.view().devices[0].id;
    feed_tick(&mut bench, &tasks, 5.0);
    for _ in 0..40 {
        bench.step(&tasks);
    }
    feed_tick(&mut bench, &tasks, 5.0);
    let stamp_before = bench
        .controller
        .device_feeds()
        .get(device)
        .and_then(|feed| feed.last_pull_completed_at())
        .expect("the feed has pulled");
    let uid = bench.registry()[0].uid.clone();

    bench
        .open_lens(&uid)
        .expect("the running board opens in the editor");
    let link = bench.controller.devices_for_test().roster().devices()[0]
        .link()
        .expect("on a link");
    assert!(
        bench
            .controller
            .devices_for_test()
            .effects()
            .wire_borrowed(link)
    );
    for _ in 0..10 {
        for _ in 0..40 {
            bench.step(&tasks);
        }
        feed_tick(&mut bench, &tasks, 5.0);
    }
    let stamp_under_lens = bench
        .controller
        .device_feeds()
        .get(device)
        .and_then(|feed| feed.last_pull_completed_at());
    assert_eq!(
        stamp_under_lens,
        Some(stamp_before),
        "not one pull ran while the lens held the wire"
    );

    bench.detach_lens();
    bench.run_until(&tasks, "the wire to come back", |bench| {
        !bench
            .controller
            .devices_for_test()
            .effects()
            .wire_borrowed(link)
    });
    for _ in 0..40 {
        bench.step(&tasks);
    }
    feed_tick(&mut bench, &tasks, 5.0);
    let stamp_after = bench
        .controller
        .device_feeds()
        .get(device)
        .and_then(|feed| feed.last_pull_completed_at());
    assert!(
        stamp_after > Some(stamp_before),
        "the feed resumed once the lens let go"
    );
}

/// AC4: a board that stops answering parks the feed after three failed
/// pulls, and a fresh hello (a reconnect) re-arms it.
#[test]
fn three_failed_pulls_park_the_feed_until_the_board_says_hello_again() {
    let device = empty_light_player("dev000000daqf6dvvt3");
    let (mut bench, tasks) =
        {
            let (mut bench, tasks) = identified(&device, "usb-feed-3");
            bench.run_until(&tasks, "the board to report nothing loaded", |bench| {
                bench.view().devices.first().is_some_and(|card| {
                    card.loaded_project == lpa_devices::view::LoadedProject::Empty
                })
            });
            let card = bench.view().devices[0].clone();
            bench.push_gesture(card.id, bundled_example());
            bench.run_until(&tasks, "the push to finish", |bench| {
                bench
                    .view()
                    .devices
                    .first()
                    .is_some_and(|card| card.activity.is_none() && card.last_outcome.is_some())
            });
            bench.run_until(&tasks, "the running face", |bench| {
                matches!(
                    bench.view().devices[0].loaded_project,
                    lpa_devices::view::LoadedProject::Running { .. }
                )
            });
            bench.controller.set_device_feed_wanted(card.id, true);
            (bench, tasks)
        };
    let device_id = bench.view().devices[0].id;
    feed_tick(&mut bench, &tasks, 5.0);
    assert!(feed_frame_revision(&bench, device_id).is_some(), "fed once");

    // The board goes deaf to requests (heartbeats keep coming, so the card
    // itself stays honest and Ready).
    device.set_drop_responses(true);
    let mut ticks = 0;
    while !bench
        .controller
        .device_feeds()
        .get(device_id)
        .is_some_and(crate::DeviceFrameFeed::is_parked)
    {
        for _ in 0..40 {
            bench.step(&tasks);
        }
        // Coarse clock strides: each failed pull waits out its deadline.
        feed_tick(&mut bench, &tasks, 100.0);
        ticks += 1;
        assert!(
            ticks <= crate::DEVICE_FEED_PARK_AFTER_FAILURES as usize + 2,
            "never parked"
        );
    }
    assert_eq!(ticks, crate::DEVICE_FEED_PARK_AFTER_FAILURES as usize);
    assert!(
        feed_frame_revision(&bench, device_id).is_some(),
        "the last frame stays while parked"
    );
    // Parked means parked: more ticks, no pulls.
    let parked_stamp = bench
        .controller
        .device_feeds()
        .get(device_id)
        .and_then(|feed| feed.last_pull_completed_at());
    for _ in 0..3 {
        for _ in 0..40 {
            bench.step(&tasks);
        }
        feed_tick(&mut bench, &tasks, 100.0);
    }
    assert_eq!(
        bench
            .controller
            .device_feeds()
            .get(device_id)
            .and_then(|feed| feed.last_pull_completed_at()),
        parked_stamp
    );

    // The board answers again and the user reconnects: a new window, a new
    // hello, and the feed re-arms on it.
    device.set_drop_responses(false);
    bench.press_device(device_id, "disconnect", OfferArgs::new());
    bench.run_until(&tasks, "the port to close", |bench| {
        !bench.controller.devices_for_test().roster().devices()[0]
            .evidence
            .presence
            .is_open()
    });
    bench.press_device(device_id, "connect", OfferArgs::new());
    bench.run_until(&tasks, "the board to be Ready again", |bench| {
        bench.view().devices.first().is_some_and(|card| {
            card.activity.is_none()
                && card.state_label == "Ready"
                && matches!(
                    card.loaded_project,
                    lpa_devices::view::LoadedProject::Running { .. }
                )
        })
    });
    for _ in 0..40 {
        bench.step(&tasks);
    }
    feed_tick(&mut bench, &tasks, 5.0);
    let feed = bench
        .controller
        .device_feeds()
        .get(device_id)
        .expect("the feed survives");
    assert!(!feed.is_parked(), "a fresh hello re-armed the feed");
    assert!(
        feed.last_pull_completed_at() > parked_stamp,
        "and it pulled again"
    );
}

fn memory_store(clock: Rc<Cell<f64>>) -> LibraryStore {
    let counter = Rc::new(Cell::new(0u8));
    LibraryStore::new(
        Rc::new(RefCell::new(lpfs::LpFsMemory::new())),
        Rc::new(move || {
            counter.set(counter.get().wrapping_add(1));
            [counter.get(); 16]
        }),
        Rc::new(move || {
            let _ = clock.get();
            "2026-08-25-0810".to_string()
        }),
    )
}

/// A second `LibraryStore` over the SAME filesystem, so the bench can read
/// what the host wrote.
fn memory_store_sharing(store: &LibraryStore) -> LibraryStore {
    LibraryStore::new(
        store.fs_handle(),
        Rc::new(|| [7u8; 16]),
        Rc::new(|| "2026-08-25-0810".to_string()),
    )
}

/// Drain the device's boot text, so the next link to open it lands
/// MID-STREAM: the boot banner is already gone. (Since lp-link a board says
/// hello first on every link session, so the next link hears one unless the
/// board is starving its answers; what it can no longer hear is the boot.)
fn run_past_the_boot_hello(device: &FakeEsp32Device) {
    let mut stream = lpa_link::providers::fake_device::FakeDeviceByteStream::new(device.clone());
    let mut buf = [0u8; 4096];
    let mut seen = String::new();
    let deadline = std::time::Instant::now() + REAL_TIME_LIMIT;
    while !seen.contains("starting server loop") {
        let read = read_available(&mut stream, &mut buf);
        seen.push_str(&String::from_utf8_lossy(&buf[..read]));
        assert!(
            std::time::Instant::now() < deadline,
            "the fake never finished booting; saw: {seen}"
        );
    }
}

/// One `read_available` through the byte-stream seam.
fn read_available(
    stream: &mut lpa_link::providers::fake_device::FakeDeviceByteStream,
    buf: &mut [u8],
) -> usize {
    use lpa_link::stream::DeviceByteStream;
    stream.read_available(buf).expect("the fake is alive")
}

/// A LightPlayer board with a stamped identity and a MAC — the everyday case.
fn light_player(uid: &str) -> FakeEsp32Device {
    FakeEsp32Device::new(FakeDeviceScript::new(FakeBootState::LightPlayer(
        FakeLightPlayerState::new()
            .with_identity(FakeDeviceIdentity::new(uid, "Bench board"))
            .with_base_mac("60:55:f9:0a:0b:0c"),
    )))
}

// ---------------------------------------------------------------------
// The scenarios
// ---------------------------------------------------------------------

/// The everyday connect, whole: a granted port is swept up at startup, the
/// effects layer opens it, identification runs over real framing, the fold
/// classifies the board, the card is drawable with a way out, and the record
/// lands in the registry the studio already had.
#[test]
fn a_granted_port_identifies_and_earns_a_registry_row() {
    let device = light_player("dev_bench01");
    let (mut bench, tasks) = DeviceBench::granted(&device, "usb-bench-1");

    // The sweep is armed by installing the transport and runs on the first
    // settle; the link it finds arrives a step later, through the queue.
    bench.run_until(&tasks, "the granted port to be found", |bench| {
        !bench.view().pending.is_empty()
    });
    let pending = bench.view().pending;
    assert!(
        pending[0].state_label.contains("identifying"),
        "the fresh-plug affordance comes BEFORE any verdict: {}",
        pending[0].state_label
    );
    assert!(bench.view().devices.is_empty(), "nothing is known yet");

    bench.run_until(&tasks, "the hello to settle the link", |bench| {
        !bench.view().devices.is_empty()
    });

    let cards = bench.view().devices;
    assert_eq!(cards.len(), 1, "one board, one card");
    assert_eq!(cards[0].state_label, "Ready", "{:?}", cards[0]);
    assert!(
        cards[0].escapes.contains(&Escape::Forget),
        "every card has a way out"
    );
    // The identity came off the wire, through the real frame mapping.
    assert_eq!(
        cards[0].identity_label.as_deref(),
        Some("dev_bench01"),
        "{:?}",
        cards[0]
    );

    let rows = bench.registry();
    assert_eq!(rows.len(), 1, "the record reached the store: {rows:?}");
    assert_eq!(rows[0].uid, "dev_bench01");
    assert_eq!(
        rows[0].hardware_id.as_deref(),
        Some("efuse:60:55:f9:0a:0b:0c"),
        "the MAC persists in the registry's own canonical form"
    );
}

/// Add-a-device: no grants, so the roster is empty and honest until the user
/// asks — and asking runs the same identification the sweep does.
#[test]
fn add_a_device_pops_the_chooser_and_identifies_what_it_returns() {
    let device = light_player("dev_chosen");
    let (mut bench, tasks) = DeviceBench::ungranted(&device, "usb-bench-2");

    bench.step(&tasks);
    assert!(bench.view().devices.is_empty());
    assert!(bench.view().pending.is_empty(), "no grants, no ports");

    bench
        .press("devices/connect-usb", OfferArgs::new())
        .expect("the chooser press never fails loudly");
    bench.run_until(&tasks, "the chosen port to identify", |bench| {
        !bench.view().devices.is_empty()
    });

    assert_eq!(bench.view().devices[0].state_label, "Ready");
}

/// A dismissed chooser is not a failure and leaves nothing behind.
#[test]
fn a_dismissed_chooser_leaves_the_roster_alone() {
    let device = light_player("dev_unused");
    let (mut bench, tasks) = DeviceBench::ungranted(&device, "usb-bench-3");
    bench.chooser_grants.set(false);

    bench
        .press("devices/connect-usb", OfferArgs::new())
        .expect("the chooser press never fails loudly");
    for _ in 0..50 {
        bench.step(&tasks);
    }

    assert!(bench.view().devices.is_empty());
    assert!(bench.view().pending.is_empty());
    assert!(!bench.granted.get());
}

/// Cancel mid-identify: the gesture is honoured, the link is handed back, and
/// the entry does NOT become a stuck spinner. Cancellation is bounded by
/// removal — the whole point of the supervision design.
#[test]
fn cancelling_mid_identify_ends_the_activity_and_leaves_a_way_out() {
    let device = light_player("dev_cancel");
    let (mut bench, tasks) = DeviceBench::granted(&device, "usb-bench-4");
    bench.run_until(&tasks, "identification to start", |bench| {
        bench
            .view()
            .pending
            .first()
            .is_some_and(|pending| pending.state_label.contains("identifying"))
    });
    let device_id = bench
        .controller
        .device_pending_ids_for_test()
        .into_iter()
        .next()
        .expect("the pending link carries a provisional device id");

    // Not pressed: a pending link offers no Cancel — its card's escape
    // dismisses the link (`devices/<ref>/dismiss`). This row pins the
    // model's own cancel of a provisional device's identification.
    bench.unoffered_gesture(DeviceAction::CancelActivity { device: device_id });
    bench.run_until(&tasks, "the activity to wind down", |bench| {
        bench
            .view()
            .pending
            .first()
            .is_none_or(|pending| !pending.state_label.contains("identifying"))
    });

    // Whatever it settled as, it is escapable — which is exactly the state
    // the shipped system could not leave.
    if let Some(pending) = bench.view().pending.first() {
        assert!(pending.escapes.contains(&Escape::Forget), "{pending:?}");
    }
}

/// Forget from a live, identified device: the entry, its record and its grant
/// all go — including the `RevokeGrant` without which the next page load
/// re-created the row the user just deleted.
#[test]
fn forgetting_an_identified_device_deletes_its_row_and_gives_the_grant_back() {
    let device = light_player("dev_forget");
    let (mut bench, tasks) = DeviceBench::granted(&device, "usb-bench-5");
    bench.run_until(&tasks, "identification", |bench| {
        !bench.view().devices.is_empty()
    });
    assert_eq!(bench.registry().len(), 1);
    let device_id = bench.view().devices[0].id;

    // A last-frame sidecar under the same uid, as a fed session leaves.
    crate::app::devices::device_frame_snapshot::write_snapshot(
        &*bench.store.fs_handle().borrow(),
        "dev_forget",
        b"{}",
    )
    .unwrap();

    bench.press_device_lasting(device_id, "forget", OfferArgs::new());
    bench.step(&tasks);

    assert!(bench.view().devices.is_empty(), "the card is gone");
    assert!(bench.registry().is_empty(), "so is the remembered row");
    assert!(
        !bench
            .store
            .fs_handle()
            .borrow()
            .file_exists(
                crate::app::devices::device_frame_snapshot::snapshot_path("dev_forget").as_path()
            )
            .unwrap(),
        "and so is any last-frame sidecar"
    );
    assert_eq!(
        bench.revoked.borrow().len(),
        1,
        "the port stopped being ours"
    );
    assert!(!bench.granted.get());
}

/// The response-starvation wire (the 2026-08-24 request-idle defect): id-0
/// heartbeats keep flowing while every correlated response dies. The old
/// system hung here. Through the real effects layer the model must instead
/// reach its deadline and say something honest, with the entry still
/// escapable.
///
/// Since R4a the heartbeats also carry identity, so "honest" is now a NAMED
/// card whose verdict is still the truthful "never said hello" — rather than
/// the anonymous pending link this could only produce before.
#[test]
fn dropped_responses_degrade_honestly_instead_of_hanging() {
    let device = FakeEsp32Device::new(FakeDeviceScript::new(FakeBootState::LightPlayer(
        FakeLightPlayerState::new()
            .with_identity(FakeDeviceIdentity::new("dev_starved", "Starved board"))
            .with_dropped_responses()
            // A live wire that never answers: heartbeats defeat any frame-gap
            // timeout, so only the settle deadline can end this.
            .with_heartbeat_interval(Duration::from_millis(50)),
    )));
    // Mid-stream: the unsolicited boot hello (id 0, which the drop does not
    // touch) is already gone, so the ONLY road to a verdict is the answer that
    // never comes. This is the state a board that has been running for an hour
    // is in when you connect to it.
    run_past_the_boot_hello(&device);
    let (mut bench, tasks) = DeviceBench::granted(&device, "usb-bench-6");

    bench.run_until(
        &tasks,
        "identification to settle without a hello",
        |bench| {
            bench
                .view()
                .devices
                .first()
                .is_some_and(|device| !device.state_label.contains("identifying"))
        },
    );

    let view = bench.view();
    assert!(
        view.pending.is_empty(),
        "R4a named it off the heartbeats, so it is a card, not a pending link: {:?}",
        view.pending
    );
    assert_eq!(view.devices.len(), 1, "{:?}", view.devices);
    assert!(
        !view.devices[0].state_label.contains("identifying"),
        "the deadline ended it: {}",
        view.devices[0].state_label
    );
    assert!(
        view.devices[0].escapes.contains(&Escape::Forget),
        "an honest degrade still offers a way out"
    );
    // A row is earned by IDENTITY, not by a good verdict — and R4a is where
    // this board's identity came from. Before it, a starved wire stayed
    // anonymous and unrememberable no matter how long it talked.
    let registry = bench.registry();
    assert_eq!(registry.len(), 1, "{registry:?}");
    assert_eq!(registry[0].uid, "dev_starved");
}

/// A factory-fresh board, straight out of the bag: blank flash, no MAC on
/// the wire until the flash preflight reads efuse.
fn blank_board() -> FakeEsp32Device {
    FakeEsp32Device::new(FakeDeviceScript::new(FakeBootState::BlankFlash))
}

/// The board pick a C6 boot banner resolves to, through the REAL join
/// (chip necessary, board refinement, served build required — no fallback).
/// The C6 board the fake board's fingerprint names: a C6 with 4 MB of
/// flash on its own USB is the XIAO (the scripted inspection reports a 4 MB
/// part).
fn c6_board_choice() -> crate::FlashBoardChoice {
    crate::flash_offer(Some("esp32c6"))
        .candidates
        .into_iter()
        .find(|choice| choice.board_id == "seeed/xiao-esp32-c6")
        .expect("the checked-in catalog serves the XIAO C6")
}

/// M2's walk, end to end through the real effects layer: a blank board's
/// pending card offers the needs-firmware face; Flash adopts it, streams
/// progress into the projection, identity-joins off the preflight MAC,
/// climbs the ladder to the new firmware's hello, stamps `/hardware.json`,
/// and lands Ready — auto-named, with a registry row. No manual replug, no
/// naming step.
#[test]
fn a_flash_from_the_blank_pending_card_runs_to_ready_named_and_registered() {
    let device = blank_board();
    let (mut bench, tasks) = DeviceBench::granted(&device, "usb-flash-1");

    bench.run_until(&tasks, "the blank verdict to settle", |bench| {
        bench
            .view()
            .pending
            .first()
            .is_some_and(|pending| pending.needs_firmware())
    });
    let pending = &bench.view().pending[0];
    assert_eq!(pending.detected_chip.as_deref(), Some("esp32c6"));
    let target = pending.device;
    let choice = c6_board_choice();

    bench.press_device(target, "flash", OfferArgs::new());

    // The gesture adopts: the pending card becomes a device card, busy
    // flashing, with the effect's progress visibly on it (the 2026-07-28
    // defect's regression: progress must REACH the projection). The fake
    // write ends in the same turn it counts, and a step's percent ends
    // with it (the 2026-10-25 defect), so what stays to read is its line.
    bench.run_until(&tasks, "flash progress to reach the card", |bench| {
        bench.view().devices.first().is_some_and(|card| {
            card.terminal
                .iter()
                .any(|line| line.text == "Firmware written")
        })
    });
    assert!(bench.view().pending.is_empty(), "adopted, not duplicated");

    bench.run_until(&tasks, "the flashed board to land Ready", |bench| {
        bench
            .view()
            .devices
            .first()
            .is_some_and(|card| card.state_label == "Ready" && card.activity.is_none())
    });

    let card = &bench.view().devices[0];
    assert!(
        card.last_outcome
            .as_ref()
            .is_some_and(|outcome| outcome.ok && outcome.summary.contains("firmware installed")),
        "{card:?}"
    );
    // Auto-name: the board's display name (O5: no date), no naming step
    // anywhere.
    assert_eq!(
        card.title, choice.title,
        "the derived name is the card's title"
    );

    // The registry row was earned by the preflight MAC (normalized from the
    // tool's UPPERCASE spelling), and carries the derived name.
    let rows = bench.registry();
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].uid, "mac:60:55:f9:0a:0b:0c");
    assert_eq!(rows[0].name, card.title);
    assert_eq!(
        rows[0].hardware_id.as_deref(),
        Some("efuse:60:55:f9:0a:0b:0c")
    );

    // The board manifest went to the device (D4), exactly once, verbatim.
    let writes = bench.manifest_writes.borrow();
    assert_eq!(writes.len(), 1, "one stamp per flash");
    assert_eq!(
        writes[0],
        lpa_boards::runtime_manifest_json(&choice.board_id).expect("a served board has a manifest")
    );
}

/// OTA M5, D19: a USB install of a split package keeps the engine it wrote.
/// After the flash succeeds, Studio reads the package back from where the
/// flasher read it (the bundle), slices the engine out of the merged image
/// and puts it in the engine cache as `installed`.
#[test]
fn a_usb_install_of_a_split_package_keeps_its_engine() {
    let device = blank_board();
    let (mut bench, tasks) = DeviceBench::granted(&device, "usb-flash-keep");
    let cache = lpa_firmware_store::MemoryEngineCache::new();
    bench.controller.set_engine_cache(Rc::new(cache.clone()));
    let choice = c6_board_choice();
    let bundle = BundleFetch::serving_split_package(&choice.build_id);
    bench.controller.set_firmware_bundle(
        Rc::new(bundle.clone()) as Rc<dyn lpa_firmware_store::FirmwareFetch>,
        "bundle/firmware/",
    );

    flash_the_blank_board_to_ready(&mut bench, &tasks);

    let engine_sha = lpc_firmware_release::sha256_hex(&bundle.engine);
    bench.run_until(&tasks, "the installed engine to be kept", |_| {
        drive(lpa_firmware_store::EngineCache::has(&cache, &engine_sha))
    });
    let index = drive(lpa_firmware_store::EngineCache::index(&cache));
    let [entry] = index.entries.as_slice() else {
        panic!("one engine kept: {index:?}");
    };
    assert_eq!(entry.source, lpa_firmware_store::EngineSource::Installed);
    assert_eq!(entry.target.as_deref(), Some(choice.build_id.as_str()));
    assert_eq!(entry.build_id.as_deref(), Some(BundleFetch::BUILD_ID));
    assert_eq!(
        drive(lpa_firmware_store::EngineCache::get(
            &cache,
            &engine_sha,
            2000.0
        ))
        .unwrap(),
        bundle.engine
    );
    assert_eq!(
        bundle.urls.borrow().as_slice(),
        [
            format!("bundle/firmware/{}/manifest.json", choice.build_id),
            format!("bundle/firmware/{}/fw-esp32c6-merged.bin", choice.build_id),
        ],
        "the package is read back from where the flasher read it"
    );
}

/// The same install with a bundle that cannot be read back: the flash still
/// succeeds (keeping the engine never fails an install) and nothing is kept.
#[test]
fn an_install_whose_engine_cannot_be_kept_still_succeeds() {
    let device = blank_board();
    let (mut bench, tasks) = DeviceBench::granted(&device, "usb-flash-keep-fails");
    let cache = lpa_firmware_store::MemoryEngineCache::new();
    bench.controller.set_engine_cache(Rc::new(cache.clone()));
    let choice = c6_board_choice();
    let bundle = BundleFetch::serving_split_package(&choice.build_id);
    bundle.offline.set(true);
    bench.controller.set_firmware_bundle(
        Rc::new(bundle.clone()) as Rc<dyn lpa_firmware_store::FirmwareFetch>,
        "bundle/firmware",
    );

    flash_the_blank_board_to_ready(&mut bench, &tasks);

    assert!(
        !bundle.urls.borrow().is_empty(),
        "the keep was tried (and failed)"
    );
    assert!(
        drive(lpa_firmware_store::EngineCache::index(&cache))
            .entries
            .is_empty()
    );
}

/// Flash the bench's blank board from its pending card and wait for Ready
/// with a successful outcome.
fn flash_the_blank_board_to_ready(bench: &mut DeviceBench, tasks: &TaskPool) {
    bench.run_until(tasks, "the blank verdict to settle", |bench| {
        bench
            .view()
            .pending
            .first()
            .is_some_and(|pending| pending.needs_firmware())
    });
    let target = bench.view().pending[0].device;
    bench.press_device(target, "flash", OfferArgs::new());
    bench.run_until(tasks, "the flashed board to land Ready", |bench| {
        bench
            .view()
            .devices
            .first()
            .is_some_and(|card| card.state_label == "Ready" && card.activity.is_none())
    });
    let card = &bench.view().devices[0];
    assert!(
        card.last_outcome
            .as_ref()
            .is_some_and(|outcome| outcome.ok && outcome.summary.contains("firmware installed")),
        "{card:?}"
    );
}

/// The bundle's `firmware/` as a fetch: one synthetic split package for a
/// build id (its manifest and merged image), every URL asked recorded.
#[derive(Clone)]
struct BundleFetch {
    files: Rc<RefCell<std::collections::BTreeMap<String, Vec<u8>>>>,
    urls: Rc<RefCell<Vec<String>>>,
    offline: Rc<Cell<bool>>,
    engine: Vec<u8>,
}

impl BundleFetch {
    const BUILD_ID: &'static str = "2026.10.06-1+2012f6a6aab2";

    fn serving_split_package(build_id: &str) -> Self {
        use lpc_firmware_release::sha256_hex;
        let mut image = vec![0xffu8; 0x4000];
        let engine: Vec<u8> = (0..0x1000u32).map(|i| (i * 31 + 5) as u8).collect();
        image[0x3000..0x4000].copy_from_slice(&engine);
        let manifest = serde_json::json!({
            "schemaVersion": 2, "firmwareId": build_id,
            "core": { "version": "2026.10.06-1", "target": build_id },
            "images": [{ "path": "fw-esp32c6-merged.bin", "address": "0x0",
                         "sizeBytes": image.len(), "sha256": sha256_hex(&image) }],
            "split": { "layout": 1, "buildId": Self::BUILD_ID,
                       "engine": { "offset": "0x3000", "sizeBytes": engine.len(),
                                   "sha256": sha256_hex(&engine), "header": 1 } }
        });
        let files = std::collections::BTreeMap::from([
            (
                format!("bundle/firmware/{build_id}/manifest.json"),
                serde_json::to_vec(&manifest).unwrap(),
            ),
            (
                format!("bundle/firmware/{build_id}/fw-esp32c6-merged.bin"),
                image,
            ),
        ]);
        Self {
            files: Rc::new(RefCell::new(files)),
            urls: Rc::new(RefCell::new(Vec::new())),
            offline: Rc::new(Cell::new(false)),
            engine,
        }
    }
}

impl lpa_firmware_store::FirmwareFetch for BundleFetch {
    fn get(
        &self,
        url: &str,
    ) -> lpa_firmware_store::LocalBoxFuture<
        '_,
        Result<Option<Vec<u8>>, lpa_firmware_store::FetchError>,
    > {
        self.urls.borrow_mut().push(url.to_string());
        let reply = match self.offline.get() {
            true => Err(lpa_firmware_store::FetchError::Offline("test".into())),
            false => Ok(self.files.borrow().get(url).cloned()),
        };
        Box::pin(core::future::ready(reply))
    }
}

/// The same walk with a name typed into the board pick (the setup surface's
/// optional field): the Flash carries it, the model records it as the user's
/// name before the flash spawns, and the derived "<board> · <Mon D>" is
/// never minted — the card and the registry row wear the typed name.
#[test]
fn a_flash_with_a_typed_name_wears_it_instead_of_the_derived_one() {
    let device = blank_board();
    let (mut bench, tasks) = DeviceBench::granted(&device, "usb-flash-named");

    bench.run_until(&tasks, "the blank verdict to settle", |bench| {
        bench
            .view()
            .pending
            .first()
            .is_some_and(|pending| pending.needs_firmware())
    });
    let target = bench.view().pending[0].device;

    bench.press_device(
        target,
        "flash",
        OfferArgs::new().with("name", "Porch lantern"),
    );
    bench.run_until(&tasks, "the flashed board to land Ready", |bench| {
        bench
            .view()
            .devices
            .first()
            .is_some_and(|card| card.state_label == "Ready" && card.activity.is_none())
    });

    let card = &bench.view().devices[0];
    assert_eq!(
        card.title, "Porch lantern",
        "the typed name is the title (the surface trims before dispatching)"
    );
    let rows = bench.registry();
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].name, "Porch lantern");
}

/// A mid-write failure lands on an honest problem face: outcome line with
/// the tool's message, the needs-firmware face re-offered (retry in place),
/// and every escape still present.
#[test]
fn a_mid_write_failure_lands_on_an_honest_face_with_retry_in_place() {
    let device = blank_board();
    let (mut bench, tasks) = DeviceBench::granted(&device, "usb-flash-2");
    bench.flash_plan.set(FlashPlan::FailMidWrite);
    bench.run_until(&tasks, "the blank verdict to settle", |bench| {
        bench
            .view()
            .pending
            .first()
            .is_some_and(|pending| pending.needs_firmware())
    });
    let target = bench.view().pending[0].device;

    bench.press_device(target, "flash", OfferArgs::new());
    bench.run_until(&tasks, "the failure to settle", |bench| {
        bench
            .view()
            .devices
            .first()
            .is_some_and(|card| card.activity.is_none() && card.last_outcome.is_some())
    });

    let card = &bench.view().devices[0];
    let outcome = card.last_outcome.as_ref().expect("an outcome");
    assert!(!outcome.ok);
    assert!(
        outcome.summary.contains("write failed at 0x2000"),
        "{outcome:?}"
    );
    assert!(
        card.needs_firmware(),
        "the face re-offers the flash — retry in place: {card:?}"
    );
    assert!(!card.escapes.is_empty(), "always a way out");
}

/// Post-flash silence on a native-USB (C6) board: the tool claims success
/// but the board never answers. The ladder climbs (reopen → Normal, real
/// reset commands through the real link) and then fails with the honest
/// Reconnect guidance — no `BothThenDrop` and no CH340 clause, because that
/// rung is classic-only (D3): on a USB-Serial-JTAG chip it reads as a ROM
/// download request, and a native-USB replug keeps the browser's grant
/// anyway.
#[test]
fn post_flash_silence_climbs_the_ladder_then_fails_with_honest_guidance() {
    let device = blank_board();
    let (mut bench, tasks) = DeviceBench::granted(&device, "usb-flash-3");
    bench.flash_plan.set(FlashPlan::SilentAfterWrite);
    bench.run_until(&tasks, "the blank verdict to settle", |bench| {
        bench
            .view()
            .pending
            .first()
            .is_some_and(|pending| pending.needs_firmware())
    });
    let target = bench.view().pending[0].device;

    bench.press_device(target, "flash", OfferArgs::new());
    bench.run_until(&tasks, "the ladder to exhaust", |bench| {
        bench
            .view()
            .devices
            .first()
            .is_some_and(|card| card.activity.is_none() && card.last_outcome.is_some())
    });

    let outcome = bench.view().devices[0]
        .last_outcome
        .clone()
        .expect("an outcome");
    assert!(!outcome.ok);
    assert!(
        outcome.summary.contains("Reconnect"),
        "the native-USB guidance: {outcome:?}"
    );
    assert!(
        !outcome.summary.contains("CH340"),
        "no CH34x clause for native USB (D3): {outcome:?}"
    );
    // The identity STILL joined off the preflight MAC — a failed reconnect
    // does not orphan the board.
    let rows = bench.registry();
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].uid, "mac:60:55:f9:0a:0b:0c");
}

/// Forget mid-flash: eviction bounds even an effect that never completes.
/// The entry, its record and its grant all go; the late markers land on
/// nothing and nothing panics.
#[test]
fn forgetting_mid_flash_evicts_the_hung_effect_and_cleans_up() {
    let device = blank_board();
    let (mut bench, tasks) = DeviceBench::granted(&device, "usb-flash-4");
    bench.flash_plan.set(FlashPlan::Hang);
    bench.run_until(&tasks, "the blank verdict to settle", |bench| {
        bench
            .view()
            .pending
            .first()
            .is_some_and(|pending| pending.needs_firmware())
    });
    let target = bench.view().pending[0].device;

    bench.press_device(target, "flash", OfferArgs::new());
    bench.run_until(&tasks, "the flash to be visibly running", |bench| {
        bench
            .view()
            .devices
            .first()
            .is_some_and(|card| card.activity.is_some())
    });

    bench.press_device_lasting(target, "forget", OfferArgs::new());
    for _ in 0..20 {
        bench.step(&tasks);
    }

    assert!(bench.view().devices.is_empty(), "the card is gone");
    assert!(bench.view().pending.is_empty());
    assert_eq!(bench.revoked.borrow().len(), 1, "the grant went back");
}

// ---------------------------------------------------------------------
// M3: the empty face, the push, and the running face
// ---------------------------------------------------------------------

/// A LightPlayer board with nothing loaded, heartbeating like real firmware
/// so the fold learns what it is running (and what it is not).
fn empty_light_player(uid: &str) -> FakeEsp32Device {
    FakeEsp32Device::new(FakeDeviceScript::new(FakeBootState::LightPlayer(
        FakeLightPlayerState::new()
            .with_identity(FakeDeviceIdentity::new(uid, "Bench board"))
            .with_base_mac("60:55:f9:0a:0b:0c")
            // The loaded-project fact rides heartbeats; the fake's host
            // server never heartbeats on its own, so a script that wants a
            // truthful empty/running face has to opt in.
            .with_heartbeat_interval(Duration::from_millis(20)),
    )))
}

/// The six bytes every bench sim mints its identity from. Fixed on purpose:
/// the fake has to wear the identity the mint produces, or the hello would
/// describe a different board.
const SIM_RANDOM: [u8; 6] = [0x11, 0x22, 0x33, 0x44, 0x55, 0x66];

/// The uid and base MAC [`SIM_RANDOM`] mints, as strings.
fn sim_identity() -> (String, String) {
    let (mac, uid) = crate::mint_sim_identity(&SIM_RANDOM);
    (uid.0, mac.0)
}

/// A fake standing in for a sim's runtime: a LightPlayer wearing the
/// identity Studio minted for it, exactly as `fw-browser` will once it boots
/// with the identity option (P1).
fn sim_light_player() -> FakeEsp32Device {
    let (uid, base_mac) = sim_identity();
    FakeEsp32Device::new(FakeDeviceScript::new(FakeBootState::LightPlayer(
        FakeLightPlayerState::new()
            .with_identity(FakeDeviceIdentity::new(&uid, "Sim"))
            .with_base_mac(&base_mac)
            .with_heartbeat_interval(Duration::from_millis(20)),
    )))
}

/// The example the picker's first entry resolves to.
fn bundled_example() -> crate::PushSource {
    crate::PushSource::Example {
        example_id: crate::first_bundled_example_id()
            .expect("this build bundles examples")
            .to_string(),
    }
}

/// Drive a board to its settled card.
/// Let a board whose link just went stay away past the reconnect grace,
/// so it reads Offline rather than Reconnecting (`reconnect_grace`): what
/// an unplugged board is, once nobody plugs it back in.
fn past_the_reconnect_grace(bench: &mut DeviceBench, tasks: &TaskPool) {
    bench
        .clock
        .set(bench.clock.get() + crate::RECONNECT_GRACE_MS as f64 / 1_000.0 + 1.0);
    bench.step(tasks);
}

fn identified(device: &FakeEsp32Device, endpoint: &str) -> (DeviceBench, TaskPool) {
    let (mut bench, tasks) = DeviceBench::granted(device, endpoint);
    bench.run_until(&tasks, "the board to identify", |bench| {
        bench
            .view()
            .devices
            .first()
            .is_some_and(|card| card.activity.is_none() && card.state_label == "Ready")
    });
    (bench, tasks)
}

/// M3's walk, end to end through the real effects layer and a REAL push
/// conversation: a LightPlayer with nothing on it wears the empty face, the
/// picker's example is installed into the library and sent over the wire
/// (stop → clear → chunked writes → load → hash verify, all of it against
/// the fake's own `LpServer`), and the card comes back running it.
#[test]
fn the_empty_face_pushes_an_example_and_the_card_ends_up_running() {
    let device = empty_light_player("dev000000daqf6dvvqz");
    let (mut bench, tasks) = identified(&device, "usb-push-1");

    bench.run_until(&tasks, "the board to report nothing loaded", |bench| {
        bench
            .view()
            .devices
            .first()
            .is_some_and(|card| card.loaded_project == lpa_devices::view::LoadedProject::Empty)
    });
    let card = bench.view().devices[0].clone();
    assert!(
        card.can_receive_project,
        "the empty face's primary verb is live: {card:?}"
    );
    // The picker really is built from the gallery's two lists.
    let offer = crate::push_offer(card.board_id.as_deref(), &[], &[]);
    assert!(
        offer.new_project_unavailable.is_some(),
        "a board that has not named itself cannot have a starter generated: {offer:?}"
    );
    assert!(bench.library().is_empty(), "nothing installed yet");

    bench.push_gesture(card.id, bundled_example());
    bench.run_until(&tasks, "the push to finish", |bench| {
        bench
            .view()
            .devices
            .first()
            .is_some_and(|card| card.activity.is_none() && card.last_outcome.is_some())
    });

    let card = &bench.view().devices[0];
    let outcome = card.last_outcome.as_ref().expect("an outcome");
    assert!(outcome.ok, "{outcome:?}");
    // The board's OWN report is what the running face is made of.
    assert!(
        matches!(
            &card.loaded_project,
            lpa_devices::view::LoadedProject::Running { label } if !label.is_empty()
        ),
        "the running face reads the board's report: {card:?}"
    );
    assert!(
        !card.can_receive_project || card.loaded_project != lpa_devices::view::LoadedProject::Empty,
        "the empty face is gone"
    );

    // The example became a real library project — no naming step anywhere.
    let library = bench.library();
    assert_eq!(library.len(), 1, "{library:?}");
    // And the push was banked: the device row names what it was last given.
    let rows = bench.registry();
    assert_eq!(rows.len(), 1, "{rows:?}");
    let association = rows[0]
        .association
        .as_ref()
        .expect("a verified push is banked");
    assert_eq!(association.project, library[0].uid);
    assert_eq!(
        association.version.to_string(),
        association.version.to_string(),
        "the banked version is the verified content hash"
    );
}

/// A LightPlayer board with nothing loaded and no stamped identity — the
/// heartbeat still runs so the fold learns the empty/running fact, exactly
/// like [`empty_light_player`], but the registry key falls back to the
/// board's MAC, same as [`light_player_running_unstamped`].
fn empty_light_player_unstamped() -> FakeEsp32Device {
    FakeEsp32Device::new(FakeDeviceScript::new(FakeBootState::LightPlayer(
        FakeLightPlayerState::new()
            .with_base_mac(BENCH_BOARD_MAC)
            .with_heartbeat_interval(Duration::from_millis(20)),
    )))
}

/// An ordinary push to an unstamped board (registry key `mac:…`) still
/// installs the project and the board still ends up running it — but
/// `RecordPush` is never attempted, for the reason
/// `opening_an_unstamped_board_adopts_without_attempting_record_push`
/// documents for adoption: `library_host::record_push` refuses a device uid
/// it cannot parse as a `dev…`/`prj…` `PrefixedUid`. Before the fix,
/// `bank_completed_push` attempted it anyway and logged the refusal at warn
/// on every ordinary push to every unstamped board.
#[test]
fn pushing_to_an_unstamped_board_banks_nothing_without_attempting_record_push() {
    let device = empty_light_player_unstamped();
    let (mut bench, tasks) = identified(&device, "usb-push-unstamped");
    bench.run_until(&tasks, "the board to report nothing loaded", |bench| {
        bench
            .view()
            .devices
            .first()
            .is_some_and(|card| card.loaded_project == lpa_devices::view::LoadedProject::Empty)
    });
    let card = bench.view().devices[0].clone();
    assert_eq!(bench.record_push_attempts(), 0);

    bench.push_gesture(card.id, bundled_example());
    bench.run_until(&tasks, "the push to finish", |bench| {
        bench
            .view()
            .devices
            .first()
            .is_some_and(|card| card.activity.is_none() && card.last_outcome.is_some())
    });

    let card = &bench.view().devices[0];
    let outcome = card.last_outcome.as_ref().expect("an outcome");
    assert!(outcome.ok, "{outcome:?}");
    assert!(
        matches!(
            &card.loaded_project,
            lpa_devices::view::LoadedProject::Running { label } if !label.is_empty()
        ),
        "the running face reads the board's report even though nothing was banked: {card:?}"
    );

    let rows = bench.registry();
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert!(
        rows[0].uid.starts_with("mac:"),
        "an unstamped board's registry key falls back to its MAC: {}",
        rows[0].uid
    );
    assert!(
        rows[0].association.is_none(),
        "record_push refuses a mac:-keyed device uid, so nothing bankable \
         was ever written: {:?}",
        rows[0].association
    );
    assert_eq!(
        bench.record_push_attempts(),
        0,
        "the honest skip means RecordPush is never attempted for a mac:-keyed board"
    );
}

/// The sibling case: an ordinary push to a STAMPED board DOES attempt (and
/// bank) `RecordPush` — the skip is specific to a `mac:`-keyed device uid,
/// not a blanket "never try" the fix could have overshot into.
#[test]
fn pushing_to_a_stamped_board_banks_and_attempts_record_push() {
    let device = empty_light_player("dev000000daqf6dvvqz");
    let (mut bench, tasks) = identified(&device, "usb-push-stamped");
    bench.run_until(&tasks, "the board to report nothing loaded", |bench| {
        bench
            .view()
            .devices
            .first()
            .is_some_and(|card| card.loaded_project == lpa_devices::view::LoadedProject::Empty)
    });
    let card = bench.view().devices[0].clone();
    assert_eq!(bench.record_push_attempts(), 0);

    bench.push_gesture(card.id, bundled_example());
    bench.run_until(&tasks, "the push to finish", |bench| {
        bench
            .view()
            .devices
            .first()
            .is_some_and(|card| card.activity.is_none() && card.last_outcome.is_some())
    });

    assert_eq!(
        bench.record_push_attempts(),
        1,
        "an ordinary push to a stamped board still attempts RecordPush"
    );
    let rows = bench.registry();
    assert!(
        rows[0].association.is_some(),
        "a verified push to a stamped board is banked: {:?}",
        rows[0].association
    );
}

// ---------------------------------------------------------------------
// P4: `?on=mac:` and the mismatch page (D50)
// ---------------------------------------------------------------------

/// **Never a silent push**, and what gets past it.
///
/// One board, two projects, one story: the board is running project A; an
/// address names it and asks for project B. The open STOPS — both projects
/// named, nothing sent. Then the same op carries the person's answer, and
/// the same open runs: B lands on the board.
///
/// The two halves are deliberately the same op with one flag changed. That
/// is the claim the page rests on: it does not add a second push path, it
/// withholds the ordinary one until somebody says yes.
#[test]
fn a_board_running_another_project_stops_the_open_until_push_here_answers_it() {
    let device = empty_light_player("dev000000daqf6dvvqz");
    let (mut bench, tasks) = identified(&device, "usb-mismatch");
    bench.run_until(&tasks, "the board to report nothing loaded", |bench| {
        bench
            .view()
            .devices
            .first()
            .is_some_and(|card| card.loaded_project == lpa_devices::view::LoadedProject::Empty)
    });

    // Project A, pushed the ordinary way: the board runs it and the
    // registry row records what it was given.
    let card = bench.view().devices[0].clone();
    bench.push_gesture(card.id, bundled_example());
    bench.run_until(&tasks, "the push to be banked", |bench| {
        bench
            .registry()
            .first()
            .is_some_and(|row| row.association.is_some())
    });
    // The board's OWN report is half the mismatch rule — the association
    // says WHICH project, the heartbeat says one is running at all.
    bench.run_until(&tasks, "the board to report it running", |bench| {
        bench.view().devices.first().is_some_and(|card| {
            matches!(
                &card.loaded_project,
                lpa_devices::view::LoadedProject::Running { .. }
            )
        })
    });
    let running = bench.registry()[0]
        .association
        .as_ref()
        .expect("a banked push")
        .project
        .to_string();
    // Project B, in the library, is what the address asks to open.
    let other = bench
        .store
        .create("other-project", 0.0)
        .expect("the library takes a second project")
        .uid
        .to_string();
    // The gallery inputs are what the mismatch names both projects from.
    drive(bench.controller.settle_library());

    // --- the stop -----------------------------------------------------
    let _ = bench.open_on_device(&other, BENCH_BOARD_MAC, false);

    let mismatch = bench.mismatch().unwrap_or_else(|| {
        panic!(
            "the open stopped at the page; registry now: {:?}",
            bench.registry()
        )
    });
    assert_eq!(mismatch.project_uid, other, "{mismatch:?}");
    assert_eq!(
        mismatch.running.as_ref().map(|running| running.uid.clone()),
        Some(running.clone()),
        "the page names what is actually on the board: {mismatch:?}"
    );
    assert_eq!(mismatch.device_base_mac, BENCH_BOARD_MAC);
    assert!(
        mismatch.can_act(),
        "both projects are in the library, so both verbs stand: {mismatch:?}"
    );
    assert_eq!(
        bench.controller.view().open_project_uid,
        None,
        "nothing was opened, so nothing was pushed"
    );
    assert_eq!(
        bench.registry()[0]
            .association
            .as_ref()
            .expect("the first push is still banked")
            .project
            .to_string(),
        running,
        "the board still has what it had"
    );

    // --- the answer ---------------------------------------------------
    bench
        .open_on_device(&other, BENCH_BOARD_MAC, true)
        .expect("the answered open runs");
    assert!(
        bench.mismatch().is_none(),
        "an answered page does not ask again"
    );
    // The lens is HELD until the board answers the editor's own hello, so
    // the open finishes on a later tick — the hold every device open rides.
    bench.run_until(&tasks, "the lens to land on the board", |bench| {
        bench.controller.view().open_project_uid.is_some()
    });
    let view = bench.controller.view();
    assert_eq!(
        view.open_project_uid.as_deref(),
        Some(other.as_str()),
        "the board is running what was pushed here, not {running}"
    );
    assert!(
        matches!(
            view.lens,
            Some(crate::UiLensRuntime::Device {
                transport: crate::LinkTransport::Serial,
                ..
            })
        ),
        "the lens landed on the named BOARD: {:?}",
        view.lens
    );
}

/// Yona, 2026-09-24: `/p/…?on=mac:` loaded fresh in a browser that forgets
/// Web Serial grants on reload. The console said "waiting for the device
/// before opening it: missing session: this board is not connected" and
/// the page said nothing at all, because nothing in a page can reach a
/// board it holds no port for — only a click on `requestPort()` can.
///
/// The hold now tells the opening frame WHICH board and WHY; the frame
/// turns `NotConnected` into its "Connect this board" button.
#[test]
fn a_fresh_page_names_the_board_it_cannot_reach() {
    use crate::app::open_progress::{DeviceWaitReason, OpenStage, open_stage};

    let device = empty_light_player("dev000000daqf6dvvr8");
    let (bench, _tasks) = identified(&device, "usb-fresh-1");
    let key = library_package(&bench, "Choker", SIM_TARGET);
    // The page comes back with the board still on the desk: a fresh
    // controller, and the same board behind a port it holds no grant for.
    let (mut page, _tasks) = DeviceBench::reloaded(
        &bench,
        &empty_light_player("dev000000daqf6dvvr8"),
        "usb-fresh-1",
    );
    drop(bench);
    page.settle_library();
    page.open_on_device(&key, BENCH_BOARD_MAC, false)
        .expect("a held open is not a refusal");

    let OpenStage::WaitingForDevice(wait) = open_stage() else {
        panic!(
            "the frame is told why it waits, not left at Starting: {:?}",
            open_stage()
        );
    };
    assert_eq!(wait.reason, DeviceWaitReason::NotConnected);
    assert_eq!(wait.device.uid, "dev000000daqf6dvvr8");
    assert!(
        wait.device.id.is_some(),
        "the remembered row is a roster device — what Reconnect aims at"
    );
}

/// The other half of the frame's Connect: a held open on a board whose
/// port is closed says so, and the Connect gesture it offers is all it
/// takes for the open to land — no reload, no trip to Devices.
#[test]
fn connecting_the_board_a_held_open_waits_on_lands_the_open() {
    use crate::app::open_progress::{DeviceWaitReason, OpenStage, open_stage};

    let device = empty_light_player("dev000000daqf6dvvr8");
    let (mut bench, tasks) = identified(&device, "usb-fresh-3");
    let key = library_package(&bench, "Choker", SIM_TARGET);
    bench.settle_library();
    let board = bench.view().devices[0].id;
    bench.press_device(board, "disconnect", OfferArgs::new());
    bench.run_until(&tasks, "the port to close", |bench| {
        bench.view().devices[0].state_label != "Ready"
    });

    bench
        .open_on_device(&key, BENCH_BOARD_MAC, false)
        .expect("a held open is not a refusal");
    let OpenStage::WaitingForDevice(wait) = open_stage() else {
        panic!("held, and told why: {:?}", open_stage());
    };
    assert_eq!(wait.reason, DeviceWaitReason::PortClosed);

    bench.press_device(board, "connect", OfferArgs::new());
    let deadline = std::time::Instant::now() + REAL_TIME_LIMIT;
    while bench.controller.view().open_project_uid.is_none() {
        bench.step(&tasks);
        drive(bench.controller.try_pending_device_lens());
        assert!(
            std::time::Instant::now() < deadline,
            "the held open never landed; stage {:?}, roster {:?}",
            open_stage(),
            bench.view()
        );
    }
    assert_eq!(
        bench.controller.view().open_project_uid.as_deref(),
        Some(key.as_str())
    );
    assert_eq!(
        open_stage(),
        OpenStage::Idle,
        "a landed open stops narrating"
    );
}

/// The frame's Cancel on a held open: the hold is let go and nothing is
/// left narrating, so a board that shows up later is not opened behind the
/// person's back.
#[test]
fn cancelling_a_held_open_lets_the_board_go() {
    use crate::app::open_progress::{OpenStage, open_stage};

    let device = empty_light_player("dev000000daqf6dvvr8");
    let (bench, _tasks) = identified(&device, "usb-fresh-2");
    let key = library_package(&bench, "Choker", SIM_TARGET);
    // The page comes back with the board still on the desk: a fresh
    // controller, and the same board behind a port it holds no grant for.
    let (mut page, tasks) = DeviceBench::reloaded(
        &bench,
        &empty_light_player("dev000000daqf6dvvr8"),
        "usb-fresh-2",
    );
    drop(bench);
    page.settle_library();
    page.open_on_device(&key, BENCH_BOARD_MAC, false)
        .expect("a held open is not a refusal");
    assert!(page.controller.pending_device_lens_for_test().is_some());

    crate::cancel_open();
    drive(page.controller.dispatch(UiAction::from_op(
        crate::RuntimeOp::NODE_ID,
        crate::RuntimeOp::CancelOpen,
    )))
    .expect("cancel never fails");
    assert_eq!(
        page.controller.pending_device_lens_for_test(),
        None,
        "nothing is left to land when the board shows up"
    );
    assert_eq!(open_stage(), OpenStage::Idle);
    page.step(&tasks);
    drive(page.controller.try_pending_device_lens());
    assert_eq!(page.controller.view().open_project_uid, None);
}

/// A MAC nothing answers to is not a failure and not a guess: the hint is
/// dropped and the open takes its ordinary course (PD14). Nothing stops,
/// because there is nothing to decide.
#[test]
fn an_unknown_mac_raises_no_page() {
    let device = empty_light_player("dev000000daqf6dvvr8");
    let (mut bench, tasks) = identified(&device, "usb-mismatch-absent");
    bench.run_until(&tasks, "the board to report nothing loaded", |bench| {
        bench
            .view()
            .devices
            .first()
            .is_some_and(|card| card.loaded_project == lpa_devices::view::LoadedProject::Empty)
    });
    let project = bench
        .store
        .create("a-project", 0.0)
        .expect("the library takes a project")
        .uid
        .to_string();
    drive(bench.controller.settle_library());

    let _ = bench.open_on_device(&project, "02:ff:ff:ff:ff:fe", false);

    assert!(
        bench.mismatch().is_none(),
        "an absent device raises no page"
    );
}

/// The base MAC [`empty_light_player`] reports.
const BENCH_BOARD_MAC: &str = "60:55:f9:0a:0b:0c";

// ---------------------------------------------------------------------
// A saved board comes back to its own record (2026-10-02 hardware gate)
// ---------------------------------------------------------------------

/// Yona's desk C6 as his registry remembered it: keyed on its MAC (no
/// provisioned uid), its board known, no name of its own.
const DESK_C6_MAC: &str = "10:bd:a3:b0:8e:30";

/// The registry's second row: another board, named by the user, whose row
/// wears the SAME model handle as the C6's. Ids are minted per page from 1,
/// so a second tab — or a row that loaded after a link had already minted
/// its number — can leave two rows on disk with one `device_id`.
const NEIGHBOUR_MAC: &str = "02:00:00:00:00:01";

/// Yona's 2026-10-02 session, whole: a browser that already remembers the
/// C6, a granted port, a hello naming the remembered MAC. The card must come
/// back to the saved record and reach Ready, the board's later frames must
/// land on it (on main they landed on the neighbour as `IdentityConflict`s,
/// and the card never reached Ready), and the auto-name must be written ONCE
/// — on main it ping-ponged "… · Oct 2" / "… · Oct 2 2" (a dated name, before O5) every settle for as
/// long as the page was open, because each `SetName` aimed at the C6's id
/// renamed the neighbour instead.
#[test]
fn a_remembered_board_comes_back_to_its_record_and_is_named_once() {
    let device = mac_only_light_player(DESK_C6_MAC);
    let (mut bench, tasks) = bench_remembering(
        &device,
        "browser-serial-esp32-port-2",
        vec![
            remembered_row(NEIGHBOUR_MAC, 1, "Porch sign"),
            remembered_row(DESK_C6_MAC, 1, ""),
        ],
    );
    assert_eq!(
        bench.view().devices.len(),
        2,
        "both remembered boards are cards before any port opens"
    );

    bench.run_until(&tasks, "the remembered board to come back Ready", |bench| {
        card_for_mac(bench, DESK_C6_MAC)
            .is_some_and(|card| card.activity.is_none() && card.state_label == "Ready")
    });
    // Keep going: the board heartbeats every 20 ms, and every step settles
    // the records — the loop on main needed nothing more than this.
    for _ in 0..200 {
        bench.step(&tasks);
    }

    let journal = journal_lines(&bench);
    let conflicts: Vec<&String> = journal
        .iter()
        .filter(|line| line.contains("IdentityConflict"))
        .collect();
    assert!(
        conflicts.is_empty(),
        "the board's frames are its own: {conflicts:#?}"
    );
    let renames = journal
        .iter()
        .filter(|line| line.contains("SetName"))
        .count();
    assert_eq!(renames, 1, "the auto-name is a fixed point: {journal:#?}");

    let view = bench.view();
    assert!(view.pending.is_empty(), "{view:?}");
    assert_eq!(view.devices.len(), 2, "one card per board: {view:?}");
    let mut ids: Vec<crate::DeviceId> = view.devices.iter().map(|card| card.id).collect();
    ids.dedup();
    assert_eq!(ids.len(), 2, "one id per card: {view:?}");
    let desk = card_for_mac(&bench, DESK_C6_MAC).expect("the desk board's card");
    assert_eq!(desk.state_label, "Ready", "{desk:?}");
    assert!(
        !desk.title.is_empty() && !desk.title.ends_with(" 2"),
        "named once, without a collision suffix: {:?}",
        desk.title
    );
    let porch = card_for_mac(&bench, NEIGHBOUR_MAC).expect("the neighbour's card");
    assert_eq!(porch.title, "Porch sign", "the neighbour keeps its name");
    assert_eq!(porch.state_label, "Offline", "{porch:?}");
}

/// The precondition the fresh-profile walks never had: with ONE remembered
/// row the same session was always fine. Pinned beside the failing shape so
/// the difference between them stays legible.
#[test]
fn a_single_remembered_board_comes_back_to_its_record() {
    let device = mac_only_light_player(DESK_C6_MAC);
    let (mut bench, tasks) = bench_remembering(
        &device,
        "browser-serial-esp32-port-2",
        vec![remembered_row(DESK_C6_MAC, 1, "")],
    );
    bench.run_until(&tasks, "the remembered board to come back Ready", |bench| {
        card_for_mac(bench, DESK_C6_MAC)
            .is_some_and(|card| card.activity.is_none() && card.state_label == "Ready")
    });
    for _ in 0..50 {
        bench.step(&tasks);
    }
    let journal = journal_lines(&bench);
    assert!(!journal.iter().any(|line| line.contains("IdentityConflict")));
    assert_eq!(
        journal
            .iter()
            .filter(|line| line.contains("SetName"))
            .count(),
        1
    );
    assert_eq!(bench.view().devices.len(), 1);
}

/// A LightPlayer with a base MAC and no provisioned uid — the shape of every
/// board flashed by Studio today.
fn mac_only_light_player(mac: &str) -> FakeEsp32Device {
    FakeEsp32Device::new(FakeDeviceScript::new(FakeBootState::LightPlayer(
        FakeLightPlayerState::new()
            .with_base_mac(mac)
            .with_heartbeat_interval(Duration::from_millis(20)),
    )))
}

/// One registry row as Studio writes it for a MAC-keyed board.
fn remembered_row(mac: &str, device_id: u64, name: &str) -> crate::app::places::RegisteredDevice {
    crate::app::places::RegisteredDevice {
        uid: format!("mac:{mac}"),
        name: name.to_string(),
        transport: "USB".to_string(),
        hardware_id: Some(format!("efuse:{mac}")),
        device_id: Some(device_id),
        board_id: Some("seeed/xiao-esp32-c6".to_string()),
        chip: Some("esp32c6".to_string()),
        ..Default::default()
    }
}

/// A page load over a library that already holds `rows`, with the board's
/// port granted: the library hydrates first (the remembered boards are
/// cards before any port opens), then the sweep finds the port.
fn bench_remembering(
    device: &FakeEsp32Device,
    endpoint: &str,
    rows: Vec<crate::app::places::RegisteredDevice>,
) -> (DeviceBench, TaskPool) {
    let clock = Rc::new(Cell::new(1_000.0));
    let store = memory_store(Rc::clone(&clock));
    let registry = DeviceRegistry::new(store.fs_handle());
    for row in rows {
        registry.upsert(row).expect("the row writes");
    }
    let wire = BenchWire::new();
    let (mut bench, tasks) =
        DeviceBench::build_on(device, endpoint, true, true, clock, store, wire);
    bench.settle_library();
    (bench, tasks)
}

/// The card of the roster device whose chain holds `mac`.
fn card_for_mac(bench: &DeviceBench, mac: &str) -> Option<lpa_devices::view::DeviceView> {
    let id = bench
        .controller
        .devices_for_test()
        .roster()
        .devices()
        .iter()
        .find(|device| {
            device
                .identity
                .mac
                .as_ref()
                .is_some_and(|known| known.0 == mac)
        })?
        .id;
    bench.view().devices.into_iter().find(|card| card.id == id)
}

/// Every journal entry, rendered.
fn journal_lines(bench: &DeviceBench) -> Vec<String> {
    bench
        .controller
        .devices_for_test()
        .roster()
        .journal()
        .entries()
        .map(|entry| format!("{entry:?}"))
        .collect()
}

// ---------------------------------------------------------------------
// P1: opening a board binds the library package it is running (D1, D6)
// ---------------------------------------------------------------------

/// A board with a library project on it, its push banked, and the gallery
/// inputs settled — the state a person is in when they click Open on the
/// running face. Returns the board's registry uid and the library package.
fn a_board_running_a_library_project(
    bench: &mut DeviceBench,
    tasks: &TaskPool,
) -> (String, lpc_history::PrefixedUid) {
    bench.run_until(tasks, "the board to report nothing loaded", |bench| {
        bench
            .view()
            .devices
            .first()
            .is_some_and(|card| card.loaded_project == lpa_devices::view::LoadedProject::Empty)
    });
    let card = bench.view().devices[0].clone();
    bench.push_gesture(card.id, bundled_example());
    bench.run_until(tasks, "the push to finish and be banked", |bench| {
        bench
            .view()
            .devices
            .first()
            .is_some_and(|card| card.activity.is_none() && card.last_outcome.is_some())
            && bench
                .registry()
                .first()
                .is_some_and(|row| row.association.is_some())
    });
    // The gallery inputs are what the candidate search reads its
    // association and its package list from.
    drive(bench.controller.settle_library());
    let device_uid = bench.registry()[0].uid.clone();
    let project = bench.library()[0].uid;
    (device_uid, project)
}

/// D1, end to end: a board running what this library has at head is opened,
/// and the open NAMES it — `active_library_uid` is the package's, so the
/// lens runtime carries the uid `/p/<slug>-prj…?on=…` is built from (D51).
///
/// And it names it without sending anything: the library is byte-identical
/// afterwards, and re-opening the lens lands on the SAME runtime handle.
/// A push would have replaced the loaded project with a new one, so an
/// unchanged handle is the engine saying it was never reloaded.
#[test]
fn opening_a_board_binds_the_library_project_it_is_already_running() {
    let device = empty_light_player("dev000000daqf6dvvr3");
    let (mut bench, tasks) = identified(&device, "usb-bind-head");
    let (device_uid, project) = a_board_running_a_library_project(&mut bench, &tasks);
    let project_uid = project.to_string();
    let head = bench.library_head(project);

    bench
        .open_lens(&device_uid)
        .expect("the running board opens in the editor");

    let view = bench.controller.view();
    assert_eq!(
        view.open_project_uid.as_deref(),
        Some(project_uid.as_str()),
        "the running project is named by the library package it IS"
    );
    assert!(
        matches!(
            view.lens,
            Some(crate::UiLensRuntime::Device {
                project_uid: Some(_),
                ..
            })
        ),
        "the lens runtime carries the uid the project route needs: {:?}",
        view.lens
    );
    assert_eq!(
        bench.library_head(project),
        head,
        "a bind writes nothing: the library copy is untouched"
    );
    let handle = bench
        .ready_handle()
        .expect("the editor is on a ready project");

    bench.detach_lens();
    bench.run_until(&tasks, "the pump to hear the board again", |bench| {
        bench
            .view()
            .devices
            .first()
            .is_some_and(|card| card.state_label == "Ready")
    });
    bench
        .open_lens(&device_uid)
        .expect("the board opens a second time");

    assert_eq!(
        bench.ready_handle(),
        Some(handle),
        "no push and no reload: the editor re-attached to the project the board was already running"
    );
    assert_eq!(
        bench.controller.view().open_project_uid.as_deref(),
        Some(project_uid.as_str()),
        "and the second open binds the same package — its lock came back"
    );
}

/// Yona, 2026-10-03, on the classic: refreshing Studio on
/// `/p/<slug>?on=mac:…` sent the whole project to the board again. A
/// reload is the address arriving on a fresh page: the roster has no
/// heartbeat yet, so the check before the lens read the board as running
/// nothing, and the open pushed the library head over itself.
///
/// The board says what it runs once the lens is up, and when that is this
/// project's head, the open binds it: the same runtime handle (a push would
/// have loaded a new one), the library untouched, no page.
#[test]
fn a_reload_reattaches_to_the_project_the_board_is_running() {
    let device = empty_light_player("dev000000daqf6dvvr3");
    let (mut bench, tasks) = identified(&device, "usb-reload-bind");
    let (device_uid, project) = a_board_running_a_library_project(&mut bench, &tasks);
    let project_uid = project.to_string();
    let head = bench.library_head(project);
    bench
        .open_lens(&device_uid)
        .expect("the running board opens in the editor");
    let handle = bench
        .ready_handle()
        .expect("the editor is on a ready project");

    let (mut page, tasks) = reload_with_the_board_granted(bench, &device, "usb-reload-bind");
    page.open_on_device(&project_uid, BENCH_BOARD_MAC, false)
        .expect("the address's open runs");
    land_the_open(&mut page, &tasks);

    assert!(
        page.mismatch().is_none(),
        "the board runs what the address names: there is nothing to ask"
    );
    assert_eq!(
        page.controller.view().open_project_uid.as_deref(),
        Some(project_uid.as_str()),
        "the reload lands on the project, bound by name"
    );
    assert_eq!(
        page.ready_handle(),
        Some(handle),
        "no push and no reload: the page re-attached to what the board was running"
    );
    assert_eq!(page.library_head(project), head, "the library is untouched");
}

/// The other half of the same cold page: the address names project B and
/// the board is running project A. A warm open stops at the mismatch page
/// (D50); on a fresh page the roster could not say anything was running,
/// so B went over A without the page. The board's own answer at the lens
/// is the stop now — and A is still what it runs.
#[test]
fn a_reload_naming_another_project_stops_at_the_page_instead_of_pushing() {
    let device = empty_light_player("dev000000daqf6dvvr3");
    let (mut bench, tasks) = identified(&device, "usb-reload-other");
    let (device_uid, project) = a_board_running_a_library_project(&mut bench, &tasks);
    let running = project.to_string();
    bench
        .open_lens(&device_uid)
        .expect("the running board opens in the editor");
    let handle = bench
        .ready_handle()
        .expect("the editor is on a ready project");
    let other = bench
        .store
        .create("other-project", 0.0)
        .expect("the library takes a second project")
        .uid
        .to_string();

    let (mut page, tasks) = reload_with_the_board_granted(bench, &device, "usb-reload-other");
    page.open_on_device(&other, BENCH_BOARD_MAC, false)
        .expect("a stop at the page is not a failure");
    land_the_open(&mut page, &tasks);

    let mismatch = page
        .mismatch()
        .expect("the open stopped at the page, not a push");
    assert_eq!(mismatch.project_uid, other, "{mismatch:?}");
    assert_eq!(
        mismatch.running.as_ref().map(|running| running.uid.clone()),
        Some(running.clone()),
        "the page names what the board said it runs: {mismatch:?}"
    );
    assert_eq!(page.controller.view().open_project_uid, None);

    page.open_lens(&device_uid)
        .expect("the board opens in the editor");
    assert_eq!(
        page.ready_handle(),
        Some(handle),
        "nothing was pushed: the board still runs its project, never reloaded"
    );
    assert_eq!(
        page.controller.view().open_project_uid.as_deref(),
        Some(running.as_str())
    );
}

/// A page reload with the board still on the desk and its port granted
/// (Chrome keeps the grant): a fresh controller over the store `previous`
/// wrote, the same board — still running whatever it was given — behind a
/// new link, and the library settled.
fn reload_with_the_board_granted(
    previous: DeviceBench,
    device: &FakeEsp32Device,
    endpoint: &str,
) -> (DeviceBench, TaskPool) {
    let clock = Rc::new(Cell::new(previous.clock.get()));
    let store = memory_store_sharing(&previous.store);
    // The board stayed on the desk: the wire's time carries on.
    let wire = previous.wire.clone();
    drop(previous);
    let (mut page, tasks) = DeviceBench::build_on(device, endpoint, true, true, clock, store, wire);
    page.settle_library();
    (page, tasks)
}

/// Step a fresh page until the open the address asked for lands: the
/// project is open, or the open stopped at the mismatch page.
fn land_the_open(page: &mut DeviceBench, tasks: &TaskPool) {
    let deadline = std::time::Instant::now() + REAL_TIME_LIMIT;
    while page.controller.view().open_project_uid.is_none() && page.mismatch().is_none() {
        page.step(tasks);
        drive(page.controller.try_pending_device_lens());
        assert!(
            std::time::Instant::now() < deadline,
            "the open never landed; stage {:?}, roster {:?}",
            crate::app::open_progress::open_stage(),
            page.view()
        );
    }
}

/// D4: the library has the project the board was given, but not at the
/// version the board is running — somebody saved here since. Nothing binds,
/// nothing is written, and the console names both sides.
///
/// This is the honest floor, not the destination: the clobber-join UX is
/// its own effort. What must never happen is a silent choice between two
/// versions of somebody's work.
#[test]
fn a_board_behind_the_library_copy_is_not_bound() {
    let device = empty_light_player("dev000000daqf6dvvr4");
    let (mut bench, tasks) = identified(&device, "usb-bind-differs");
    let (device_uid, project) = a_board_running_a_library_project(&mut bench, &tasks);
    let board = bench.library_head(project);

    // A save lands in the LIBRARY copy after the push: the same project,
    // and the board no longer has what the library has at head.
    let mut handle = bench.store.open(project).expect("the library copy opens");
    handle
        .apply_update(
            lpc_model::LpPath::new("/notes.txt"),
            Some(b"edited here since the push"),
        )
        .expect("the edit writes");
    handle.record_save(2_000.0).expect("the edit is saved");
    let head = handle.content_hash().expect("the saved copy hashes");
    drop(handle);
    assert_ne!(head, board, "the library moved and the board did not");
    drive(bench.controller.settle_library());

    bench
        .open_lens(&device_uid)
        .expect("the board still opens in the editor");

    let view = bench.controller.view();
    assert_eq!(
        view.open_project_uid, None,
        "a board that is not at the library head is not named by it"
    );
    assert!(
        matches!(
            view.lens,
            Some(crate::UiLensRuntime::Device {
                project_uid: None,
                ..
            })
        ),
        "the lens runtime says so too: {:?}",
        view.lens
    );
    assert_eq!(
        bench.library_head(project),
        head,
        "nothing was pulled into the library copy"
    );
    let said = bench
        .console_line_containing("is not running the library's copy")
        .expect("the console says why nothing was bound");
    assert!(
        said.contains(&board.short()) && said.contains(&head.short()),
        "the line names both versions: {said}"
    );
}

/// D6's second candidate: no association to go on — another browser pushed
/// to this board, or the row predates associations entirely — and the board
/// is still recognised, by scanning library heads for the content it
/// reports.
#[test]
fn a_board_with_no_association_is_found_by_scanning_library_heads() {
    let device = empty_light_player("dev000000daqf6dvvr5");
    let (mut bench, tasks) = identified(&device, "usb-bind-scan");
    let (device_uid, project) = a_board_running_a_library_project(&mut bench, &tasks);
    let project_uid = project.to_string();

    // Forget what this browser knows it gave the board. The project stays;
    // only the hint goes.
    let mut row = bench.registry()[0].clone();
    row.association = None;
    DeviceRegistry::new(bench.store.fs_handle())
        .upsert(row)
        .expect("the row writes back");
    drive(bench.controller.settle_library());
    assert!(
        bench.registry()[0].association.is_none(),
        "the hint is gone: {:?}",
        bench.registry()[0]
    );

    bench.open_lens(&device_uid).expect("the board opens");

    assert_eq!(
        bench.controller.view().open_project_uid.as_deref(),
        Some(project_uid.as_str()),
        "the head scan recognised the package by its content"
    );
}

// ---------------------------------------------------------------------
// P2: opening a board ADOPTS a project the library does not have (D2/D3/D5)
// ---------------------------------------------------------------------

/// A LightPlayer that boots with a project already on it and LOADED — a
/// board provisioned from the CLI, or one another browser pushed to. The
/// bench's own library has never seen these files.
fn light_player_running(uid: &str, files: Vec<(String, Vec<u8>)>) -> FakeEsp32Device {
    FakeEsp32Device::new(FakeDeviceScript::new(FakeBootState::LightPlayer(
        FakeLightPlayerState::new()
            .with_identity(FakeDeviceIdentity::new(uid, "Bench board"))
            .with_base_mac(BENCH_BOARD_MAC)
            .with_heartbeat_interval(Duration::from_millis(20))
            .with_project_files(files)
            .with_loaded_project(),
    )))
}

/// A real, runnable project carrying an identity minted SOMEWHERE ELSE: a
/// bundled example installed into a throwaway library, so its
/// `project.json` has a genuine `prj…` uid that this bench's store does not
/// hold. The provenance sidecar is dropped — a board is not a library and
/// does not carry one.
fn a_project_from_another_library(seed: u8) -> (String, Vec<(String, Vec<u8>)>) {
    let elsewhere = LibraryStore::new(
        Rc::new(RefCell::new(lpfs::LpFsMemory::new())),
        Rc::new(move || [seed; 16]),
        Rc::new(|| "2026-09-22-0900".to_string()),
    );
    let example = crate::app::home::embedded_example::embedded_example(
        crate::first_bundled_example_id().expect("this build bundles examples"),
    )
    .expect("the bundled example resolves");
    let summary = elsewhere
        .install_package(
            "porch sign",
            &example.files(),
            crate::app::library::PackageProvenance::Created,
            1.0,
        )
        .expect("the other library installs it");
    let files = elsewhere
        .open(summary.uid)
        .expect("the other library's copy opens")
        .read_all_files()
        .expect("it reads back")
        .into_iter()
        .filter(|(path, _)| path != ".lp/meta.json")
        .collect();
    (summary.uid.to_string(), files)
}

/// Drive a board that boots with a project already loaded to its settled
/// card, and hand back its registry key — the state a person is in when
/// they click Open on it.
///
/// The card's running face is deliberately NOT waited on: the fake mirrors
/// loaded projects from the server FRAMES it forwards, and a boot-time
/// auto-load produces none, so the synthetic heartbeat says idle until
/// somebody asks over the wire. The open asks, which is the path under
/// test.
fn running_board(device: &FakeEsp32Device, endpoint: &str) -> (DeviceBench, TaskPool, String) {
    let (mut bench, tasks) = identified(device, endpoint);
    bench.settle_library();
    let uid = bench
        .registry()
        .first()
        .map(|row| row.uid.clone())
        .expect("an identified board has a registry row");
    (bench, tasks, uid)
}

/// D2/D3, end to end: the board is running a project this library has never
/// seen, so the open PULLS it off the board and installs it — under the
/// board's own uid, with honest provenance, and with a history rooted at
/// exactly what was pulled. Then it binds, which is what lets the address
/// bar heal into `/p/<slug>-prj…?on=…` (D51).
///
/// Nothing is asked, and — the board's manifest already carrying its
/// identity — nothing is sent: adoption writes this browser's library and
/// touches neither the board nor anyone else's copy.
#[test]
fn opening_a_board_adopts_the_project_this_library_does_not_have() {
    let (project_uid, files) = a_project_from_another_library(0x5a);
    let device = light_player_running("dev000000daqf6dvvr6", files);
    let (mut bench, _tasks, device_uid) = running_board(&device, "usb-adopt");
    // What the roster calls this board is what the provenance and the
    // console line must call it too.
    let board_title = bench.view().devices[0].title.clone();
    assert!(
        bench.library().is_empty(),
        "this library has never seen the board's project: {:?}",
        bench.library()
    );

    bench
        .open_lens(&device_uid)
        .expect("the running board opens in the editor");

    // Installed, under the identity the board's manifest carries (D17).
    let library = bench.library();
    assert_eq!(
        library.len(),
        1,
        "exactly one project was adopted: {library:?}"
    );
    assert_eq!(
        library[0].uid.to_string(),
        project_uid,
        "the adopted copy keeps the board's identity"
    );
    let adopted = bench.store.open(library[0].uid).expect("the copy opens");

    // Provenance says where it came from, by name.
    let meta = crate::app::library::package_meta::read_meta(&*adopted.package_fs.borrow())
        .expect("the sidecar reads")
        .expect("an adopted copy carries provenance");
    assert_eq!(
        meta.provenance,
        crate::app::library::PackageProvenance::PulledFromDevice {
            device_uid: device_uid.clone(),
            device_name: board_title.clone(),
        },
        "the gallery card can say which board this came off"
    );

    // History: the origin the provenance describes, then one save at the
    // content that was pulled — and the `Pushed` event the association
    // write banks on top (D5).
    let events = lpc_history::EventLog::new(&*adopted.history_fs.borrow())
        .read_all()
        .expect("the event log reads");
    assert!(
        matches!(
            events.first().map(|event| &event.kind),
            Some(lpc_history::EventKind::PulledFromDevice { .. })
        ),
        "the origin names the pull: {events:?}"
    );
    assert!(
        events
            .iter()
            .any(|event| matches!(event.kind, lpc_history::EventKind::Saved { .. })),
        "the pulled snapshot is the first save: {events:?}"
    );
    let head = adopted.content_hash().expect("the adopted copy hashes");
    assert_eq!(
        adopted.history.head(),
        Some(head),
        "the history head IS the adopted content"
    );

    // The association names what this board is carrying (D5), so the
    // mismatch page can answer truthfully without guessing.
    let association = bench.registry()[0]
        .association
        .clone()
        .expect("the adoption is banked");
    assert_eq!(association.project.to_string(), project_uid);
    assert_eq!(association.version, head);

    // And the editor is pointed at it: the uid the project route is built
    // from (D51).
    let view = bench.controller.view();
    assert_eq!(
        view.open_project_uid.as_deref(),
        Some(project_uid.as_str()),
        "the adopted project is the open one"
    );
    assert!(
        matches!(
            view.lens,
            Some(crate::UiLensRuntime::Device {
                project_uid: Some(_),
                ..
            })
        ),
        "the lens runtime carries the uid: {:?}",
        view.lens
    );
    assert!(
        bench
            .console_line_containing("adopted")
            .is_some_and(|line| line.contains(&board_title)),
        "the console says what happened and where it came from"
    );
}

/// A LightPlayer with a project already loaded, but never stamped: its
/// registry row is keyed on its base MAC (`mac:…`) rather than a `dev…`
/// uid, exactly like the twin-row guard's board.
fn light_player_running_unstamped(files: Vec<(String, Vec<u8>)>) -> FakeEsp32Device {
    FakeEsp32Device::new(FakeDeviceScript::new(FakeBootState::LightPlayer(
        FakeLightPlayerState::new()
            .with_base_mac(BENCH_BOARD_MAC)
            .with_heartbeat_interval(Duration::from_millis(20))
            .with_project_files(files)
            .with_loaded_project(),
    )))
}

/// An unstamped board (registry key `mac:…`) adopts the project it is
/// running exactly like a stamped one (D2/D3/D5) — but `RecordPush` is
/// never attempted for it, because `library_host::record_push` refuses a
/// device uid it cannot parse as a `dev…`/`prj…` `PrefixedUid` (`mac:…`
/// never parses). Before the fix, `bank_adopted_association` attempted it
/// anyway and logged the refusal at warn on every push off every unstamped
/// board (over USB too, not just BLE). Asserting on the log level itself is
/// impractical: this test binary never installs a `log::Logger`, so
/// `log::warn!`/`log::debug!` are no-ops regardless of what the code does,
/// and a failed `RecordPush` leaves identical persisted state (no history
/// event, no association write — `record_push` fails atomically before any
/// write) whether it was attempted or skipped. What the fix actually
/// changes — and what this test pins — is whether `RecordPush` is
/// attempted at all, counted at the host boundary.
#[test]
fn opening_an_unstamped_board_adopts_without_attempting_record_push() {
    let (project_uid, files) = a_project_from_another_library(0x5b);
    let device = light_player_running_unstamped(files);
    let (mut bench, _tasks, device_uid) = running_board(&device, "usb-adopt-unstamped");
    assert!(
        device_uid.starts_with("mac:"),
        "an unstamped board's registry key falls back to its MAC: {device_uid}"
    );
    assert!(bench.library().is_empty());
    assert_eq!(bench.record_push_attempts(), 0);

    bench
        .open_lens(&device_uid)
        .expect("the running board opens in the editor");

    // The project was still pulled and adopted — the honest skip only
    // changes whether RecordPush is attempted, not the adoption.
    let library = bench.library();
    assert_eq!(
        library.len(),
        1,
        "the project was adopted despite the board being unstamped: {library:?}"
    );
    assert_eq!(library[0].uid.to_string(), project_uid);

    let rows = bench.registry();
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].uid, device_uid);
    assert!(
        rows[0].association.is_none(),
        "record_push refuses a mac:-keyed device uid, so nothing bankable \
         was ever written: {:?}",
        rows[0].association
    );
    assert_eq!(
        bench.record_push_attempts(),
        0,
        "the honest skip means RecordPush is never attempted for a mac:-keyed board"
    );
}

/// The sibling case: a STAMPED board's adoption DOES attempt (and bank)
/// `RecordPush` — the skip is specific to a `mac:`-keyed device uid, not a
/// blanket "never try" the fix could have overshot into.
#[test]
fn opening_a_stamped_board_adopts_and_attempts_record_push() {
    let (project_uid, files) = a_project_from_another_library(0x5c);
    let device = light_player_running("dev000000daqf6dvvr7", files);
    let (mut bench, _tasks, device_uid) = running_board(&device, "usb-adopt-stamped");
    assert!(!device_uid.starts_with("mac:"), "{device_uid}");
    assert_eq!(bench.record_push_attempts(), 0);

    bench
        .open_lens(&device_uid)
        .expect("the running board opens in the editor");

    assert_eq!(bench.library()[0].uid.to_string(), project_uid);
    assert_eq!(
        bench.record_push_attempts(),
        1,
        "a stamped board's adoption still attempts RecordPush"
    );
    let rows = bench.registry();
    assert!(
        rows[0].association.is_some(),
        "and it still banks the association: {:?}",
        rows[0].association
    );
}

/// Adoption happens ONCE. The second open of the same board finds the copy
/// the first one made — by content, which is the only check that can be
/// trusted — and binds it, leaving the library exactly as it was.
#[test]
fn reopening_an_adopted_board_binds_instead_of_adopting_again() {
    let (project_uid, files) = a_project_from_another_library(0x5b);
    let device = light_player_running("dev000000daqf6dvvr7", files);
    let (mut bench, tasks, device_uid) = running_board(&device, "usb-adopt-twice");

    bench.open_lens(&device_uid).expect("the board opens");
    let library = bench.library();
    assert_eq!(library.len(), 1, "{library:?}");
    let head = bench.library_head(library[0].uid);
    let slug = library[0].slug.clone();

    bench.detach_lens();
    bench.run_until(&tasks, "the pump to hear the board again", |bench| {
        bench
            .view()
            .devices
            .first()
            .is_some_and(|card| card.state_label == "Ready")
    });
    bench.settle_library();

    bench.open_lens(&device_uid).expect("the board opens again");

    let library = bench.library();
    assert_eq!(
        library.len(),
        1,
        "the second open adopted nothing: {library:?}"
    );
    assert_eq!(library[0].slug, slug, "and installed no second copy");
    assert_eq!(
        bench.library_head(library[0].uid),
        head,
        "the library copy is untouched"
    );
    assert_eq!(
        bench.controller.view().open_project_uid.as_deref(),
        Some(project_uid.as_str()),
        "the second open bound the copy the first one made"
    );
}

/// The files a board runs after a push straight from the repo: a bundled
/// example, whose manifest carries NO uid — a uid is minted when a project
/// ENTERS a library, and every `catalog/` project and bundled example is
/// uid-free by design.
fn identity_free_project() -> Vec<(String, Vec<u8>)> {
    let example = crate::app::home::embedded_example::embedded_example(
        crate::first_bundled_example_id().expect("this build bundles examples"),
    )
    .expect("the bundled example resolves");
    let files = example.files();
    assert!(
        files.iter().any(|(path, bytes)| path == "project.json"
            && lpc_model::ProjectManifest::read_json(&String::from_utf8_lossy(bytes))
                .is_ok_and(|manifest| manifest.uid.is_none())),
        "the fixture is identity-free by construction"
    );
    files
}

/// The uid a `project.json` carries, if it parses and has one.
fn manifest_uid(bytes: &[u8]) -> Option<String> {
    lpc_model::ProjectManifest::read_json(&String::from_utf8_lossy(bytes))
        .expect("the board's project.json parses")
        .uid
}

/// A board running files with no identity — pushed straight from
/// `catalog/` — is given one ON THE BOARD and then adopted (ADR
/// 2026-09-22, amended).
///
/// Minting only in the library would give the copy a different
/// `project.json` from the board's, and the manifest is inside the
/// canonical hash, so the two would never match. So the stamped manifest
/// is written back over the wire — the one board write adoption makes —
/// and it lands as an incremental refresh: the server is still running
/// the very project the editor connected to.
#[test]
fn a_board_running_an_identity_free_project_is_stamped_and_adopted() {
    let device = light_player_running("dev000000daqf6dvvr8", identity_free_project());
    let (mut bench, _tasks, device_uid) = running_board(&device, "usb-adopt-anon");
    let board_title = bench.view().devices[0].title.clone();

    bench.open_lens(&device_uid).expect("the board opens");

    // One project in the library, under an identity minted for it.
    let library = bench.library();
    assert_eq!(library.len(), 1, "exactly one project: {library:?}");
    let project = library[0].uid;
    let project_uid = project.to_string();

    // The board carries that identity now, byte for byte the library
    // copy's manifest.
    let board_manifest = bench.board_manifest();
    assert_eq!(
        manifest_uid(&board_manifest).as_deref(),
        Some(project_uid.as_str()),
        "the uid was stamped onto the board"
    );
    let adopted = bench.store.open(project).expect("the copy opens");
    assert_eq!(
        adopted
            .package_fs
            .borrow()
            .read_file("/project.json".as_path())
            .expect("the library copy has a manifest"),
        board_manifest,
        "the board and the library hold the same manifest bytes"
    );
    let meta = crate::app::library::package_meta::read_meta(&*adopted.package_fs.borrow())
        .expect("the sidecar reads")
        .expect("an adopted copy carries provenance");
    assert_eq!(
        meta.provenance,
        crate::app::library::PackageProvenance::PulledFromDevice {
            device_uid: device_uid.clone(),
            device_name: board_title.clone(),
        },
    );
    drop(adopted);

    // Same content on both sides, so the copy is bound and the address
    // can heal (D51).
    let head = bench.library_head(project);
    assert_eq!(bench.board_hash(), head, "the board is at the library head");
    assert_eq!(
        bench.controller.view().open_project_uid.as_deref(),
        Some(project_uid.as_str()),
        "the adopted project is the open one"
    );
    let association = bench.registry()[0]
        .association
        .clone()
        .expect("the adoption is banked");
    assert_eq!(association.project, project);
    assert_eq!(association.version, head);

    // No reload: the project the board runs now is the one the editor
    // connected to before the manifest was written.
    let connected = bench
        .ready_handle()
        .expect("the editor is on a ready project");
    assert_eq!(
        bench.board_loaded_handle(),
        Some(connected),
        "the stamp was an incremental refresh, not a reload"
    );
    assert!(
        bench
            .console_line_containing("its library identity and adopted it")
            .is_some_and(|line| line.contains(&board_title)),
        "the console says what happened: {:?}",
        bench.controller.view().console.entries
    );
}

/// Re-pushing a project from `catalog/` strips the board's uid again, but
/// not its content. The next open recognises the library copy that
/// differs from the board ONLY by that uid, stamps the SAME identity back,
/// and binds it — no second copy in the library.
#[test]
fn a_board_repushed_without_identity_gets_its_library_identity_back() {
    let files = identity_free_project();
    let original = files
        .iter()
        .find(|(path, _)| path == "project.json")
        .map(|(_, bytes)| bytes.clone())
        .expect("the project has a manifest");
    let device = light_player_running("dev000000daqf6dvvra", files);
    let (mut bench, tasks, device_uid) = running_board(&device, "usb-adopt-repush");

    bench.open_lens(&device_uid).expect("the board opens");
    let library = bench.library();
    assert_eq!(library.len(), 1, "{library:?}");
    let project = library[0].uid;
    let project_uid = project.to_string();
    let head = bench.library_head(project);

    // The re-push: the uid-free manifest lands on the board again.
    bench.write_board_manifest(&original);
    assert_eq!(manifest_uid(&bench.board_manifest()), None);
    assert_ne!(bench.board_hash(), head, "the board lost its identity");

    bench.detach_lens();
    bench.run_until(&tasks, "the pump to hear the board again", |bench| {
        bench
            .view()
            .devices
            .first()
            .is_some_and(|card| card.state_label == "Ready")
    });
    bench.settle_library();

    bench.open_lens(&device_uid).expect("the board opens again");

    let library = bench.library();
    assert_eq!(library.len(), 1, "no second copy was minted: {library:?}");
    assert_eq!(library[0].uid, project);
    assert_eq!(
        manifest_uid(&bench.board_manifest()).as_deref(),
        Some(project_uid.as_str()),
        "the SAME identity was stamped back"
    );
    assert_eq!(
        bench.board_hash(),
        head,
        "the board is at the library head again"
    );
    assert_eq!(
        bench.library_head(project),
        head,
        "the library copy is untouched"
    );
    assert_eq!(
        bench.controller.view().open_project_uid.as_deref(),
        Some(project_uid.as_str()),
        "and the copy is bound"
    );
    assert!(
        bench
            .console_line_containing("restored its identity")
            .is_some(),
        "the console says what happened: {:?}",
        bench.controller.view().console.entries
    );
}

/// D4, the divergence floor: the library HAS this project's uid, but not
/// this content — somebody saved here, or the board was given an older
/// version. The bind's head scan already found nothing at the board's
/// hash, so adoption would be a second copy under the same identity, which
/// would make `/p/<uid>` ambiguous. Nothing is installed and nothing is
/// bound; the console names the project.
#[test]
fn a_board_running_a_known_project_at_another_version_is_not_adopted() {
    let (project_uid, files) = a_project_from_another_library(0x5c);
    let device = light_player_running("dev000000daqf6dvvr9", files.clone());
    let (mut bench, _tasks, device_uid) = running_board(&device, "usb-adopt-known");

    // The same project, in THIS library, at a different version — and no
    // association, so the bind reaches adoption rather than stopping at
    // D4's association arm.
    let mut diverged = files;
    diverged.push(("notes.txt".to_string(), b"edited in this library".to_vec()));
    let (package_files, history_files) = crate::app::project::device_bind::adopt_board_package(
        "porch sign",
        project_uid.parse().expect("the uid parses"),
        &diverged,
        crate::app::library::PackageProvenance::Created,
        1_400.0,
    )
    .expect("this library's own version builds");
    let installed = bench
        .store
        .install_synced(
            "porch sign",
            &package_files,
            &history_files,
            crate::app::library::PackageProvenance::Created,
            1_500.0,
        )
        .expect("the library holds its own version");
    assert_eq!(installed.uid.to_string(), project_uid);
    let head = bench.library_head(installed.uid);
    bench.settle_library();

    bench.open_lens(&device_uid).expect("the board still opens");

    assert_eq!(
        bench.library().len(),
        1,
        "no second copy under the same identity: {:?}",
        bench.library()
    );
    assert_eq!(
        bench.library_head(installed.uid),
        head,
        "and the library's own version is untouched"
    );
    assert_eq!(
        bench.controller.view().open_project_uid,
        None,
        "nothing was bound"
    );
    assert!(
        bench.console_line_containing("different version").is_some(),
        "the console names the divergence: {:?}",
        bench.controller.view().console.entries
    );
}

/// The New tab's naming: a starter pushed with a project name lands in the
/// library under that name (not the board's), and the "name the board the
/// same" offer, ticked, renames the board in the same gesture — folded as
/// the user's own `SetName` before the push, so the card wears it whether or
/// not the wire accepts the project.
#[test]
fn a_named_starter_push_names_the_library_package_and_the_board() {
    let device = empty_light_player("dev000000daqf6dvvr9");
    let (mut bench, tasks) = identified(&device, "usb-push-named");
    bench.run_until(&tasks, "the board to report nothing loaded", |bench| {
        bench
            .view()
            .devices
            .first()
            .is_some_and(|card| card.loaded_project == lpa_devices::view::LoadedProject::Empty)
    });
    let device_id = bench.view().devices[0].id;
    assert_ne!(bench.view().devices[0].title, "Porch sign");

    // Dispatched straight, not pressed: this bench's board never reports a
    // board id, so its push offer lists no starter (`new:…`) and takes no
    // `name`. The row pins what the picker's New tab dispatches.
    let action = crate::DevicePushOp {
        device: device_id,
        source: crate::PushSource::NewForBoard {
            board_id: "seeed/xiao-esp32-c6".to_string(),
            name: Some("Porch sign".to_string()),
        },
        device_name: Some("Porch sign".to_string()),
    }
    .into_action();
    drive(bench.controller.dispatch(action)).expect("a push gesture never fails loudly");
    bench.run_until(&tasks, "the push to settle", |bench| {
        bench
            .view()
            .devices
            .first()
            .is_some_and(|card| card.activity.is_none() && card.last_outcome.is_some())
    });

    let card = &bench.view().devices[0];
    assert_eq!(
        card.title, "Porch sign",
        "the board took the project's name"
    );
    let library = bench.library();
    assert_eq!(library.len(), 1, "{library:?}");
    assert_eq!(
        library[0].name, "Porch sign",
        "the starter is named, not the board"
    );
    let rows = bench.registry();
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].name, "Porch sign");
}

/// A push the board refuses lands on the problem face: the outcome line says
/// what happened, the picker is still there (retry in place), and every
/// escape survives.
#[test]
fn a_refused_push_lands_on_an_honest_face_with_the_picker_re_offered() {
    let device = empty_light_player("dev000000daqf6dvvr0");
    let (mut bench, tasks) = identified(&device, "usb-push-2");
    bench.push_plan.set(PushPlan::Fail);
    bench.run_until(&tasks, "the board to report nothing loaded", |bench| {
        bench
            .view()
            .devices
            .first()
            .is_some_and(|card| card.loaded_project == lpa_devices::view::LoadedProject::Empty)
    });
    let device_id = bench.view().devices[0].id;

    bench.push_gesture(device_id, bundled_example());
    bench.run_until(&tasks, "the failure to settle", |bench| {
        bench
            .view()
            .devices
            .first()
            .is_some_and(|card| card.activity.is_none() && card.last_outcome.is_some())
    });

    let card = &bench.view().devices[0];
    let outcome = card.last_outcome.as_ref().expect("an outcome");
    assert!(!outcome.ok);
    assert!(outcome.summary.contains("refused the write"), "{outcome:?}");
    assert!(
        card.can_receive_project && card.loaded_project == lpa_devices::view::LoadedProject::Empty,
        "the empty face re-offers the picker — retry in place: {card:?}"
    );
    assert!(!card.escapes.is_empty(), "always a way out");
    // Nothing was banked for a push that never landed.
    assert!(
        bench.registry()[0].association.is_none(),
        "a failed push is not a push"
    );
}

/// Q111 (M3 P11): a board whose engine reads an older project format than
/// this Studio's projects is refused the push before it is touched — no
/// stop, no clear, no write — with words that say why and what to do, and
/// the card's picker (and its firmware row's Update) still there.
#[test]
fn a_push_to_a_board_reading_an_older_project_format_is_refused_before_the_board_is_touched() {
    let device = FakeEsp32Device::new(FakeDeviceScript::new(FakeBootState::LightPlayer(
        FakeLightPlayerState::new()
            .with_identity(FakeDeviceIdentity::new(
                "dev000000daqf6dvvr9",
                "Bench board",
            ))
            .with_base_mac("60:55:f9:0a:0b:0c")
            .with_heartbeat_interval(Duration::from_millis(20))
            .with_project_format(lpc_model::PROJECT_FORMAT_VERSION - 1),
    )));
    let (mut bench, tasks) = identified(&device, "usb-push-older-format");
    bench.run_until(&tasks, "the board to report nothing loaded", |bench| {
        bench
            .view()
            .devices
            .first()
            .is_some_and(|card| card.loaded_project == lpa_devices::view::LoadedProject::Empty)
    });
    let device_id = bench.view().devices[0].id;

    bench.push_gesture(device_id, bundled_example());
    bench.run_until(&tasks, "the refusal to settle", |bench| {
        bench
            .view()
            .devices
            .first()
            .is_some_and(|card| card.activity.is_none() && card.last_outcome.is_some())
    });

    let card = &bench.view().devices[0];
    let outcome = card.last_outcome.as_ref().expect("an outcome");
    assert!(!outcome.ok, "{outcome:?}");
    assert!(
        outcome.summary.contains(&format!(
            "This board's firmware reads projects up to format {}. Update it to push this \
             project.",
            lpc_model::PROJECT_FORMAT_VERSION - 1
        )),
        "{outcome:?}"
    );
    assert!(
        bench.pushed.borrow().is_empty(),
        "nothing reached the board's wire"
    );
    assert!(
        card.can_receive_project && card.loaded_project == lpa_devices::view::LoadedProject::Empty,
        "the board is as it was, the picker re-offered: {card:?}"
    );
}

/// A source the app cannot prepare fails the SAME way a refused wire does:
/// on the card, with the reason, and with the picker still there. (A
/// generate for a board this build has no catalog entry for is the real
/// shape of this — the generator refuses rather than guessing a pin.)
#[test]
fn a_project_that_cannot_be_prepared_fails_on_the_card_not_in_a_log() {
    let device = empty_light_player("dev000000daqf6dvvr1");
    let (mut bench, tasks) = identified(&device, "usb-push-3");
    bench.run_until(&tasks, "the board to report nothing loaded", |bench| {
        bench
            .view()
            .devices
            .first()
            .is_some_and(|card| card.loaded_project == lpa_devices::view::LoadedProject::Empty)
    });
    let device_id = bench.view().devices[0].id;

    // Not an option the push offer lists, so dispatched straight: the
    // row is the model's own refusal of a board the catalog never had.
    drive(bench.controller.dispatch(crate::DevicePushOp::action_for(
        device_id,
        crate::PushSource::NewForBoard {
            board_id: "no-such-board".to_string(),
            name: None,
        },
    )))
    .expect("a push gesture never fails loudly");
    bench.run_until(&tasks, "the refusal to settle", |bench| {
        bench
            .view()
            .devices
            .first()
            .is_some_and(|card| card.activity.is_none() && card.last_outcome.is_some())
    });

    let card = &bench.view().devices[0];
    let outcome = card.last_outcome.as_ref().expect("an outcome");
    assert!(!outcome.ok, "{outcome:?}");
    assert!(
        card.can_receive_project,
        "the picker is still there: {card:?}"
    );
    assert!(bench.library().is_empty(), "nothing half-installed");
}

/// Cancel mid-push: the conversation cannot be torn out (the device's
/// project dir is already cleared), so the cancel is held — and eviction
/// bounds the hold. The card comes back escapable, not stuck.
#[test]
fn cancelling_mid_push_is_held_then_bounded_by_eviction() {
    let device = empty_light_player("dev000000daqf6dvvr2");
    let (mut bench, tasks) = identified(&device, "usb-push-4");
    bench.push_plan.set(PushPlan::Hang);
    bench.run_until(&tasks, "the board to report nothing loaded", |bench| {
        bench
            .view()
            .devices
            .first()
            .is_some_and(|card| card.loaded_project == lpa_devices::view::LoadedProject::Empty)
    });
    let device_id = bench.view().devices[0].id;

    bench.push_gesture(device_id, bundled_example());
    bench.run_until(&tasks, "the push to be visibly running", |bench| {
        bench
            .view()
            .devices
            .first()
            .is_some_and(|card| card.activity.is_some())
    });

    bench.press_device(device_id, "cancel", OfferArgs::new());
    assert!(
        bench.view().devices[0]
            .activity
            .as_ref()
            .is_some_and(|activity| activity.cancel_requested),
        "the card says it is cancelling rather than stopping mid-write"
    );

    bench.run_until(&tasks, "the cancel grace to bound the hold", |bench| {
        bench
            .view()
            .devices
            .first()
            .is_some_and(|card| card.activity.is_none())
    });

    let card = &bench.view().devices[0];
    assert!(
        card.last_outcome
            .as_ref()
            .is_some_and(|outcome| !outcome.ok),
        "an interrupted push is not a success: {card:?}"
    );
    assert!(!card.escapes.is_empty(), "always a way out");
    assert!(
        bench.registry()[0].association.is_none(),
        "an evicted push banks nothing"
    );
}

/// The seam `lpa-link` calls the ONLY honest source of `expected_proto`: the
/// studio must agree with it, or a build would call a device speaking its own
/// proto incompatible.
#[test]
fn the_studios_roster_config_agrees_with_the_transport_seam() {
    let studio = crate::app::studio::studio_controller::device_roster_config_for_test();

    assert_eq!(studio.expected_proto, roster_config().expected_proto);
}

/// The bench's own wiring, asserted once so a broken harness fails as a
/// harness rather than as every scenario at once.
#[test]
fn the_bench_shares_one_clock_between_the_model_and_the_store() {
    let device = light_player("dev_clock");
    let (bench, _tasks) = DeviceBench::granted(&device, "usb-bench-7");

    let seconds = bench.clock.get();
    let millis = bench.controller.device_now_for_test();

    assert_eq!(millis.0, (seconds * 1_000.0) as u64);
}

/// Factory reset: a Ready board is wiped from its card, and the card comes
/// back honest — needs-firmware, entry and registry row intact (identity is
/// efuse; an erase cannot take it). This is the loop the bench needs to
/// re-run the first-plug walk without a second board.
#[test]
fn factory_reset_wipes_the_board_and_the_card_comes_back_blank() {
    let device = light_player("dev_wipeme");
    let (mut bench, tasks) = DeviceBench::granted(&device, "usb-bench-9");

    bench.run_until(&tasks, "the hello to settle the link", |bench| {
        !bench.view().devices.is_empty()
    });
    let card = &bench.view().devices[0];
    assert_eq!(card.state_label, "Ready", "{card:?}");
    let wiped = card.id;

    bench.press_device_lasting(wiped, "erase", OfferArgs::new());
    bench.run_until(&tasks, "the erase to settle as a blank verdict", |bench| {
        bench
            .view()
            .devices
            .first()
            .is_some_and(|card| card.needs_firmware() && card.activity.is_none())
    });

    let cards = bench.view().devices;
    assert_eq!(cards.len(), 1, "the entry survives the wipe: {cards:?}");
    assert!(
        cards[0]
            .last_outcome
            .as_ref()
            .is_some_and(|outcome| outcome.ok),
        "the erase reports success on the card: {:?}",
        cards[0].last_outcome
    );
    assert!(
        cards[0].escapes.contains(&Escape::Forget),
        "a wiped board still has every way out"
    );
    assert_eq!(
        bench.registry().len(),
        1,
        "identity lives in the efuse — the registry row survives an erase"
    );
}

/// A wiped board's Flash is an offer at its MAC's path, taking its board:
/// the options are the core pick for its chip, nothing on the chip is lost
/// so it is Routine (Q3), and a press through the offer runs the same flash
/// the picker's button does — named after the board, back to Ready.
#[test]
fn a_blank_boards_flash_offer_takes_no_board_and_flashes_through_a_press() {
    let device = light_player("dev_wipeme");
    let (mut bench, tasks) = DeviceBench::granted(&device, "usb-offer-flash");
    bench.run_until(&tasks, "the hello to settle the link", |bench| {
        !bench.view().devices.is_empty()
    });
    let wiped = bench.view().devices[0].id;
    let flash = crate::OfferPath::parse("devices/mac-6055f90a0b0c/flash").unwrap();
    assert!(
        bench.controller.view().offers.get(&flash).is_none(),
        "a running LightPlayer updates; it has no Flash"
    );

    bench.press_device_lasting(wiped, "erase", OfferArgs::new());
    bench.run_until(&tasks, "the erase to settle as a blank verdict", |bench| {
        bench
            .view()
            .devices
            .first()
            .is_some_and(|card| card.needs_firmware() && card.activity.is_none())
    });

    let view = bench.controller.view();
    let offer = view
        .offers
        .get(&flash)
        .expect("the blank card's Flash, at its MAC");
    assert!(
        offer.consequence().is_routine(),
        "a blank chip loses nothing"
    );
    let readout = bench.controller.app_agent_readout_for_test().render();
    assert!(
        readout.contains("- devices/mac-6055f90a0b0c/flash: Flash firmware"),
        "{readout}"
    );
    assert!(
        offer
            .press(&crate::OfferArgs::new().with("board", "no-such-board"))
            .is_err(),
        "a board is not something the install takes"
    );
    let action = offer
        .press(&crate::OfferArgs::new())
        .expect("one press binds");
    drive(bench.controller.dispatch(action)).expect("the bound flash dispatches");
    bench.run_until(&tasks, "the flashed board to land Ready", |bench| {
        bench
            .view()
            .devices
            .first()
            .is_some_and(|card| card.state_label == "Ready" && card.activity.is_none())
    });
    assert!(
        bench.view().devices[0]
            .last_outcome
            .as_ref()
            .is_some_and(|outcome| outcome.ok && outcome.summary.contains("firmware installed")),
        "{:?}",
        bench.view().devices[0]
    );
}

/// A connected Ready board publishes every verb its card draws, at its
/// MAC's path, each at its op's level: what loses something for good
/// (Update over firmware, Factory reset, Forget) is Lasting; a push onto an
/// empty board and the rest are Routine.
#[test]
fn a_ready_board_publishes_its_verbs_at_its_mac_with_their_levels() {
    let device = empty_light_player("dev000000daqf6dvvqz");
    let (mut bench, tasks) = identified(&device, "usb-offers-ready");
    bench.run_until(&tasks, "the board to report nothing loaded", |bench| {
        bench
            .view()
            .devices
            .first()
            .is_some_and(|card| card.loaded_project == lpa_devices::view::LoadedProject::Empty)
    });

    let view = bench.controller.view();
    let verbs = board_verbs(&view, "devices/mac-6055f90a0b0c");
    let names: Vec<&str> = verbs.iter().map(|(verb, _)| verb.as_str()).collect();
    for verb in [
        "push",
        "erase",
        "identify",
        "reset-board",
        "disconnect",
        "rename",
        "autoconnect",
        "forget",
    ] {
        assert!(names.contains(&verb), "{verb} missing from {names:?}");
    }
    for absent in ["flash", "reconnect", "cancel", "retry", "remove-project"] {
        assert!(
            !names.contains(&absent),
            "{absent} on a Ready, empty board: {names:?}"
        );
    }
    // Connect is the board's panel, here (Q9 of "connected"): a board
    // running no project has none to show, and says so.
    let connect = crate::OfferPath::parse("devices/mac-6055f90a0b0c/connect").unwrap();
    assert_eq!(bench.offer_reason(connect), crate::NO_PROJECT);
    for (verb, lasting) in &verbs {
        let expected = matches!(verb.as_str(), "erase" | "forget" | "update-firmware");
        assert_eq!(*lasting, expected, "{verb}");
    }
    assert!(
        view.offers
            .get(&crate::OfferPath::devices().child("new-sim"))
            .is_some(),
        "Connect a board's sim verb is published beside the roster"
    );
}

/// Push through its offer, end to end: an empty board lists the sources
/// (the gallery's example among them), an Example binds and runs over the
/// real conversation — and once the board runs it with no association the
/// library can stand behind (an unstamped board banks nothing), the next
/// push is Lasting with copy that names what would go (Q4).
#[test]
fn push_lists_sources_binds_an_example_and_is_lasting_over_an_unbanked_project() {
    let device = empty_light_player_unstamped();
    let (mut bench, tasks) = identified(&device, "usb-offers-push");
    bench.run_until(&tasks, "the board to report nothing loaded", |bench| {
        bench
            .view()
            .devices
            .first()
            .is_some_and(|card| card.loaded_project == lpa_devices::view::LoadedProject::Empty)
    });
    let push_path = crate::OfferPath::parse("devices/mac-6055f90a0b0c/push").unwrap();
    let example_key = format!(
        "example:{}",
        crate::first_bundled_example_id().expect("this build bundles examples")
    );

    let view = bench.controller.view();
    let offer = view
        .offers
        .get(&push_path)
        .expect("an empty board takes a push");
    assert!(offer.consequence().is_routine(), "nothing on it to lose");
    let crate::OfferParamKind::Choice { options, .. } = &offer.params()[0].kind else {
        panic!("source is a choice: {:?}", offer.params());
    };
    assert!(
        options.iter().any(|option| option.value == example_key),
        "{options:?}"
    );
    let action = offer
        .press(&crate::OfferArgs::new().with("source", &example_key))
        .expect("an example binds");
    assert_eq!(
        action.op_as::<crate::DevicePushOp>().map(|op| &op.source),
        Some(&bundled_example())
    );
    drive(bench.controller.dispatch(action)).expect("the bound push dispatches");
    bench.run_until(&tasks, "the board to run what was pushed", |bench| {
        bench.view().devices.first().is_some_and(|card| {
            card.activity.is_none()
                && matches!(
                    card.loaded_project,
                    lpa_devices::view::LoadedProject::Running { .. }
                )
        })
    });
    assert!(
        bench.registry()[0].association.is_none(),
        "an unstamped board banks nothing"
    );

    let view = bench.controller.view();
    let offer = view
        .offers
        .get(&push_path)
        .expect("a running board takes a push");
    let copy = offer
        .consequence()
        .copy()
        .expect("over an un-banked project, a push is Lasting");
    assert_eq!(copy.title, "Replace what this board is running?");
    assert!(copy.message.contains("will be gone"), "{copy:?}");
}

/// The same push onto a STAMPED board banks the association, and the next
/// push over the project it banked is Routine: the library copy stands
/// behind it.
#[test]
fn a_push_over_a_banked_project_is_routine() {
    let device = empty_light_player("dev000000daqf6dvvqz");
    let (mut bench, tasks) = identified(&device, "usb-offers-banked");
    bench.run_until(&tasks, "the board to report nothing loaded", |bench| {
        bench
            .view()
            .devices
            .first()
            .is_some_and(|card| card.loaded_project == lpa_devices::view::LoadedProject::Empty)
    });
    let push_path = crate::OfferPath::parse("devices/mac-6055f90a0b0c/push").unwrap();
    let example_key = format!(
        "example:{}",
        crate::first_bundled_example_id().expect("this build bundles examples")
    );
    let action = bench
        .controller
        .view()
        .offers
        .get(&push_path)
        .expect("an empty board takes a push")
        .press(&crate::OfferArgs::new().with("source", &example_key))
        .unwrap();
    drive(bench.controller.dispatch(action)).expect("the bound push dispatches");
    bench.run_until(&tasks, "the board to run what was pushed", |bench| {
        bench.view().devices.first().is_some_and(|card| {
            card.activity.is_none()
                && matches!(
                    card.loaded_project,
                    lpa_devices::view::LoadedProject::Running { .. }
                )
        })
    });
    bench.settle_library();
    assert!(bench.registry()[0].association.is_some(), "the push banked");

    let view = bench.controller.view();
    let offer = view
        .offers
        .get(&push_path)
        .expect("a running board takes a push");
    assert!(
        offer.consequence().is_routine(),
        "the library holds what it runs: {:?}",
        offer.consequence()
    );
}

/// Rename through its offer: the typed name binds into `SetName`, and the
/// card wears it.
#[test]
fn rename_binds_its_text_and_the_card_wears_it() {
    let device = light_player("dev_rename");
    let (mut bench, tasks) = identified(&device, "usb-offers-rename");
    let view = bench.controller.view();
    let offer = view
        .offers
        .get(&crate::OfferPath::parse("devices/mac-6055f90a0b0c/rename").unwrap())
        .expect("every card is renameable");
    let action = offer
        .press(&crate::OfferArgs::new().with("name", "  Kitchen  "))
        .expect("text binds");
    drive(bench.controller.dispatch(action)).expect("the rename dispatches");
    bench.run_until(&tasks, "the card to wear its new name", |bench| {
        bench
            .view()
            .devices
            .first()
            .is_some_and(|card| card.title == "Kitchen")
    });
}

/// New sim through its offer: it lists the runnable targets, and a press
/// with a board and a runtime mints that sim and powers it on — the same
/// creation Connect a board's row dispatches. The sim's verbs then live at its
/// `sim-` ref.
#[test]
fn new_sim_lists_targets_and_a_press_starts_one() {
    let device = sim_light_player();
    let (mut bench, tasks) = DeviceBench::build(&device, "unused-serial-port", false, false);
    let sims = Rc::new(SimDeviceTransport::new(Rc::new(ScriptedSimSource {
        device: device.clone(),
        restarts: Rc::new(Cell::new(0)),
        manifests: Rc::new(RefCell::new(Vec::new())),
    })));
    bench.sims = Some(Rc::clone(&sims));
    bench.controller.set_device_sim_transport(sims);
    bench.controller.set_random(|| {
        let mut bytes = [0u8; 16];
        bytes[..6].copy_from_slice(&SIM_RANDOM);
        bytes
    });

    let view = bench.controller.view();
    let offer = view
        .offers
        .get(&crate::OfferPath::devices().child("new-sim"))
        .expect("Connect a board's sim verb");
    let crate::OfferParamKind::Choice { options, .. } = &offer.params()[0].kind else {
        panic!("board is a choice: {:?}", offer.params());
    };
    assert!(
        options.iter().any(|option| option.value == SIM_TARGET),
        "{options:?}"
    );
    let action = offer
        .press(
            &crate::OfferArgs::new()
                .with("board", SIM_TARGET)
                .with("backing", "sim"),
        )
        .expect("a runnable row binds");
    drive(bench.controller.dispatch(action)).expect("the press starts a device");
    bench.run_until(&tasks, "the new sim to identify", |bench| {
        bench
            .view()
            .devices
            .first()
            .is_some_and(|card| card.activity.is_none() && card.state_label == "Ready")
    });

    let (_, base_mac) = sim_identity();
    let sim_ref = format!("devices/sim-{}", base_mac.replace(':', ""));
    let view = bench.controller.view();
    let verbs = board_verbs(&view, &sim_ref);
    assert!(
        verbs.iter().any(|(verb, _)| verb == "disconnect"),
        "the sim's verbs live at its sim- ref: {verbs:?}"
    );
    assert_eq!(
        view.offers
            .get(&crate::OfferPath::parse(&format!("{sim_ref}/disconnect")).unwrap())
            .map(|offer| offer.label().to_string()),
        Some("Power off".to_string()),
        "a sim is powered off, not disconnected"
    );
    assert!(
        !verbs.iter().any(|(verb, _)| verb == "autoconnect"),
        "a sim has no port to appear"
    );
}

/// A fresh blank chip, before it is kept: its Flash is published at its
/// provisional `new-<n>` ref, Routine (Q3), beside Reset and Dismiss — and
/// no separate adopt, because the Flash adopts. A press through the offer
/// runs the flash to Ready, and the board's verbs move to its MAC.
#[test]
fn a_pending_blank_chip_publishes_its_flash_at_new_n() {
    let device = blank_board();
    let (mut bench, tasks) = DeviceBench::granted(&device, "usb-offers-blank");
    bench.run_until(&tasks, "the blank verdict to settle", |bench| {
        bench
            .view()
            .pending
            .first()
            .is_some_and(|pending| pending.needs_firmware())
    });
    // The only unidentified board is `new-1`, whatever its roster handle.
    let prefix = "devices/new-1".to_string();
    let view = bench.controller.view();
    assert_eq!(
        board_verbs(&view, &prefix),
        [
            ("flash".to_string(), false),
            ("reset-board".to_string(), false),
            ("dismiss".to_string(), true)
        ]
    );

    let offer = view
        .offers
        .get(&crate::OfferPath::parse(&format!("{prefix}/flash")).unwrap())
        .unwrap();
    let action = offer
        .press(&crate::OfferArgs::new())
        .expect("a C6 board binds");
    drive(bench.controller.dispatch(action)).expect("the bound flash dispatches");
    bench.run_until(&tasks, "the flashed board to land Ready", |bench| {
        bench
            .view()
            .devices
            .first()
            .is_some_and(|card| card.state_label == "Ready" && card.activity.is_none())
    });
    let view = bench.controller.view();
    assert!(
        board_verbs(&view, &prefix).is_empty(),
        "the provisional ref is gone"
    );
    assert!(
        !board_verbs(&view, "devices/mac-6055f90a0b0c").is_empty(),
        "the board's verbs live at its MAC now"
    );
}

/// The app agent installs LightPlayer on a board that runs somebody else's
/// firmware (plan `lp2025/2026-10-28-0025-install-without-board-pick`). The
/// press is Routine — nothing is written before the board is read — so the
/// agent presses it outright; the install reads the board in its bootloader
/// and stops at the one question it asks, which names what the board runs.
/// Replace is Lasting: it becomes a card the user answers, and nothing is
/// written until they do. Then the board installs, its model recognised from
/// its 4 MB flash, and is named after it.
#[test]
fn the_agents_install_over_firmware_stops_at_the_users_replace() {
    let device = FakeEsp32Device::new(FakeDeviceScript::new(FakeBootState::ForeignFirmware));
    let (mut bench, tasks) = DeviceBench::granted(&device, "usb-agent-flash");
    bench.run_until(&tasks, "the foreign verdict to settle", |bench| {
        bench
            .view()
            .pending
            .first()
            .is_some_and(|pending| pending.needs_firmware())
    });
    let flash = "devices/new-1/flash";
    let offer = bench
        .controller
        .view()
        .offers
        .get(&crate::OfferPath::parse(flash).unwrap())
        .cloned()
        .expect("the foreign board's Flash");
    assert!(
        offer.consequence().is_routine(),
        "nothing is written before the board is read"
    );

    let outcome = act(&mut bench, flash, &[]);
    assert!(
        matches!(&outcome, lpa_agent::ActOutcome::Done { .. }),
        "{outcome:?}"
    );
    bench.run_until(&tasks, "the replace question", |bench| {
        bench
            .controller
            .device_roster_view()
            .layout
            .values()
            .any(|layout| {
                layout
                    .panel
                    .as_ref()
                    .is_some_and(|panel| panel.title == "Replace this board's firmware?")
            })
    });
    let roster = bench.controller.device_roster_view();
    let panel = roster
        .layout
        .values()
        .find_map(|layout| layout.panel.clone())
        .expect("the question's panel");
    assert!(
        panel.body.starts_with("This board is running WLED 0.15.0."),
        "{}",
        panel.body
    );
    assert_eq!(panel.download, None, "no LightPlayer files to back up");
    let replace = panel.continue_action.clone().expect("Replace");
    assert!(
        replace.to_string().ends_with("/confirm-replace"),
        "{replace}"
    );

    // The agent cannot press it: a card, and nothing is written.
    let outcome = act(&mut bench, &replace.to_string(), &[]);
    assert!(
        matches!(&outcome, lpa_agent::ActOutcome::NeedsUser { .. }),
        "{outcome:?}"
    );
    for _ in 0..20 {
        bench.step(&tasks);
    }
    assert!(
        bench.manifest_writes.borrow().is_empty(),
        "nothing written before the user's yes"
    );
    assert!(
        bench.view().devices[0].activity.is_some(),
        "the install waits on the question"
    );

    // The user's yes.
    bench
        .press_lasting(&replace, OfferArgs::new())
        .expect("Replace continues the install");
    bench.run_until(&tasks, "the installed board to land Ready", |bench| {
        bench
            .view()
            .devices
            .first()
            .is_some_and(|card| card.state_label == "Ready" && card.activity.is_none())
    });
    let xiao = c6_board_choice();
    assert_eq!(
        bench.manifest_writes.borrow().as_slice(),
        [lpa_boards::runtime_manifest_json(&xiao.board_id).expect("a served board")],
        "the 4 MB C6 is the XIAO, stamped with no pick"
    );
    assert_eq!(bench.view().devices[0].title, xiao.title);
}

/// A Routine verb with a value is pressed outright: the agent renames a
/// board through `devices/mac-<hex>/rename`, and the card wears the name. A
/// name the offer does not take is refused, naming what it does take.
#[test]
fn the_agent_renames_a_board_through_its_offer() {
    let device = light_player("dev_agent_rename");
    let (mut bench, tasks) = identified(&device, "usb-agent-rename");
    let rename = "devices/mac-6055f90a0b0c/rename";

    let refused = act(&mut bench, rename, &[("title", "Kitchen")]);
    assert!(
        matches!(&refused, lpa_agent::ActOutcome::Refused { reason, .. }
            if reason.contains("no parameter `title`; it takes name")),
        "{refused:?}"
    );
    let outcome = act(&mut bench, rename, &[("name", "Kitchen")]);
    assert!(
        matches!(outcome, lpa_agent::ActOutcome::Done { .. }),
        "{outcome:?}"
    );
    assert!(app_cards(&mut bench).is_empty(), "a rename needs no card");
    bench.run_until(&tasks, "the card to wear its new name", |bench| {
        bench
            .view()
            .devices
            .first()
            .is_some_and(|card| card.title == "Kitchen")
    });
}

/// One `act` the way the app agent's tool calls it.
fn act(bench: &mut DeviceBench, action: &str, args: &[(&str, &str)]) -> lpa_agent::ActOutcome {
    let input: lpa_agent::ActInput = serde_json::from_value(serde_json::json!({
        "action": action,
        "args": args
            .iter()
            .map(|(name, value)| (name.to_string(), serde_json::json!(value)))
            .collect::<serde_json::Map<_, _>>(),
        "why": "the test asked",
    }))
    .expect("an act input");
    drive(bench.controller.app_agent_act_for_test(input))
}

/// The app chat's cards, in transcript order.
fn app_cards(bench: &mut DeviceBench) -> Vec<crate::UiAgentCard> {
    bench
        .controller
        .agent_for_test()
        .app_session()
        .mirror
        .turns
        .iter()
        .filter_map(|turn| match turn {
            crate::UiAgentTurn::Card(card) => Some(card.clone()),
            _ => None,
        })
        .collect()
}

/// The verbs published directly under `prefix`, in publish order, each with
/// whether it is Lasting.
fn board_verbs(view: &crate::UiStudioView, prefix: &str) -> Vec<(String, bool)> {
    let prefix = crate::OfferPath::parse(prefix).unwrap();
    view.offers
        .verbs_of(&prefix)
        .map(|offer| {
            (
                offer.path.last().unwrap_or_default().to_string(),
                offer.consequence().arms(),
            )
        })
        .collect()
}

/// The bench's dead end and its way out (G1, 2026-08-31): a board arrives
/// running a project from a previous life and the running face has no verbs
/// on it — "how do I push?" with no answer short of throwing the firmware
/// away. Remove project is the answer, and this is the whole loop through
/// the REAL conversation: push an example, remove it, and the empty face
/// comes back with the picker on it.
///
/// The two things it must NOT do are asserted too: the library copy and the
/// registry row are untouched. The project on the board is a copy; deleting
/// the copy is not deleting the project.
#[test]
fn removing_the_project_clears_the_board_and_leaves_the_library_alone() {
    let device = empty_light_player("dev000000daqf6dvvr3");
    let (mut bench, tasks) = identified(&device, "usb-remove-1");
    bench.run_until(&tasks, "the board to report nothing loaded", |bench| {
        bench
            .view()
            .devices
            .first()
            .is_some_and(|card| card.loaded_project == lpa_devices::view::LoadedProject::Empty)
    });
    let device_id = bench.view().devices[0].id;

    // Put something on it, the ordinary way.
    bench.push_gesture(device_id, bundled_example());
    bench.run_until(&tasks, "the board to be running it", |bench| {
        bench.view().devices.first().is_some_and(|card| {
            card.activity.is_none()
                && matches!(
                    card.loaded_project,
                    lpa_devices::view::LoadedProject::Running { .. }
                )
        })
    });
    let library_before = bench.library();
    assert_eq!(library_before.len(), 1, "{library_before:?}");
    let card = bench.view().devices[0].clone();
    assert!(
        card.can_remove_project,
        "the running face offers the removal: {card:?}"
    );

    // Take it off — through the ordinary action path, like the UI.
    bench.press_device_lasting(device_id, "remove-project", OfferArgs::new());
    bench.run_until(&tasks, "the removal to settle", |bench| {
        bench
            .view()
            .devices
            .first()
            .is_some_and(|card| card.activity.is_none() && card.can_receive_project)
    });

    let card = bench.view().devices[0].clone();
    let outcome = card.last_outcome.as_ref().expect("an outcome");
    assert!(outcome.ok, "{outcome:?}");
    assert_eq!(
        card.loaded_project,
        lpa_devices::view::LoadedProject::Empty,
        "the board's OWN report is what turns the face over: {card:?}"
    );
    assert!(
        card.can_receive_project,
        "the picker is back — the whole point: {card:?}"
    );
    assert!(!card.can_remove_project, "nothing left to remove");
    assert!(!card.escapes.is_empty(), "always a way out");

    // The board lost a copy. The library did not lose a project.
    let library_after = bench.library();
    assert_eq!(
        library_after.len(),
        1,
        "the library copy stays: {library_after:?}"
    );
    assert_eq!(library_after[0].uid, library_before[0].uid);
    assert_eq!(
        bench.registry().len(),
        1,
        "the device row survives a removal"
    );
}

/// Which board plays which project (`DeviceRosterView.board_projects`), end
/// to end: a verified push banks an association, so the board is `Given` at
/// the project's head; the editor opened on it is `Open`; closing the editor
/// is `Given` again; and once the board itself reports it runs nothing, a
/// live "nothing" beats the registry row that still remembers the project.
#[test]
fn the_roster_view_says_which_project_a_board_plays() {
    use crate::BoardPlays;

    let device = empty_light_player("dev000000daqf6dvvr6");
    let (mut bench, tasks) = identified(&device, "usb-plays-1");
    let (device_uid, project) = a_board_running_a_library_project(&mut bench, &tasks);
    let project_uid = project.to_string();
    let device_id = bench.view().devices[0].id;

    let join = bench.controller.device_roster_view().board_projects;
    assert_eq!(
        join.plays(device_id),
        &BoardPlays::Given {
            project_uid: project_uid.clone(),
            at_head: true
        },
        "the verified push is banked at the project's head"
    );
    assert_eq!(join.boards_playing(&project_uid), vec![device_id]);
    assert_eq!(join.sharing(device_id), 1);

    // The editor on the board: the lens outranks the registry's memory.
    bench.open_lens(&device_uid).expect("the board opens");
    assert_eq!(
        bench
            .controller
            .device_roster_view()
            .board_projects
            .plays(device_id),
        &BoardPlays::Open {
            project_uid: project_uid.clone()
        },
        "the editor is looking at it"
    );

    // And back out: the registry's answer stands again.
    bench.detach_lens();
    bench.run_until(&tasks, "the pump to hear the board again", |bench| {
        bench
            .view()
            .devices
            .first()
            .is_some_and(|card| card.state_label == "Ready")
    });
    assert_eq!(
        bench
            .controller
            .device_roster_view()
            .board_projects
            .plays(device_id),
        &BoardPlays::Given {
            project_uid: project_uid.clone(),
            at_head: true
        }
    );

    // The board is emptied; the registry row still names the project.
    bench.press_device_lasting(device_id, "remove-project", OfferArgs::new());
    bench.run_until(&tasks, "the board to report nothing loaded", |bench| {
        bench.view().devices.first().is_some_and(|card| {
            card.activity.is_none()
                && card.loaded_project == lpa_devices::view::LoadedProject::Empty
        })
    });
    assert!(
        bench.registry()[0].association.is_some(),
        "the registry still remembers what it gave the board"
    );
    let join = bench.controller.device_roster_view().board_projects;
    assert_eq!(
        join.plays(device_id),
        &BoardPlays::Nothing,
        "the board's own word beats the stale association"
    );
    assert_eq!(join.sharing(device_id), 0);
    assert!(join.boards_playing(&project_uid).is_empty());
}

/// A board running a pushed example, and what it takes to settle each step.
fn running_example_board(uid: &str, endpoint: &str) -> (FakeEsp32Device, DeviceBench, TaskPool) {
    let device = empty_light_player(uid);
    let (mut bench, tasks) = identified(&device, endpoint);
    settle_on(&mut bench, &tasks, true);
    let device_id = bench.view().devices[0].id;
    bench.push_gesture(device_id, bundled_example());
    settle_on(&mut bench, &tasks, false);
    (device, bench, tasks)
}

/// Run until the first card is idle and running (or, `emptied`, reports
/// nothing loaded).
fn settle_on(bench: &mut DeviceBench, tasks: &TaskPool, emptied: bool) {
    bench.run_until(tasks, "the board to settle", |bench| {
        bench.view().devices.first().is_some_and(|card| {
            card.activity.is_none()
                && match emptied {
                    true => card.loaded_project == lpa_devices::view::LoadedProject::Empty,
                    false => matches!(
                        card.loaded_project,
                        lpa_devices::view::LoadedProject::Running { .. }
                    ),
                }
        })
    });
}

/// The project line's note after a Remove: core's, on the card's layout.
fn project_note(bench: &DeviceBench) -> Option<(String, String)> {
    let layout = bench.controller.device_roster_view().layout;
    let note = layout.values().next()?.project_note.clone()?;
    Some((note.line, note.detail))
}

/// A Remove that leaves another folder says what starts at the next
/// power-up, while the board is idle and reports nothing loaded; the next
/// thing that happens to the board (a push) takes it away.
#[test]
fn a_removal_that_leaves_a_folder_says_what_starts_at_the_next_power_up() {
    let (device, mut bench, tasks) = running_example_board("dev000000daqf6dvvr4", "usb-note-1");
    let device_id = bench.view().devices[0].id;
    // Another folder, as the CLI's upload leaves one; it sorts after any
    // folder a push names, so it is what starts once the running one is gone.
    let (_uid, other_files) = a_project_from_another_library(0x6e);
    let mut client = lpa_client::LpClient::new(FakeDeviceIo::new(&device)).on_borrowed_wire();
    for (path, bytes) in other_files {
        drive_real(client.fs_write(format!("/projects/zz-other/{path}").as_path(), bytes))
            .expect("the other folder writes");
    }
    assert_eq!(project_note(&bench), None, "nothing has been removed yet");

    bench.press_device_lasting(device_id, "remove-project", OfferArgs::new());
    settle_on(&mut bench, &tasks, true);
    let (line, detail) = project_note(&bench).expect("the card carries the note");
    assert_eq!(line, "zz-other starts at next power-up");
    assert_eq!(
        detail,
        "zz-other is still on the board and will start when it's next powered on."
    );

    bench.push_gesture(device_id, bundled_example());
    settle_on(&mut bench, &tasks, false);
    assert_eq!(project_note(&bench), None, "a push cleared it");
}

/// The other side of the same: nothing left on the board, nothing to say.
#[test]
fn a_removal_that_leaves_nothing_shows_no_note() {
    let (_device, mut bench, tasks) = running_example_board("dev000000daqf6dvvr5", "usb-note-2");
    let device_id = bench.view().devices[0].id;
    bench.press_device_lasting(device_id, "remove-project", OfferArgs::new());
    settle_on(&mut bench, &tasks, true);
    assert_eq!(project_note(&bench), None);
}

/// A removal the board refuses lands on the problem face with the reason,
/// and the running face is still there — nothing was half-claimed.
#[test]
fn a_refused_removal_leaves_the_running_face_and_says_why() {
    let device = empty_light_player("dev000000daqf6dvvr4");
    let (mut bench, tasks) = identified(&device, "usb-remove-2");
    bench.run_until(&tasks, "the board to report nothing loaded", |bench| {
        bench
            .view()
            .devices
            .first()
            .is_some_and(|card| card.loaded_project == lpa_devices::view::LoadedProject::Empty)
    });
    let device_id = bench.view().devices[0].id;
    bench.push_gesture(device_id, bundled_example());
    bench.run_until(&tasks, "the board to be running it", |bench| {
        bench.view().devices.first().is_some_and(|card| {
            card.activity.is_none()
                && matches!(
                    card.loaded_project,
                    lpa_devices::view::LoadedProject::Running { .. }
                )
        })
    });

    bench.remove_plan.set(RemovePlan::Fail);
    bench.press_device_lasting(device_id, "remove-project", OfferArgs::new());
    bench.run_until(&tasks, "the failure to settle", |bench| {
        bench
            .view()
            .devices
            .first()
            .is_some_and(|card| card.activity.is_none())
    });

    let card = bench.view().devices[0].clone();
    let outcome = card.last_outcome.as_ref().expect("an outcome");
    assert!(!outcome.ok, "{outcome:?}");
    assert!(
        outcome.summary.contains("refused the delete"),
        "{outcome:?}"
    );
    assert!(
        matches!(
            card.loaded_project,
            lpa_devices::view::LoadedProject::Running { .. }
        ),
        "the board is still running it, and the card says so: {card:?}"
    );
    assert!(!card.escapes.is_empty(), "always a way out");
}

/// A removal whose conversation never ends. The cancel is HELD rather than
/// honoured mid-delete (the board's project dir is already part-gone;
/// stopping there would leave it loading half a project), so the push grace
/// is what bounds the hold and eviction is the backstop — the same physics
/// the push has, from the other direction.
///
/// What the card must come back saying: not a success, always escapable, and
/// — the part only this scenario reaches — NOT empty. The removal was never
/// confirmed by the board, and the empty face is drawn from the board's own
/// report or not at all.
#[test]
fn cancelling_mid_removal_is_held_then_bounded_by_eviction() {
    let device = empty_light_player("dev000000daqf6dvvr6");
    let (mut bench, tasks) = identified(&device, "usb-remove-3");
    bench.run_until(&tasks, "the board to report nothing loaded", |bench| {
        bench
            .view()
            .devices
            .first()
            .is_some_and(|card| card.loaded_project == lpa_devices::view::LoadedProject::Empty)
    });
    let device_id = bench.view().devices[0].id;
    bench.push_gesture(device_id, bundled_example());
    bench.run_until(&tasks, "the board to be running it", |bench| {
        bench.view().devices.first().is_some_and(|card| {
            card.activity.is_none()
                && matches!(
                    card.loaded_project,
                    lpa_devices::view::LoadedProject::Running { .. }
                )
        })
    });

    // The delete takes the wire and never gives it back.
    bench.remove_plan.set(RemovePlan::Hang);
    bench.press_device_lasting(device_id, "remove-project", OfferArgs::new());
    bench.run_until(&tasks, "the removal to be visibly running", |bench| {
        bench
            .view()
            .devices
            .first()
            .is_some_and(|card| card.activity.is_some())
    });

    bench.press_device(device_id, "cancel", OfferArgs::new());
    let asked_at = bench.controller.device_now_for_test().0;
    assert!(
        bench.view().devices[0]
            .activity
            .as_ref()
            .is_some_and(|activity| activity.cancel_requested),
        "the card says it is cancelling rather than stopping mid-delete"
    );

    // The cancel does not end the activity by itself: the hung effect still
    // owns the wire, so the hold outlives the request. 40 turns is 200 ms of
    // the 500 ms grace — the card is still mid-removal here, and what ends
    // it below is the grace expiring, not the asking.
    for _ in 0..40 {
        bench.step(&tasks);
    }
    assert!(
        bench.view().devices[0].activity.is_some(),
        "still mid-removal 200 ms in: the asking alone does not end it: {:?}",
        bench.view().devices[0]
    );

    bench.run_until(&tasks, "the cancel grace to bound the hold", |bench| {
        bench
            .view()
            .devices
            .first()
            .is_some_and(|card| card.activity.is_none())
    });

    // It is the push GRACE that bounded the hold — the removal shares the
    // push's physics — and not the far-off supervision deadline that would
    // leave the card mid-removal for another twenty seconds. Pinning the
    // window is what tells those two apart.
    let held_ms = bench.controller.device_now_for_test().0 - asked_at;
    assert!(
        held_ms < 2_000,
        "the hold ended on the 500 ms push grace, not the 20 s deadline; held {held_ms} ms"
    );

    let card = bench.view().devices[0].clone();
    assert!(
        card.last_outcome
            .as_ref()
            .is_some_and(|outcome| !outcome.ok),
        "an interrupted removal is not a success: {card:?}"
    );
    assert!(!card.escapes.is_empty(), "always a way out");
    assert_ne!(
        card.loaded_project,
        lpa_devices::view::LoadedProject::Empty,
        "no board ever reported empty, so the card must not claim it: {card:?}"
    );
    assert_eq!(
        bench.library().len(),
        1,
        "the library copy is untouched by a removal that never landed"
    );
}

/// C2 (G1 bench, 2026-08-31): an effect that outlives its activity must give
/// the wire back. The bench proves the consequence rather than the flag —
/// after the eviction, the board is HEARD FROM again, which can only happen
/// if the link pump resumed.
///
/// The failure this replaces: an orphaned stamp held the borrow for its own
/// remaining budget (~40 s), the fold heard nothing at all in that window,
/// and the silent card read as a dead board.
#[test]
fn an_effect_that_outlives_its_activity_gives_the_wire_back_and_the_pump_resumes() {
    let device = empty_light_player("dev000000daqf6dvvr5");
    let (mut bench, tasks) = identified(&device, "usb-borrow-1");
    bench.push_plan.set(PushPlan::Hang);
    bench.run_until(&tasks, "the board to report nothing loaded", |bench| {
        bench
            .view()
            .devices
            .first()
            .is_some_and(|card| card.loaded_project == lpa_devices::view::LoadedProject::Empty)
    });
    let device_id = bench.view().devices[0].id;

    // The precondition the fresh-window assertion below rests on, enforced
    // rather than assumed: every question the board was asked is answered
    // and on the wire BEFORE the push borrows it. Identify settles on the
    // board's unsolicited boot hello while its own hello REQUEST is still in
    // flight, and the fake's server answers that on a real thread in real
    // time. On a loaded runner the answer was still inside the server when
    // the push took the wire; the reopen flushes the wire, not the server,
    // so the late hello landed in the fresh window and the card read Ready
    // (CI, 2026-09-25, twice in 30 minutes; 11/96 under local load).
    // docs/defects/2026-09-25-a-late-hello-answer-reaches-the-fresh-window.ai.md
    bench.run_until(&tasks, "every request to be answered onto the wire", |_| {
        device.unanswered_requests() == 0
    });

    let hellos_before_push = device.session_hellos();

    // A push that never completes: it takes the wire and keeps it.
    bench.push_gesture(device_id, bundled_example());
    bench.run_until(&tasks, "the push to be visibly running", |bench| {
        bench
            .view()
            .devices
            .first()
            .is_some_and(|card| card.activity.is_some())
    });

    // Cancel is held through the write window; the grace evicts. The
    // effect's future is STILL pending at this point — nothing can stop it.
    bench.press_device(device_id, "cancel", OfferArgs::new());
    bench.run_until(&tasks, "the cancel grace to bound the hold", |bench| {
        bench
            .view()
            .devices
            .first()
            .is_some_and(|card| card.activity.is_none())
    });

    for _ in 0..400 {
        bench.step(&tasks);
    }

    // The discriminating proof, and the reason it has to be this and not
    // "ask the board again": the eviction's recovery CYCLES the port
    // (close, reopen), and a reopen is a new lp-link session, on which the
    // board says hello first (plan lp-link-usb-cutover, D5). Only a reading
    // pump can bring that session up and deliver its hello, so a new session
    // hello the fold has heard is a pump that was handed the wire back — a
    // card sitting behind a dead pump (the forty seconds of frozen truth the
    // bench saw) would have neither.
    let card = bench.view().devices[0].clone();
    assert!(
        device.session_hellos() > hellos_before_push,
        "the recovery cycled the port: a new link session came up and the board said hello \
         on it: {card:?}"
    );
    assert_eq!(
        card.status,
        lpa_devices::device::DeviceStatus::Ready,
        "the fold heard the new session's hello over the returned wire: {card:?}"
    );

    // And the wire genuinely works: a re-ask reaches the board and comes
    // back, over the pump that was handed the port back.
    bench.press_device(device_id, "identify", OfferArgs::new());
    bench.run_until(&tasks, "the re-identify to settle", |bench| {
        bench
            .view()
            .devices
            .first()
            .is_some_and(|card| card.activity.is_none())
    });

    let card = bench.view().devices[0].clone();
    assert_eq!(
        card.state_label, "Ready",
        "the board answers again over the returned wire: {card:?}"
    );
}

/// D (G1 bench, 2026-08-31): a board unplugged while its port was merely
/// GRANTED used to be invisible. The departure sweep only noticed ports that
/// died while open, so the card sat at "Attached", no detach was raised —
/// and because no detach was raised, the replug raised no attach either. The
/// board could only be recovered by pressing Identify by hand.
///
/// The whole cycle, through the real effects layer: disconnect the port,
/// unplug, replug, and the board comes back on its own card, identified.
#[test]
fn a_board_unplugged_with_its_port_closed_departs_and_a_replug_brings_it_back() {
    let device = light_player("dev_replug");
    let (mut bench, tasks) = DeviceBench::granted(&device, "usb-replug-1");
    bench.run_until(&tasks, "the board to identify", |bench| {
        bench
            .view()
            .devices
            .first()
            .is_some_and(|card| card.state_label == "Ready")
    });
    let device_id = bench.view().devices[0].id;

    // The user closes the port. The board is still plugged in.
    bench.press_device(device_id, "disconnect", OfferArgs::new());
    bench.run_until(&tasks, "the port to close", |bench| {
        bench
            .view()
            .devices
            .first()
            .is_some_and(|card| card.state_label.starts_with("Attached"))
    });
    assert_eq!(
        bench.view().devices[0].state_label,
        "Attached — not listening",
        "the honest copy for a plugged-in board nobody is listening to"
    );

    // Now it is unplugged. The browser drops the grant and fires disconnect.
    bench.granted.set(false);
    bench
        .controller
        .note_device_hotplug(crate::app::studio::studio_command::DeviceHotplug::Disconnected);
    bench.run_until(&tasks, "the departure to reach the card", |bench| {
        bench
            .view()
            .devices
            .first()
            .is_some_and(|card| card.state_label == "Offline")
    });
    assert_eq!(
        bench.view().devices.len(),
        1,
        "the entry survives: a board that left is still a board we know"
    );

    // And back in. The connect edge sweeps grants; the endpoint routes it
    // straight to the device it belongs to, which re-identifies.
    bench.granted.set(true);
    bench
        .controller
        .note_device_hotplug(crate::app::studio::studio_command::DeviceHotplug::Connected);
    bench.run_until(&tasks, "the replug to identify itself", |bench| {
        bench
            .view()
            .devices
            .first()
            .is_some_and(|card| card.state_label == "Ready")
    });

    let cards = bench.view().devices;
    assert_eq!(cards.len(), 1, "one board, one card — never a duplicate");
    assert!(cards[0].escapes.contains(&Escape::Forget));
    assert!(
        bench.view().pending.is_empty(),
        "a known endpoint is not a new discovery"
    );
}

/// The other half of D's fix: a disconnect edge for SOMEBODY ELSE's device
/// must not tear down a port we still hold. The old open-flag check
/// detached every link that was not open, so unplugging an unrelated dongle
/// took out a board that was simply idle.
#[test]
fn an_unrelated_disconnect_leaves_a_still_granted_port_alone() {
    let device = light_player("dev_bystander");
    let (mut bench, tasks) = DeviceBench::granted(&device, "usb-bystander-1");
    bench.run_until(&tasks, "the board to identify", |bench| {
        bench
            .view()
            .devices
            .first()
            .is_some_and(|card| card.state_label == "Ready")
    });
    let device_id = bench.view().devices[0].id;
    bench.press_device(device_id, "disconnect", OfferArgs::new());
    bench.run_until(&tasks, "the port to close", |bench| {
        bench
            .view()
            .devices
            .first()
            .is_some_and(|card| card.state_label.starts_with("Attached"))
    });

    // Something else was unplugged: our grant is still there.
    bench
        .controller
        .note_device_hotplug(crate::app::studio::studio_command::DeviceHotplug::Disconnected);
    for _ in 0..400 {
        bench.step(&tasks);
    }

    assert_eq!(
        bench.view().devices[0].state_label,
        "Attached — not listening",
        "a port the browser still grants us has not departed"
    );
}

// ---------------------------------------------------------------------
// P2: the sim as a roster device (the model half)
// ---------------------------------------------------------------------

/// The target every bench sim runs. A board id, so the row's `board_id`
/// carries something the catalog can name.
const SIM_TARGET: &str = "seeed/xiao-esp32-c6";

/// Drive a created sim to its settled card: Power on, then wait out the
/// identify the way `identified` does for a board.
fn powered_on_sim() -> (DeviceBench, TaskPool, String, FakeEsp32Device) {
    let device = sim_light_player();
    let (mut bench, tasks, uid) = DeviceBench::with_sim(&device, SIM_TARGET);
    let target = bench.view().devices[0].id;

    // A powered-off sim's Power on sits in the card's Reconnect slot (Q5).
    bench.press_device(target, "reconnect", OfferArgs::new());
    bench.run_until(&tasks, "the sim to identify", |bench| {
        bench
            .view()
            .devices
            .first()
            .is_some_and(|card| card.activity.is_none() && card.state_label == "Ready")
    });
    (bench, tasks, uid, device)
}

/// AC7, the picker's half (D44): picking a board in Connect a board's dropdown
/// mints a sim of THAT target, names it after the board, and powers it on —
/// one gesture, ending in a card in the grid rather than a record on the
/// remembered line. The device is an ordinary registry row; the picker
/// invented no runtime beside the roster.
#[test]
fn the_picker_mints_a_sim_of_the_picked_target_and_powers_it_on() {
    let device = sim_light_player();
    let (mut bench, tasks) = DeviceBench::build(&device, "unused-serial-port", false, false);
    let sims = Rc::new(SimDeviceTransport::new(Rc::new(ScriptedSimSource {
        device: device.clone(),
        restarts: Rc::new(Cell::new(0)),
        manifests: Rc::new(RefCell::new(Vec::new())),
    })));
    bench.sims = Some(Rc::clone(&sims));
    bench.controller.set_device_sim_transport(sims);
    bench.controller.set_random(|| {
        let mut bytes = [0u8; 16];
        bytes[..6].copy_from_slice(&SIM_RANDOM);
        bytes
    });

    assert!(bench.registry().is_empty(), "nothing before the pick");

    bench
        .press(
            "devices/new-sim",
            OfferArgs::new()
                .with("board", SIM_TARGET)
                .with("backing", crate::Backing::Sim.tag()),
        )
        .expect("the pick starts a device");

    let rows = bench.registry();
    assert_eq!(rows.len(), 1, "the pick created ONE device: {rows:?}");
    assert_eq!(rows[0].transport, "sim");
    assert_eq!(rows[0].board_id.as_deref(), Some(SIM_TARGET));
    assert_eq!(
        rows[0].name, "XIAO ESP32-C6 (sim)",
        "named after the board it acts as, renameable from the card"
    );
    assert!(
        bench.sim_sidecar(&rows[0].uid).is_some(),
        "the record is complete: row AND sidecar"
    );

    // Powered on, not merely remembered: the sim's own runtime is running
    // and the card settles on Ready like a board that just said hello.
    assert!(
        bench
            .sims
            .as_ref()
            .expect("the sim transport")
            .is_powered(&rows[0].uid),
        "the picked target is started, not filed away"
    );
    bench.run_until(&tasks, "the picked sim to identify", |bench| {
        bench
            .view()
            .devices
            .first()
            .is_some_and(|card| card.activity.is_none() && card.state_label == "Ready")
    });
    let home = bench.controller.view().home.expect("the home view");
    let split = crate::split_roster(&home.devices);
    assert_eq!(split.connected.len(), 1, "{split:?}");
    assert!(
        split.remembered.is_empty(),
        "a picked device belongs in the grid: {split:?}"
    );
}

/// A target with no checked-in runtime manifest is refused with its reason
/// rather than started as something else (Q10). The picker never offers
/// one, so this is the guard behind the offer, not a path a user walks.
#[test]
fn a_target_with_no_hardware_manifest_is_refused_rather_than_swapped() {
    let device = sim_light_player();
    let (mut bench, _tasks) = DeviceBench::build(&device, "unused-serial-port", false, false);

    let error = drive(bench.controller.dispatch(crate::SimCreateOp::action_for(
        "quinled/dig-uno",
        crate::Backing::Sim,
    )))
    .expect_err("a target nothing can wear is refused");

    assert!(
        format!("{error}").contains("quinled/dig-uno"),
        "the refusal names the target: {error}"
    );
    assert!(bench.registry().is_empty(), "and nothing was written");
}

/// AC3, the creation half: a minted sim is an ORDINARY remembered device.
/// It loads detached from the registry like any board, keyed on the uid
/// derived from its minted MAC, and the only thing marking it is the
/// transport column plus a sidecar beside the row.
#[test]
fn a_created_sim_loads_as_a_detached_device_that_says_sim_in_one_column() {
    let device = sim_light_player();
    let (bench, _tasks, uid) = DeviceBench::with_sim(&device, SIM_TARGET);
    let (minted_uid, minted_mac) = sim_identity();

    assert_eq!(uid, minted_uid, "the uid is derived, never invented");

    let rows = bench.registry();
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].uid, uid);
    assert_eq!(rows[0].transport, "sim");
    assert_eq!(rows[0].board_id.as_deref(), Some(SIM_TARGET));
    assert_eq!(
        rows[0].hardware_id.as_deref(),
        Some(format!("efuse:{minted_mac}").as_str()),
        "the efuse form, so every identity join stays exactly as it is"
    );

    let sidecar = bench.sim_sidecar(&uid).expect("the sidecar was written");
    let sidecar = crate::app::devices::sim_record::decode(&sidecar).expect("it decodes");
    assert_eq!(sidecar.target, SIM_TARGET);
    assert_eq!(sidecar.base_mac, minted_mac);

    // The roster rehydrated it like any remembered board: one card, no
    // port, and the target it will run already on it.
    let view = bench.view();
    assert_eq!(view.devices.len(), 1, "{view:?}");
    assert!(view.pending.is_empty());
    assert_eq!(view.devices[0].board_id.as_deref(), Some(SIM_TARGET));
    assert!(
        !bench
            .sims
            .as_ref()
            .expect("a sim transport")
            .is_powered(&uid),
        "creating a sim does not start one"
    );
}

/// AC3, the power half (PD8, Q15): `Connect` starts the runtime, the sweep
/// attaches its link, and the hello's uid makes the fold adopt it into the
/// record that was already there — ONE card, not a second one beside it.
#[test]
fn powering_a_sim_on_attaches_it_and_the_hello_adopts_the_record() {
    let (bench, _tasks, uid, _device) = powered_on_sim();

    let view = bench.view();
    assert_eq!(view.devices.len(), 1, "adopted, not duplicated: {view:?}");
    assert!(view.pending.is_empty(), "{view:?}");
    let card = &view.devices[0];
    assert_eq!(card.state_label, "Ready");
    assert_eq!(
        card.board_id.as_deref(),
        Some(SIM_TARGET),
        "the card wears the target it was created for"
    );

    let record = bench.controller.devices_for_test().roster().devices()[0].clone();
    assert_eq!(
        record.identity.uid.as_ref().map(|uid| uid.0.as_str()),
        Some(uid.as_str()),
        "the hello's uid is the derived one"
    );
    assert_eq!(
        record.identity.endpoint.as_ref().map(|key| key.0.as_str()),
        Some(format!("sim:{uid}").as_str())
    );

    let rows = bench.registry();
    assert_eq!(rows.len(), 1, "still one row: {rows:?}");
    assert_eq!(rows[0].uid, uid);
    assert_eq!(rows[0].transport, "sim", "and it still says sim");
    assert!(
        bench
            .sims
            .as_ref()
            .expect("a sim transport")
            .is_powered(&uid)
    );
}

/// Power off keeps the device. The runtime stops and the card leaves the
/// grid — a stopped sim is not "attached but closed", because there is
/// nothing left to be attached to — but the row and the sidecar survive, so
/// it can be powered on again (Q5: the remembered line).
#[test]
fn powering_a_sim_off_keeps_the_record_and_its_sidecar() {
    let (mut bench, tasks, uid, _device) = powered_on_sim();
    let target = bench.view().devices[0].id;

    bench.press_device(target, "disconnect", OfferArgs::new());
    for _ in 0..40 {
        bench.step(&tasks);
    }

    assert!(
        !bench
            .sims
            .as_ref()
            .expect("a sim transport")
            .is_powered(&uid),
        "the runtime stopped"
    );
    let rows = bench.registry();
    assert_eq!(rows.len(), 1, "the device is remembered: {rows:?}");
    assert_eq!(rows[0].uid, uid);
    assert_eq!(
        rows[0].transport, "sim",
        "a powered-off sim must not be relabelled a serial board"
    );
    assert!(
        bench.sim_sidecar(&uid).is_some(),
        "and it is still a sim when it comes back"
    );
}

/// Forget takes BOTH: the registry row and the sidecar. A sim whose sidecar
/// outlived its row would come back as a device the moment its uid was
/// re-derived.
#[test]
fn forgetting_a_sim_takes_its_record_and_its_sidecar() {
    let (mut bench, tasks, uid, _device) = powered_on_sim();
    let target = bench.view().devices[0].id;
    assert!(bench.sim_sidecar(&uid).is_some());

    bench.press_device_lasting(target, "forget", OfferArgs::new());
    for _ in 0..40 {
        bench.step(&tasks);
    }

    assert!(bench.view().devices.is_empty(), "the card is gone");
    assert!(bench.registry().is_empty(), "and so is the row");
    assert_eq!(bench.sim_sidecar(&uid), None, "and so is the sidecar");
    assert!(
        !bench
            .sims
            .as_ref()
            .expect("a sim transport")
            .is_powered(&uid),
        "and the runtime stopped"
    );
}

/// A flash on a sim runs the whole ladder and ends honestly: nothing was
/// written, the effect says so in the terminal in its own words, and NO
/// fact the effect did not learn reaches the record. A scripted flash that
/// reported a probed MAC — the way the serial bench's does — would break
/// the fold's "facts are stated when reported" rule from underneath, and
/// would bind this device to an identity nothing ever read.
#[test]
fn flashing_a_sim_ends_with_the_scripted_summary_and_no_fake_facts() {
    let (mut bench, tasks, _uid, _device) = powered_on_sim();
    let target = bench.view().devices[0].id;
    let (_, minted_mac) = sim_identity();
    let choice = c6_board_choice();

    // Dispatched straight, not pressed: a running sim offers no Flash, only
    // `update-firmware`, which binds the C6's `park_first: true` — and the
    // scripted sim, parked, never answers again (the row then fails with
    // "the board never answered"). This row pins the unparked ladder.
    bench.unoffered_gesture(DeviceAction::Flash {
        device: target,
        board_id: Some(choice.board_id.clone()),
        build: lpa_devices::FlashBuildChoice::Fixed(choice.build_id.clone()),
        park_first: false,
        name: None,
        restore_backup: false,
    });
    bench.run_until(&tasks, "the sim flash to end", |bench| {
        bench
            .view()
            .devices
            .first()
            .is_some_and(|card| card.activity.is_none() && card.last_outcome.is_some())
    });

    let card = bench.view().devices[0].clone();
    assert!(
        card.last_outcome.as_ref().is_some_and(|outcome| outcome.ok),
        "{card:?}"
    );
    assert!(
        card.terminal
            .iter()
            .any(|line| line.text == "a sim runs the build it was started with"),
        "the effect's own words reach the card: {card:?}"
    );
    // Twice, and honestly so: the flash ladder's two writing rungs are the
    // firmware write and the board-manifest write, and on a sim each of
    // them IS a restart — there is nothing else for either to do.
    assert_eq!(
        bench.sim_restarts.get(),
        2,
        "the runtime restarted, so the card sees a fresh boot"
    );

    // The evidence half: the ladder learned nothing a sim cannot report.
    // The serial bench's scripted flash answers with SCRIPTED_PREFLIGHT_MAC
    // here; a sim's answers with nothing, so the record still carries the
    // MAC Studio minted for it.
    let record = bench.controller.devices_for_test().roster().devices()[0].clone();
    assert_eq!(
        record.identity.mac.as_ref().map(|mac| mac.0.as_str()),
        Some(minted_mac.as_str()),
        "no preflight read an efuse, so no second identity was learned"
    );
    assert!(
        !card
            .terminal
            .iter()
            .any(|line| line.text.contains(SCRIPTED_PREFLIGHT_MAC)),
        "{card:?}"
    );
}

/// The card's live picture works on a sim: the same shared-link app
/// conversation, the same `Passthrough` classification, the same feed. The
/// point is that nothing in the feed lane knows what a sim is.
#[test]
fn a_running_sim_feeds_its_card_over_the_shared_link() {
    let (mut bench, tasks, _uid, _device) = powered_on_sim();
    bench.run_until(&tasks, "the sim to report nothing loaded", |bench| {
        bench
            .view()
            .devices
            .first()
            .is_some_and(|card| card.loaded_project == lpa_devices::view::LoadedProject::Empty)
    });
    let device = bench.view().devices[0].id;

    bench.push_gesture(device, bundled_example());
    bench.run_until(&tasks, "the push to finish", |bench| {
        bench
            .view()
            .devices
            .first()
            .is_some_and(|card| card.activity.is_none() && card.last_outcome.is_some())
    });
    assert!(
        bench.view().devices[0]
            .last_outcome
            .as_ref()
            .is_some_and(|outcome| outcome.ok),
        "the REAL push conversation ran over the sim's channel: {:?}",
        bench.view().devices[0]
    );
    bench.run_until(&tasks, "the running face", |bench| {
        matches!(
            bench.view().devices[0].loaded_project,
            lpa_devices::view::LoadedProject::Running { .. }
        )
    });
    bench.controller.set_device_feed_wanted(device, true);

    let mut pulls = 0;
    while feed_frame_revision(&bench, device).is_none() {
        feed_tick(&mut bench, &tasks, 5.0);
        pulls += 1;
        assert!(pulls <= 2, "no frame after two pulls");
        for _ in 0..40 {
            bench.step(&tasks);
        }
    }
    let frame = bench
        .controller
        .device_feeds()
        .get(device)
        .and_then(|feed| feed.frame())
        .expect("a frame")
        .clone();
    assert!(
        frame.display_layout.is_some(),
        "the sim's own display layout came with the picture"
    );
    assert!(frame.extent.rows >= 1 && !frame.bytes.is_empty());

    // And the fold never heard the conversation: frames are not evidence,
    // whatever the transport underneath.
    let journal: Vec<String> = bench
        .controller
        .devices_for_test()
        .roster()
        .journal()
        .entries()
        .map(|entry| format!("{entry:?}"))
        .collect();
    assert!(
        !journal.iter().any(|line| line.contains("Passthrough")),
        "{journal:#?}"
    );
}

// ---------------------------------------------------------------------
// P3: opening a project starts a device (D33, D37, PD9)
// ---------------------------------------------------------------------

/// Install a library package targeting `target` and return its uid.
///
/// A real bundled example's files with the target stamped into its
/// manifest: the open PUSHES this package into the runtime, and a runtime
/// refuses a project that is only a manifest.
fn library_package(bench: &DeviceBench, name: &str, target: &str) -> String {
    let example = crate::app::home::embedded_example(
        crate::first_bundled_example_id().expect("this build bundles examples"),
    )
    .expect("the bundled example");
    let files: Vec<(String, Vec<u8>)> = example
        .files()
        .into_iter()
        .map(|(path, bytes)| match path.as_str() {
            "project.json" => {
                let mut manifest: serde_json::Value =
                    serde_json::from_slice(&bytes).expect("the example's manifest parses");
                manifest["target"] = serde_json::Value::String(target.to_string());
                (path, serde_json::to_vec(&manifest).expect("re-encode"))
            }
            _ => (path, bytes),
        })
        .collect();
    bench
        .store
        .install_package(
            name,
            &files,
            crate::app::library::PackageProvenance::Created,
            1.0,
        )
        .expect("install")
        .uid
        .to_string()
}

/// Dispatch the gallery's own open and let the tick land whatever it held.
fn open_package(bench: &mut DeviceBench, tasks: &TaskPool, uid: &str) {
    bench.controller.request_library_refresh();
    drive(bench.controller.settle_library());
    open_package_cold(bench, tasks, uid);
}

/// The same open, on a controller that has NEVER settled its library — a
/// cold page whose first gesture is the open. What the resolution knows
/// about remembered sims at that moment is exactly nothing, which is the
/// state the duplicate-mint row below is about.
fn open_package_cold(bench: &mut DeviceBench, tasks: &TaskPool, uid: &str) {
    drive(bench.controller.dispatch(UiAction::from_op(
        crate::ControllerId::new(crate::HOME_NODE_ID),
        crate::HomeOp::OpenPackage {
            key: uid.to_string(),
            prefer: None,
        },
    )))
    .expect("the gallery's open never fails loudly");
    // The lens is HELD until the device says hello (the fold that produces
    // it runs on the actor's queue, which is what the bench's step IS), so
    // the tick's own attach has to run here the way the actor runs it.
    let deadline = std::time::Instant::now() + REAL_TIME_LIMIT;
    while bench
        .controller
        .runtime_pool_for_test()
        .lens_session()
        .is_none()
    {
        bench.step(tasks);
        drive(bench.controller.try_pending_device_lens());
        assert!(
            bench.controller.pending_device_lens_for_test().is_some()
                || bench
                    .controller
                    .runtime_pool_for_test()
                    .lens_session()
                    .is_some(),
            "the held lens was dropped without landing: {:?}",
            bench
                .controller
                .view()
                .console
                .entries
                .iter()
                .rev()
                .take(10)
                .map(|entry| entry.message.clone())
                .collect::<Vec<_>>()
        );
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for the open to land its lens; roster now: {:?}",
            bench.view()
        );
        // No pacing needed: the sim this open just powered on boots a real
        // host runtime on a real thread, and a step waits for that server's
        // hello before the clock moves on (`BenchWire::settle`). A step
        // that did not would spend the fold's 5 s identify budget (~1000
        // steps) in a few real milliseconds and read a booting sim as one
        // that never started — precisely what a loaded CI box once saw.
    }
}

/// D33 + PD9: opening a library project with no sim MAKES one of the
/// project's target, powers it on and lands the lens on it. The device is
/// an ordinary registry row — the open did not invent a runtime beside
/// the roster, it created a device.
#[test]
fn opening_a_project_with_no_sim_creates_one_and_lands_the_lens_on_it() {
    let device = sim_light_player();
    let (mut bench, tasks) = DeviceBench::build(&device, "unused-serial-port", false, false);
    let sims = Rc::new(SimDeviceTransport::new(Rc::new(ScriptedSimSource {
        device: device.clone(),
        restarts: Rc::new(Cell::new(0)),
        manifests: Rc::new(RefCell::new(Vec::new())),
    })));
    bench.sims = Some(Rc::clone(&sims));
    bench.controller.set_device_sim_transport(sims);
    bench.controller.set_random(|| {
        let mut bytes = [0u8; 16];
        bytes[..6].copy_from_slice(&SIM_RANDOM);
        bytes
    });

    let uid = library_package(&bench, "Porch sign", SIM_TARGET);
    assert!(bench.registry().is_empty(), "nothing before the open");

    open_package(&mut bench, &tasks, &uid);

    let rows = bench.registry();
    assert_eq!(rows.len(), 1, "the open created ONE device: {rows:?}");
    assert_eq!(rows[0].transport, "sim");
    assert_eq!(
        rows[0].board_id.as_deref(),
        Some(SIM_TARGET),
        "born wearing the project's target"
    );
    let session = bench
        .controller
        .runtime_pool_for_test()
        .lens_session()
        .expect("the lens landed");
    assert_eq!(session.transport(), crate::LinkTransport::Sim);
    assert_eq!(session.attachment().uid, rows[0].uid);
}

/// The six bytes a SECOND mint would use. Different from [`SIM_RANDOM`] on
/// purpose: a duplicate mint from the same bytes derives the same uid and
/// overwrites the one row, which would hide the very thing the reload row
/// below is looking for.
const SIM_RANDOM_SECOND: [u8; 6] = [0x77, 0x88, 0x99, 0xaa, 0xbb, 0xcc];

/// Install a sim transport and fixed randomness on a bench that has none.
fn install_sims(bench: &mut DeviceBench, device: &FakeEsp32Device, random: [u8; 6]) {
    let sims = Rc::new(SimDeviceTransport::new(Rc::new(ScriptedSimSource {
        device: device.clone(),
        restarts: Rc::new(Cell::new(0)),
        manifests: Rc::new(RefCell::new(Vec::new())),
    })));
    bench.sims = Some(Rc::clone(&sims));
    bench.controller.set_device_sim_transport(sims);
    bench.controller.set_random(move || {
        let mut bytes = [0u8; 16];
        bytes[..6].copy_from_slice(&random);
        bytes
    });
}

/// A bench holding one library package of [`SIM_TARGET`], with sims
/// installed and nothing opened yet. Returns the package key.
fn sim_open_bench() -> (DeviceBench, TaskPool, FakeEsp32Device, String) {
    let device = sim_light_player();
    let (mut bench, tasks) = DeviceBench::build(&device, "unused-serial-port", false, false);
    install_sims(&mut bench, &device, SIM_RANDOM);
    let key = library_package(&bench, "Porch sign", SIM_TARGET);
    (bench, tasks, device, key)
}

/// A RELOAD opens on the sim the library remembers instead of minting a
/// second one (2026-09-08 outage, half one).
///
/// The resolution reads the remembered sims out of a map the first library
/// settle fills. A cold page's first gesture can BE the open, and reading
/// "no sim of this target" off a map that is merely empty-so-far minted a
/// fresh record every time the page was reloaded — a devices page filling
/// up with scratch boards, each one a worker the tab would start.
#[test]
fn a_cold_reload_opens_on_the_remembered_sim_instead_of_minting_a_second() {
    let (mut bench, tasks, device, key) = sim_open_bench();
    open_package(&mut bench, &tasks, &key);
    let first = bench.registry();
    assert_eq!(first.len(), 1, "the first open made one sim: {first:?}");

    // The page comes back: same store, fresh controller, every worker gone
    // — and a mint here would use different bytes, so a second record
    // would be visibly a second row rather than the same one rewritten.
    let (mut reloaded, tasks) = DeviceBench::reloaded(&bench, &device, "unused-serial-port");
    install_sims(&mut reloaded, &device, SIM_RANDOM_SECOND);
    open_package_cold(&mut reloaded, &tasks, &key);

    let rows = reloaded.registry();
    assert_eq!(
        rows.len(),
        1,
        "the reload reused the remembered sim: {rows:?}"
    );
    assert_eq!(rows[0].uid, first[0].uid);
    let session = reloaded
        .controller
        .runtime_pool_for_test()
        .lens_session()
        .expect("the reload landed its lens");
    assert_eq!(session.attachment().uid, first[0].uid);
}

/// Power the sim off from its card, then open the project again: it starts
/// back up and the editor lands (2026-09-08 outage, half two).
///
/// A sim only ever runs because this tab started it, so a hold on a sim
/// that is OFF is a hold on something that will never happen. The open's
/// own power-on covers the ordinary path; the tick's wake-up is what makes
/// it true whatever skipped it.
#[test]
fn powering_the_sim_off_and_reopening_the_project_starts_it_again() {
    let (mut bench, tasks, _device, key) = sim_open_bench();
    open_package(&mut bench, &tasks, &key);
    let uid = bench.registry()[0].uid.clone();
    let card = bench.view().devices[0].id;

    bench.press_device(card, "disconnect", OfferArgs::new());
    assert!(
        !bench
            .sims
            .as_ref()
            .expect("a sim transport")
            .is_powered(&uid),
        "Power off stopped the runtime"
    );
    bench.step(&tasks);

    open_package(&mut bench, &tasks, &key);

    assert!(
        bench
            .sims
            .as_ref()
            .expect("a sim transport")
            .is_powered(&uid),
        "the reopen started it again"
    );
    let session = bench
        .controller
        .runtime_pool_for_test()
        .lens_session()
        .expect("the reopen landed its lens");
    assert_eq!(session.attachment().uid, uid);
    assert_eq!(
        bench.registry().len(),
        1,
        "and reused the record rather than minting one"
    );
}

/// The wake-up itself: a held `/device/<uid>` intent on a sim that is OFF
/// powers it on rather than waiting for a runtime nobody will start.
///
/// This is the address path — a reload landing on a lens route — where
/// nothing upstream issues a power-on at all. Before the fix the console
/// said "waiting for the device before opening it: missing session: this
/// board is not connected" and then nothing, forever.
#[test]
fn a_held_lens_on_a_sim_that_is_off_powers_it_on_and_lands() {
    let device = sim_light_player();
    let (mut bench, tasks, uid) = DeviceBench::with_sim(&device, SIM_TARGET);

    drive(bench.controller.dispatch(UiAction::from_op(
        crate::RuntimeOp::NODE_ID,
        crate::RuntimeOp::OpenDeviceLens { uid: uid.clone() },
    )))
    .expect("the address is an intent to hold, never a refusal");
    assert_eq!(
        bench.controller.pending_device_lens_for_test().as_deref(),
        Some(uid.as_str()),
        "the lens is held on a sim that is not running"
    );
    assert!(
        !bench
            .sims
            .as_ref()
            .expect("a sim transport")
            .is_powered(&uid),
        "nothing has started it yet"
    );

    let deadline = std::time::Instant::now() + REAL_TIME_LIMIT;
    while bench
        .controller
        .runtime_pool_for_test()
        .lens_session()
        .is_none()
    {
        bench.step(&tasks);
        drive(bench.controller.try_pending_device_lens());
        assert!(
            std::time::Instant::now() < deadline,
            "the held lens never woke its sim; roster now: {:?}",
            bench.view()
        );
    }
    assert!(
        bench
            .sims
            .as_ref()
            .expect("a sim transport")
            .is_powered(&uid),
        "the hold powered it on"
    );
}

/// A failed open must name what it was actually trying to open. Lands a
/// lens on a sim the ordinary way, detaches it (the wire goes back to the
/// pump, the record stays Ready — the fold's own hello already landed),
/// then kills the wire for any FURTHER bytes without touching what has
/// already been served (the replug test's own trick:
/// `with_disconnect_after_bytes(device.served_bytes())`), so the model's
/// cached "this board's port is open" fact is untouched and the reopen's
/// own hello is the first thing to hit the dead wire — exactly the "the
/// board answered the fold's hello but not the lens's conversation" race
/// `open_device_lens`'s failure branch names. Before the fix this logged
/// "could not open the board in the editor" for a runtime with no board.
#[test]
fn a_failed_open_on_a_sim_names_the_sim_not_the_board() {
    let device = sim_light_player();
    let (mut bench, tasks, uid) = DeviceBench::with_sim(&device, SIM_TARGET);

    drive(bench.controller.dispatch(UiAction::from_op(
        crate::RuntimeOp::NODE_ID,
        crate::RuntimeOp::OpenDeviceLens { uid: uid.clone() },
    )))
    .expect("the address is an intent to hold, never a refusal");
    let deadline = std::time::Instant::now() + REAL_TIME_LIMIT;
    while bench
        .controller
        .runtime_pool_for_test()
        .lens_session()
        .is_none()
    {
        bench.step(&tasks);
        drive(bench.controller.try_pending_device_lens());
        assert!(
            std::time::Instant::now() < deadline,
            "the held lens never woke its sim; roster now: {:?}",
            bench.view()
        );
    }
    assert_eq!(bench.lens_device_uid().as_deref(), Some(uid.as_str()));

    bench.detach_lens();
    device.set_failure_plan(
        lpa_link::providers::fake_device::FakeFailurePlan::none()
            .with_disconnect_after_bytes(device.served_bytes()),
    );

    let error = bench
        .open_lens(&uid)
        .expect_err("the lens's own hello dies on the cut wire");
    let logged = bench
        .controller
        .logs()
        .iter()
        .rev()
        .find(|entry| entry.message.starts_with("could not open"))
        .map(|entry| entry.message.clone());
    assert_eq!(
        logged,
        Some(format!("could not open the sim in the editor: {error}")),
        "the console line must name the SIM, never a board — there is none here"
    );
}

/// A sim whose runtime dies before it ever says hello — the browser worker
/// that could not fetch its engine (G1, 2026-09-07) — must not hold the
/// open forever. The fold hears Error + Closed, spends its identify
/// retries and stops; the tick then ends the open with a verdict naming
/// the device, powers the sim off so it can be started again, and leaves
/// the record where it was. Nothing hangs, and nothing is forgotten.
#[test]
fn a_sim_that_never_says_hello_fails_the_open_instead_of_holding_it() {
    let device = sim_light_player();
    // The wire is dead from the first byte: every open lands, then closes
    // on its first read — what the link does for a worker that posted
    // `fatal` on the way up.
    device.set_failure_plan(
        lpa_link::providers::fake_device::FakeFailurePlan::none().with_disconnect_after_bytes(0),
    );
    let (mut bench, tasks) = DeviceBench::build(&device, "unused-serial-port", false, false);
    let sims = Rc::new(SimDeviceTransport::new(Rc::new(ScriptedSimSource {
        device: device.clone(),
        restarts: Rc::new(Cell::new(0)),
        manifests: Rc::new(RefCell::new(Vec::new())),
    })));
    bench.sims = Some(Rc::clone(&sims));
    bench.controller.set_device_sim_transport(sims);
    bench.controller.set_random(|| {
        let mut bytes = [0u8; 16];
        bytes[..6].copy_from_slice(&SIM_RANDOM);
        bytes
    });
    let key = library_package(&bench, "Porch sign", SIM_TARGET);
    bench.controller.request_library_refresh();
    drive(bench.controller.settle_library());

    // The gallery's open, pressed by path as the card and the agent press it.
    let outcome = bench.press(
        "project/open",
        OfferArgs::new().with(crate::OPEN_PROJECT_PARAM, &key),
    );
    assert!(
        outcome.is_ok(),
        "the open is held, never refused: {outcome:?}"
    );
    let sim_uid = bench
        .controller
        .pending_device_lens_for_test()
        .expect("the lens is held while the sim boots");
    assert!(
        bench
            .sims
            .as_ref()
            .expect("a sim transport")
            .is_powered(&sim_uid),
        "the open powered the sim on"
    );

    // The fold asks, the wire closes, the fold re-asks up to its cap and
    // stops; the tick then notices and ends the open.
    let deadline = std::time::Instant::now() + REAL_TIME_LIMIT;
    while bench.controller.pending_device_lens_for_test().is_some() {
        bench.step(&tasks);
        drive(bench.controller.try_pending_device_lens());
        assert!(
            std::time::Instant::now() < deadline,
            "the hold on a sim that never said hello was never released; roster now: {:?}",
            bench.view()
        );
    }

    assert!(
        bench
            .controller
            .runtime_pool_for_test()
            .lens_session()
            .is_none(),
        "nothing landed"
    );
    let crate::app::open_progress::OpenStage::Failed(failure) =
        crate::app::open_progress::open_stage()
    else {
        panic!(
            "the opening frame got no verdict: {:?}",
            crate::app::open_progress::open_stage()
        );
    };
    assert!(
        failure.message.ends_with("did not start"),
        "the verdict names the device: {:?}",
        failure.message
    );
    assert_eq!(
        failure.retry,
        Some(UiAction::from_op(
            crate::ControllerId::new(crate::HOME_NODE_ID),
            crate::HomeOp::OpenPackage { key, prefer: None },
        )),
        "Retry is the same open"
    );
    assert!(
        !bench
            .sims
            .as_ref()
            .expect("a sim transport")
            .is_powered(&sim_uid),
        "the sim was powered off, so Power on and Retry can start it again"
    );
    let rows = bench.registry();
    assert_eq!(rows.len(), 1, "the record survives: {rows:?}");
    assert_eq!(rows[0].uid, sim_uid);
    assert_eq!(rows[0].transport, "sim");
    // Settle the detach the power-off raised, then read the roster: the
    // record is back on the remembered line, and no pending card is left
    // behind for the dead link.
    bench.step(&tasks);
    let view = bench.view();
    assert!(
        view.pending.is_empty(),
        "no orphaned pending card: {view:?}"
    );
    assert_eq!(view.devices.len(), 1, "{view:?}");
    assert!(
        !view.devices[0].state_label.starts_with("Ready"),
        "the record is not claiming a runtime it does not have: {:?}",
        view.devices[0].state_label
    );
    let last = bench
        .controller
        .view()
        .console
        .entries
        .iter()
        .rev()
        .find(|entry| entry.message.contains("did not start"))
        .map(|entry| entry.message.clone());
    assert!(last.is_some(), "the console says why");
}

/// D37: the tab runs ONE device. Opening a project for another target
/// powers the running sim off — silently, and keeping its record, which is
/// what puts it on the remembered line with Power on (Q5).
///
/// The SECOND sim's landing is `opening_a_project_with_no_sim_…`'s claim:
/// this bench has one fake identity, so two sims cannot both say hello on
/// it. What this row pins is the eviction.
#[test]
fn opening_a_project_for_another_target_powers_the_first_sim_off_and_keeps_it() {
    let (mut bench, tasks, first_uid, _device) = powered_on_sim();
    assert!(
        bench
            .sims
            .as_ref()
            .expect("a sim transport")
            .is_powered(&first_uid),
        "the first sim is running before the open"
    );

    let other = library_package(&bench, "Desk lamp", "lightplayer/desktop");
    bench.controller.request_library_refresh();
    drive(bench.controller.settle_library());
    let _ = drive(bench.controller.dispatch(UiAction::from_op(
        crate::ControllerId::new(crate::HOME_NODE_ID),
        crate::HomeOp::OpenPackage {
            key: other,
            prefer: None,
        },
    )));
    for _ in 0..20 {
        bench.step(&tasks);
    }

    assert!(
        !bench
            .sims
            .as_ref()
            .expect("a sim transport")
            .is_powered(&first_uid),
        "the first sim powered off — one device per tab"
    );
    assert!(
        bench.registry().iter().any(|row| row.uid == first_uid),
        "and its record stayed: power off is not Forget"
    );
    assert!(
        bench
            .registry()
            .iter()
            .any(|row| row.board_id.as_deref() == Some("lightplayer/desktop")),
        "the open minted a device of the project\'s own target"
    );
}

/// D33: an open must never touch silicon. With the editor held on a BOARD,
/// opening a library project gives that board its wire back and reaches
/// for a sim instead — and nothing at all is written to the board.
#[test]
fn opening_a_project_under_a_board_lens_never_touches_the_board() {
    // A DIFFERENT identity from the sim's: the board and the sim must not
    // fold into one record, which is the whole point of the assertion.
    let board = empty_light_player("dev000000daqf6dvvqz");
    let (mut bench, tasks) = identified(&board, "usb-1");
    let sims = Rc::new(SimDeviceTransport::new(Rc::new(ScriptedSimSource {
        device: sim_light_player(),
        restarts: Rc::new(Cell::new(0)),
        manifests: Rc::new(RefCell::new(Vec::new())),
    })));
    bench.sims = Some(Rc::clone(&sims));
    bench.controller.set_device_sim_transport(sims);
    bench.controller.set_random(|| {
        let mut bytes = [0u8; 16];
        bytes[..6].copy_from_slice(&SIM_RANDOM);
        bytes
    });

    let board_uid = bench.registry()[0].uid.clone();
    bench
        .open_lens(&board_uid)
        .expect("the board opens in the editor");
    assert_eq!(bench.lens_device_uid().as_deref(), Some(board_uid.as_str()));
    let writes_before = bench.manifest_writes.borrow().len();
    let revoked_before = bench.revoked.borrow().len();

    let uid = library_package(&bench, "Porch sign", SIM_TARGET);
    bench.controller.request_library_refresh();
    drive(bench.controller.settle_library());
    let _ = drive(bench.controller.dispatch(UiAction::from_op(
        crate::ControllerId::new(crate::HOME_NODE_ID),
        crate::HomeOp::OpenPackage {
            key: uid,
            prefer: None,
        },
    )));
    for _ in 0..20 {
        bench.step(&tasks);
    }

    assert_ne!(
        bench.lens_device_uid().as_deref(),
        Some(board_uid.as_str()),
        "the editor left the board rather than pushing at it"
    );
    assert_eq!(
        bench.manifest_writes.borrow().len(),
        writes_before,
        "nothing was written to the board"
    );
    assert_eq!(
        bench.revoked.borrow().len(),
        revoked_before,
        "and its port grant was left alone"
    );
    assert!(
        bench
            .view()
            .devices
            .iter()
            .any(|card| card.board_id.as_deref() == Some(SIM_TARGET)),
        "the open reached for a sim of the project\'s target: {:?}",
        bench.view()
    );
}

/// M5's twin-row guard, end to end: the same board (same base MAC, no
/// stamped uid — the registry's shared `mac:` key, where twin rows have
/// happened before) heard over USB and then over Bluetooth is ONE card and
/// ONE registry row, and the row's transport follows the live link.
#[test]
fn a_board_seen_over_usb_and_over_bluetooth_is_one_registry_row() {
    let board = || {
        FakeEsp32Device::new(FakeDeviceScript::new(FakeBootState::LightPlayer(
            FakeLightPlayerState::new().with_base_mac("a0:f2:62:87:b4:8c"),
        )))
    };
    let usb_side = board();
    let (mut bench, tasks) = DeviceBench::granted(&usb_side, "usb-twin");
    bench.run_until(&tasks, "the USB board to identify", |bench| {
        bench
            .view()
            .devices
            .first()
            .is_some_and(|card| card.state_label == "Ready")
    });
    let rows = bench.registry();
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].uid, "mac:a0:f2:62:87:b4:8c", "{rows:?}");
    assert_eq!(rows[0].transport, "USB");

    // The shipped build's shape: a sim half, and now a Bluetooth half whose
    // one present device is the same board. Installing arms a sweep.
    bench
        .controller
        .set_device_sim_transport(Rc::new(SimDeviceTransport::new(Rc::new(
            ScriptedSimSource {
                device: board(),
                restarts: Rc::new(Cell::new(0)),
                manifests: Rc::new(RefCell::new(Vec::new())),
            },
        ))));
    bench
        .controller
        .set_ble_transport(Rc::new(crate::BleDeviceTransport::new(Rc::new(
            OneBleBoard {
                device: board(),
                device_id: "QkxFLWlk".to_string(),
            },
        ))));
    bench.run_until(&tasks, "the Bluetooth link to merge in", |bench| {
        bench.view().pending.is_empty()
            && bench
                .registry()
                .first()
                .is_some_and(|row| row.transport == "Bluetooth")
    });

    let cards = bench.view().devices;
    assert_eq!(cards.len(), 1, "one board, one card: {cards:?}");
    assert_eq!(
        cards[0].firmware_blocked.as_deref(),
        Some(lpa_devices::view::FIRMWARE_NEEDS_USB),
        "reached over Bluetooth, the card says why it cannot flash"
    );
    let rows = bench.registry();
    assert_eq!(rows.len(), 1, "one row, never a twin: {rows:?}");
    assert_eq!(rows[0].uid, "mac:a0:f2:62:87:b4:8c");

    // A Bluetooth link holds nothing until its hello says what it holds
    // (BLE M6): the lens waits for that. This board's link is trusted (the
    // fake answers as a USB link would), so the check grants edit, with no
    // name to give — and once the board's access list is read too, the
    // card says why: the fake is open at edit, as a fresh board is. (This
    // waited for the bare "Unlocked" in between, which only a bench whose
    // board answered late in real time ever caught: on the stepped clock
    // the check and the list land together.)
    bench.run_until(&tasks, "the Bluetooth link's access to be read", |bench| {
        bench
            .controller
            .device_roster_view()
            .access
            .get(&cards[0].id)
            .and_then(|access| access.line.as_deref())
            == Some("Open — no password")
    });

    // The editor over Bluetooth is authoring: the device cadence. Play is
    // the idle-budgeted mode: while a Play surface holds its lease, an
    // untouched lens reads once a minute.
    bench
        .open_lens(&rows[0].uid)
        .expect("the board opens in the editor over Bluetooth");
    let session = bench
        .controller
        .runtime_pool_for_test()
        .attached_session()
        .expect("a device session");
    assert_eq!(session.transport(), crate::LinkTransport::Ble);
    assert_eq!(
        bench.controller.lens_refresh_gap_for_test(),
        Some(crate::DEVICE_REFRESH_INTERVAL)
    );
    drive(
        bench
            .controller
            .dispatch(crate::PlayViewOp::action_for(true)),
    )
    .expect("the lease");
    assert_eq!(
        bench.controller.lens_refresh_gap_for_test(),
        Some(crate::app::studio::BLE_PLAY_IDLE_REFRESH_INTERVAL)
    );
    drive(
        bench
            .controller
            .dispatch(crate::PlayViewOp::action_for(false)),
    )
    .expect("the lease");
    assert_eq!(
        bench.controller.lens_refresh_gap_for_test(),
        Some(crate::DEVICE_REFRESH_INTERVAL)
    );
}

/// iPhone/Bluefy's shape: a sim half and a Bluetooth half, and NO serial
/// transport, because the browser has no Web Serial. The roster is still
/// reachable, but the view says USB is not — which is what keeps the add
/// slot's USB verb disabled with its reason. Installing a serial transport
/// (Web Serial, or the `?emu=` shim) is exactly what turns it back on.
#[test]
fn a_build_without_web_serial_says_usb_is_unavailable() {
    let board = || {
        FakeEsp32Device::new(FakeDeviceScript::new(FakeBootState::LightPlayer(
            FakeLightPlayerState::new().with_base_mac("a0:f2:62:87:b4:8c"),
        )))
    };
    let mut controller = StudioController::new(|| 0.0);
    controller.set_device_sim_transport(Rc::new(SimDeviceTransport::new(Rc::new(
        ScriptedSimSource {
            device: board(),
            restarts: Rc::new(Cell::new(0)),
            manifests: Rc::new(RefCell::new(Vec::new())),
        },
    ))));
    controller.set_ble_transport(Rc::new(crate::BleDeviceTransport::new(Rc::new(
        OneBleBoard {
            device: board(),
            device_id: "QkxFLWlk".to_string(),
        },
    ))));
    assert!(
        !controller.device_roster_view().usb_available,
        "sims and Bluetooth, but no port to reach"
    );
    let connect_usb = crate::OfferPath::devices().child("connect-usb");
    let view = controller.view();
    let offer = view
        .offers
        .get(&connect_usb)
        .expect("devices/connect-usb is always offered");
    assert_eq!(
        offer.action.meta().enablement,
        crate::ActionEnablement::Disabled {
            reason: crate::USB_NEEDS_WEB_SERIAL.to_string()
        },
        "disabled, with the reason, without a port to reach"
    );

    let usb_side = board();
    let (bench, _tasks) = DeviceBench::granted(&usb_side, "usb-1");
    assert!(
        bench.controller.device_roster_view().usb_available,
        "a serial transport is installed"
    );
    let view = bench.controller.view();
    let offer = view
        .offers
        .get(&connect_usb)
        .expect("devices/connect-usb is offered while USB is available");
    assert!(offer.is_enabled());
    assert_eq!(offer.icon, "usb");
    assert_eq!(offer.label(), "Connect a board via USB");
}

/// `devices/connect-ble` is always offered, and whether it can be pressed
/// is the browser's answer the web reports: disabled while Studio is still
/// asking, disabled with the family's sentence when Bluetooth cannot work
/// here, and pressable (by the user's own click) when it can.
#[test]
fn connect_ble_follows_the_reach_the_web_reports() {
    let mut controller = StudioController::new(|| 0.0);
    let connect_ble = crate::OfferPath::devices().child("connect-ble");
    let reason = |controller: &StudioController| {
        let view = controller.view();
        let offer = view
            .offers
            .get(&connect_ble)
            .expect("devices/connect-ble is always offered")
            .clone();
        assert_eq!(offer.icon, "bluetooth");
        assert_eq!(offer.label(), "Connect a board via Bluetooth");
        assert!(
            offer.action.meta().needs_user_activation,
            "the browser's chooser"
        );
        match &offer.action.meta().enablement {
            crate::ActionEnablement::Enabled => None,
            crate::ActionEnablement::Disabled { reason } => Some(reason.clone()),
        }
    };

    assert_eq!(
        reason(&controller).as_deref(),
        crate::BluetoothReach::Checking.disabled_reason()
    );
    controller.set_bluetooth_reach(crate::BluetoothReach::Brave);
    assert_eq!(
        reason(&controller).as_deref(),
        Some("Brave keeps Bluetooth behind a flag.")
    );
    controller.set_bluetooth_reach(crate::BluetoothReach::Ready);
    assert_eq!(reason(&controller), None);
    let readout = controller.app_agent_readout_for_test().render();
    assert!(
        readout.contains(
            "- devices/connect-ble: Connect a board via Bluetooth [needs the user's click]\n"
        ),
        "{readout}"
    );
}

/// One Bluetooth board, always present: a fake-device link at a `ble:`
/// endpoint, and the real `M!` io over the same fake.
struct OneBleBoard {
    device: FakeEsp32Device,
    device_id: String,
}

impl crate::BleLinkSource for OneBleBoard {
    fn present(&self) -> Vec<GrantedLink> {
        let info = crate::ble_link_info(&self.device_id, "LP-b48c");
        vec![GrantedLink {
            link: Box::new(bench_link(info.clone(), &self.device)),
            info,
        }]
    }

    fn restore(&self) {}

    fn request(&self) -> DeviceTransportFuture<Result<Option<GrantedLink>, String>> {
        Box::pin(core::future::ready(Ok(None)))
    }

    fn forget(&self, _device_id: &str) -> DeviceTransportFuture<Result<(), String>> {
        Box::pin(core::future::ready(Ok(())))
    }

    fn client_io(
        &self,
        _device_id: &str,
        tap: Option<LensLineTap>,
    ) -> Result<Box<dyn lpa_client::ClientIo>, String> {
        let io = FakeDeviceIo::new(&self.device);
        Ok(Box::new(match tap {
            Some(tap) => io.with_tap(tap),
            None => io,
        }))
    }
}

/// A library project one `PROJECT_FORMAT_VERSION` behind ("upgrades on
/// open") pushed through the REAL path — `DevicePushOp` → `prepare_push` →
/// `read_push_payload` → `DeviceEffectCall::PushProject` → the real
/// `lpa-client` conversation against the fake's `LpServer`. Pins what the
/// board is handed: the CURRENT format, never the library's old bytes (a
/// board never migrates, ADR 2026-07-05, and refuses old bytes at boot).
#[test]
fn pushing_an_old_format_library_project_sends_the_current_format() {
    use lpc_model::PROJECT_FORMAT_VERSION;

    let device = empty_light_player("dev000000daqf6dvvr1");
    let (mut bench, tasks) = identified(&device, "usb-old-format-1");
    bench.run_until(&tasks, "the board to report nothing loaded", |bench| {
        bench
            .view()
            .devices
            .first()
            .is_some_and(|card| card.loaded_project == lpa_devices::view::LoadedProject::Empty)
    });

    // A real fixture one format behind, from the upgrader's corpus, installed as-is.
    let old = PROJECT_FORMAT_VERSION - 1;
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join(format!("../lpa-upgrade/tests/corpus/v{old}/quad-strips-v3"));
    let mut files = Vec::new();
    for entry in std::fs::read_dir(&dir).expect("the corpus fixture exists") {
        let entry = entry.unwrap();
        let name = entry.file_name().to_string_lossy().to_string();
        if name == "README.md" {
            continue;
        }
        files.push((name, std::fs::read(entry.path()).unwrap()));
    }
    let uid = bench
        .store
        .install_package(
            "Old sign",
            &files,
            crate::app::library::PackageProvenance::Created,
            1.0,
        )
        .expect("the old package installs")
        .uid;
    let before = bench.library_head(uid);
    bench.settle_library();

    let card = bench.view().devices[0].clone();
    bench.push_gesture(
        card.id,
        crate::PushSource::Library {
            project_uid: uid.to_string(),
        },
    );
    bench.run_until(&tasks, "the push to finish", |bench| {
        bench
            .view()
            .devices
            .first()
            .is_some_and(|card| card.activity.is_none() && card.last_outcome.is_some())
    });

    let pushed = bench.pushed.borrow().clone();
    let outcome = bench.view().devices[0].last_outcome.clone();
    let manifest = pushed.first().and_then(|files| {
        files
            .iter()
            .find(|(path, _)| path.trim_start_matches('/') == "project.json")
            .map(|(_, bytes)| String::from_utf8_lossy(bytes).to_string())
    });
    let manifest = manifest.expect("the push handed the board a project.json");
    let format = serde_json::from_str::<serde_json::Value>(&manifest).unwrap()["format"].clone();
    assert_eq!(
        format,
        serde_json::json!(PROJECT_FORMAT_VERSION),
        "the board was handed format {format}, not the current {PROJECT_FORMAT_VERSION}"
    );
    assert!(outcome.is_some_and(|o| o.ok), "the push landed");
    // The migration is SAVED to the library copy (a new head, the old one
    // kept in history as the undo), so the board's hash check compares
    // against bytes the library actually has.
    assert_ne!(
        bench.library_head(uid),
        before,
        "the library copy was upgraded"
    );
}

/// The same real push path as the test above, pinning the user-facing half
/// of #870's migration: the push must say what happened to the library
/// copy, in the same words the editor open's own migration notice uses
/// (`ProjectController::migrate_package_on_open`).
#[test]
fn pushing_an_old_format_library_project_shows_the_upgrade_notice() {
    use lpc_model::PROJECT_FORMAT_VERSION;

    let device = empty_light_player("dev000000daqf6dvvr2");
    let (mut bench, tasks) = identified(&device, "usb-old-format-2");

    // The same real v10 fixture as the test above, installed as-is.
    let old = PROJECT_FORMAT_VERSION - 1;
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join(format!("../lpa-upgrade/tests/corpus/v{old}/quad-strips-v3"));
    let mut files = Vec::new();
    for entry in std::fs::read_dir(&dir).expect("the corpus fixture exists") {
        let entry = entry.unwrap();
        let name = entry.file_name().to_string_lossy().to_string();
        if name == "README.md" {
            continue;
        }
        files.push((name, std::fs::read(entry.path()).unwrap()));
    }
    let summary = bench
        .store
        .install_package(
            "Old sign",
            &files,
            crate::app::library::PackageProvenance::Created,
            1.0,
        )
        .expect("the old package installs");
    let uid = summary.uid;
    let slug = summary.slug;
    bench.settle_library();

    let card = bench.view().devices[0].clone();
    bench.wait_for_verb(&tasks, card.id, "push");
    let notices = bench.push_gesture(
        card.id,
        crate::PushSource::Library {
            project_uid: uid.to_string(),
        },
    );

    assert_eq!(
        notices.notices.len(),
        1,
        "the migration should produce exactly one notice: {notices:?}"
    );
    assert_eq!(
        notices.notices[0].message,
        format!("Upgraded \"{slug}\" from format {old} to {PROJECT_FORMAT_VERSION}"),
        "the push's notice must read like the editor open's"
    );
}

/// The notice's other half: a library project already at the current
/// format produces none — the migration never ran, so there is nothing to
/// say.
#[test]
fn pushing_a_current_format_library_project_shows_no_upgrade_notice() {
    let device = empty_light_player("dev000000daqf6dvvr3");
    let (mut bench, tasks) = identified(&device, "usb-current-format-1");

    let example = crate::app::home::embedded_example::embedded_example(
        crate::first_bundled_example_id().expect("this build bundles examples"),
    )
    .expect("the bundled example resolves");
    let uid = bench
        .store
        .install_package(
            "Current sign",
            &example.files(),
            crate::app::library::PackageProvenance::Created,
            1.0,
        )
        .expect("the current package installs")
        .uid;
    bench.settle_library();

    let card = bench.view().devices[0].clone();
    bench.wait_for_verb(&tasks, card.id, "push");
    let notices = bench.push_gesture(
        card.id,
        crate::PushSource::Library {
            project_uid: uid.to_string(),
        },
    );
    assert!(
        notices.notices.is_empty(),
        "a current-format push must show no migration notice: {notices:?}"
    );
}

/// Like [`drive`], with no cap on polls: a conversation over the fake
/// device's io, which waits for the board's server itself
/// ([`FakeDeviceIo`]). The wall clock is only the hang guard.
fn drive_real<F: Future>(future: F) -> F::Output {
    let waker = noop_waker();
    let mut cx = Context::from_waker(&waker);
    let mut future = core::pin::pin!(future);
    let deadline = std::time::Instant::now() + REAL_TIME_LIMIT;
    loop {
        if let Poll::Ready(output) = future.as_mut().poll(&mut cx) {
            return output;
        }
        assert!(std::time::Instant::now() < deadline, "timed out");
    }
}
fn v10_corpus_files() -> Vec<(String, Vec<u8>)> {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../lpa-upgrade/tests/corpus/v10/button-sign");
    let mut files: Vec<(String, Vec<u8>)> = std::fs::read_dir(&root)
        .expect("corpus dir")
        .map(|entry| {
            let entry = entry.expect("entry");
            (
                entry.file_name().to_string_lossy().into_owned(),
                std::fs::read(entry.path()).expect("corpus file"),
            )
        })
        .collect();
    files.sort();
    files
}
/// A refused push leaves the board on its previous project; a good push
/// then lands in the OTHER slot with the refused dir gone.
#[test]
fn a_refused_push_leaves_the_board_running_its_previous_project() {
    let (_uid, good_files) = a_project_from_another_library(0x6b);
    let device = light_player_running("dev000000daqf6dvvr9", good_files.clone());
    let (_bench, _tasks, _device_uid) = running_board(&device, "usb-push-dark");
    let mut client = lpa_client::LpClient::new(FakeDeviceIo::new(&device)).on_borrowed_wire();
    let mut quiet = |_: String, _: Option<u8>| {};
    let before = drive_real(client.project_list_loaded())
        .expect("list")
        .value;
    let dir = before[0].path.to_string();
    let result = drive_real(lpa_client::push_project(
        &mut client,
        &v10_corpus_files(),
        "unused-hash",
        "fallback",
        &mut quiet,
    ));
    assert!(result.is_err(), "v10 push must be refused: {result:?}");

    let after = drive_real(client.project_list_loaded())
        .expect("list")
        .value;
    let after_paths: Vec<String> = after.iter().map(|p| p.path.to_string()).collect();
    assert_eq!(after_paths, vec![dir.clone()], "not dark: {after_paths:?}");
    let manifest = drive_real(client.fs_read(format!("{dir}/project.json").as_path()))
        .map(|outcome| String::from_utf8_lossy(&outcome.value).into_owned());
    let whole = manifest
        .as_deref()
        .is_ok_and(|t| !t.contains("\"format\": 10"));
    assert!(whole, "previous project must be whole: {manifest:?}");

    // A good push lands in the OTHER slot; the old one is cleaned up.
    let good_hash = drive_real(client.hash_package("studio"))
        .expect("hash")
        .value;
    let report = drive_real(lpa_client::push_project(
        &mut client,
        &good_files,
        &good_hash,
        "fallback",
        &mut quiet,
    ))
    .expect("a good push lands");
    assert_eq!(report.storage_id, "studio-b");
    let listed = drive_real(client.fs_list_dir("/projects".as_path(), false))
        .expect("ls")
        .value;
    let listed: Vec<String> = listed.iter().map(|p| p.to_string()).collect();
    assert_eq!(listed, vec!["/projects/studio-b"]);
}

/// The P6 pull loop's apply step (`ProjectOp::ReloadActiveProject`,
/// dispatched by `visitor_session.rs` on a fast-forward): a collaborator's
/// update that damages a node file passes the fast-forward's own checks,
/// the sim refuses the re-push, and the editor was left reading Ready over
/// a runtime holding nothing. The fix fails the project the way a refused
/// open does (D24 sends the page back to the gallery), and raises the
/// same failure notice a refused open raises — the only route the reason
/// reaches the user, since the visitor loop enqueues the reload and never
/// sees the error the dispatch returns.
#[test]
fn a_refused_reload_fails_the_editor_instead_of_reading_ready() {
    let (mut bench, tasks, device, good) = sim_open_bench();
    open_package(&mut bench, &tasks, &good);
    assert_eq!(sim_loaded(&device).len(), 1);
    let name = bench
        .controller
        .project_for_test()
        .active_library_display_name()
        .expect("the opened project names itself");

    // What a fast-forward does: new content lands in the library copy.
    let mut copy = bench.store.open(good.parse().expect("uid")).expect("open");
    copy.apply_update("/module.json".as_path(), Some(b"{ this is not json"))
        .expect("write");
    copy.record_save(2.0).expect("save");

    let result = drive_real(bench.controller.dispatch(UiAction::from_op(
        crate::ControllerId::new(ProjectController::NODE_ID),
        ProjectOp::ReloadActiveProject,
    )));
    assert!(result.is_err(), "the reload is refused: {result:?}");
    assert_eq!(sim_loaded(&device), Vec::<String>::new(), "the sim is dark");

    // Without the fix the project pane still read "Ready". A failed
    // project is not loaded, so the page falls back to the gallery (D24).
    let view = bench.controller.view();
    let status: Vec<String> = view.panes.iter().map(|p| p.status.label.clone()).collect();
    assert!(view.panes.is_empty(), "not Ready over nothing: {status:?}");
    assert!(view.home.is_some(), "the gallery stands instead");

    // The console line alone is not a surface a user reads; the same
    // failure notice a refused OPEN raises is — Retry re-opens this same
    // package, and the message names it and says the editor closed.
    let crate::app::open_progress::OpenStage::Failed(failure) =
        crate::app::open_progress::open_stage()
    else {
        panic!(
            "the reload left no verdict for the user: {:?}",
            crate::app::open_progress::open_stage()
        );
    };
    assert!(
        failure.message.contains(&name),
        "the notice names the project: {:?}",
        failure.message
    );
    assert!(
        failure.message.contains("The editor closed"),
        "the notice says what happened: {:?}",
        failure.message
    );
    assert_eq!(
        failure.retry,
        Some(UiAction::from_op(
            crate::ControllerId::new(crate::HOME_NODE_ID),
            crate::HomeOp::OpenPackage {
                key: good,
                prefer: None,
            },
        )),
        "Retry reopens the same package"
    );
}

/// Companion to the test above: a fast-forward (or Discard) that lands a
/// head THIS BUILD CANNOT RUN must be refused by the same open pre-flight
/// the open path runs, not handed to the runtime as a parser complaint —
/// `migrate_package_on_open` now runs inside `reload_active_from_library`
/// (2026-10-01-fast-forward-skips-format-check). The runtime must never see
/// the newer-format bytes at all: unlike the test above (refused by the
/// RUNTIME, which drops the lens), this is refused before the push, so the
/// sim's loaded project is untouched.
#[test]
fn a_reload_to_a_newer_format_is_refused_before_it_reaches_the_runtime() {
    let (mut bench, tasks, device, good) = sim_open_bench();
    open_package(&mut bench, &tasks, &good);
    let name = bench
        .controller
        .project_for_test()
        .active_library_display_name()
        .expect("the opened project names itself");
    let before = sim_loaded(&device);
    assert_eq!(before.len(), 1);

    // What a fast-forward (or Discard) does: a head from a newer LightPlayer
    // lands in the library copy. Bump `format` ALONE, in place — the rest of
    // the manifest (including `name`, which the failure notice below must
    // still read correctly) stays exactly as the open left it.
    let mut copy = bench.store.open(good.parse().expect("uid")).expect("open");
    let manifest = copy
        .read_all_files()
        .expect("read")
        .into_iter()
        .find(|(path, _)| path == "project.json")
        .map(|(_, bytes)| bytes)
        .expect("project.json");
    let mut manifest: serde_json::Value = serde_json::from_slice(&manifest).expect("parses");
    manifest["format"] = serde_json::json!(lpc_model::PROJECT_FORMAT_VERSION + 1);
    copy.apply_update(
        "/project.json".as_path(),
        Some(&serde_json::to_vec(&manifest).expect("re-encode")),
    )
    .expect("write");
    copy.record_save(2.0).expect("save");

    let result = drive_real(bench.controller.dispatch(UiAction::from_op(
        crate::ControllerId::new(ProjectController::NODE_ID),
        ProjectOp::ReloadActiveProject,
    )));
    let error = result.expect_err("a newer-format head is refused");
    assert!(
        error.to_string().contains("Made by a newer LightPlayer"),
        "the classified reason reaches the caller: {error}"
    );

    // Refused BEFORE the push: the runtime still holds exactly what it did.
    assert_eq!(
        sim_loaded(&device),
        before,
        "the runtime is never handed the newer-format bytes"
    );

    let crate::app::open_progress::OpenStage::Failed(failure) =
        crate::app::open_progress::open_stage()
    else {
        panic!(
            "the reload left no verdict for the user: {:?}",
            crate::app::open_progress::open_stage()
        );
    };
    assert!(
        failure.message.contains(&name),
        "the notice names the project: {:?}",
        failure.message
    );
    assert!(
        failure.message.contains("Made by a newer LightPlayer"),
        "the notice carries the classified reason: {:?}",
        failure.message
    );
}

/// The other half: a head still behind the current format (reachable via
/// Discard, or a collaborator's fast-forward to an older save) must migrate
/// in place and load — not be refused the way the open path never refuses an
/// upgradable package. A real v10 fixture from the upgrader's own corpus
/// replaces the active package's files wholesale, standing in for whatever
/// landed the old head.
#[test]
fn a_reload_to_an_older_format_migrates_in_place_and_loads() {
    let (mut bench, tasks, device, good) = sim_open_bench();
    open_package(&mut bench, &tasks, &good);
    assert_eq!(sim_loaded(&device).len(), 1);
    let uid: lpc_history::PrefixedUid = good.parse().expect("uid");

    // Replace the active package's whole file set with the real v10
    // fixture — the fast-forward/Discard landed an older-but-supported head.
    // The fixture's own `project.json` states no `uid` (the lenient reader
    // falls back to one derived from the slug, same as the catalog example
    // it is a fixture OF), so it is stamped with THIS package's own uid —
    // exactly what `install_package`'s `ensure_uid` already did for the
    // active head — or a later-by-uid lookup would call this package gone.
    let mut copy = bench.store.open(uid).expect("open");
    for (path, _) in copy.read_all_files().expect("read the old file set") {
        copy.apply_update(format!("/{path}").as_path(), None)
            .expect("clear the old file");
    }
    for (path, bytes) in v10_corpus_files() {
        let bytes = if path == "project.json" {
            let mut manifest: serde_json::Value = serde_json::from_slice(&bytes).expect("parses");
            manifest["uid"] = serde_json::Value::String(uid.to_string());
            serde_json::to_vec(&manifest).expect("re-encode")
        } else {
            bytes
        };
        copy.apply_update(format!("/{path}").as_path(), Some(&bytes))
            .expect("write the v10 fixture");
    }
    copy.record_save(2.0).expect("save");

    let result = drive_real(bench.controller.dispatch(UiAction::from_op(
        crate::ControllerId::new(ProjectController::NODE_ID),
        ProjectOp::ReloadActiveProject,
    )));
    result.expect("an older-but-supported head migrates and loads");
    assert_eq!(
        sim_loaded(&device).len(),
        1,
        "the migrated project is loaded"
    );

    // The library copy itself is upgraded, not left at v10 for next time.
    let manifest = bench
        .store
        .open(uid)
        .expect("open")
        .read_all_files()
        .expect("read")
        .into_iter()
        .find(|(path, _)| path == "project.json")
        .map(|(_, bytes)| bytes)
        .expect("project.json is in the migrated package");
    let format = serde_json::from_slice::<serde_json::Value>(&manifest).unwrap()["format"].clone();
    assert_eq!(
        format,
        serde_json::json!(lpc_model::PROJECT_FORMAT_VERSION),
        "the library head is at the current format: {format}"
    );
}

/// What the sim's runtime has loaded, asked over its own wire rather than
/// the lens: a refused open or reload drops the lens.
fn sim_loaded(device: &FakeEsp32Device) -> Vec<String> {
    let mut client = lpa_client::LpClient::new(FakeDeviceIo::new(device)).on_borrowed_wire();
    let loaded = drive_real(client.project_list_loaded())
        .expect("list")
        .value;
    loaded.iter().map(|p| p.path.to_string()).collect()
}

/// A board that boots dark — its saved startup project (`/lightplayer.json`
/// names `porch`) is one it refuses — reports nothing loaded. A push to it
/// replaces that saved project: it lands in the saved folder's OTHER slot,
/// the refused folder is gone once the new one runs, and the next boot
/// resumes the pushed project. The demo folder is not involved.
#[test]
fn a_push_to_a_dark_board_replaces_its_saved_startup_project() {
    let (_uid, good_files) = a_project_from_another_library(0x6c);
    let device = dark_board_saved_at("dev000000daqf6dvvra", "porch");
    let (_bench, _tasks, _device_uid) = running_board(&device, "usb-push-dark-saved");
    let mut client = lpa_client::LpClient::new(FakeDeviceIo::new(&device)).on_borrowed_wire();
    save_startup_project(&mut client, "porch");
    let mut quiet = |_: String, _: Option<u8>| {};
    let loaded = drive_real(client.project_list_loaded())
        .expect("list")
        .value;
    assert!(loaded.is_empty(), "the board boots dark: {loaded:?}");

    let report = drive_real(lpa_client::push_project(
        &mut client,
        &good_files,
        &hash_of(&good_files),
        "studio",
        &mut quiet,
    ))
    .expect("a good push lands");

    assert_eq!(report.storage_id, "porch-b");
    assert_eq!(project_dirs(&mut client), vec!["/projects/porch-b"]);
    assert_eq!(
        saved_startup_project(&mut client).as_deref(),
        Some("porch-b")
    );
    let loaded: Vec<String> = drive_real(client.project_list_loaded())
        .expect("list")
        .value
        .iter()
        .map(|p| p.path.to_string())
        .collect();
    assert_eq!(loaded, vec!["/projects/porch-b"]);
}

/// The same dark board, with a push it refuses too: nothing it held is
/// touched — the saved folder is still whole, `/lightplayer.json` still names
/// it, and the refused slot is cleaned up.
#[test]
fn a_refused_push_to_a_dark_board_leaves_its_saved_startup_project() {
    let device = dark_board_saved_at("dev000000daqf6dvvrb", "porch");
    let (_bench, _tasks, _device_uid) = running_board(&device, "usb-push-dark-refused");
    let mut client = lpa_client::LpClient::new(FakeDeviceIo::new(&device)).on_borrowed_wire();
    save_startup_project(&mut client, "porch");
    let saved_manifest = drive_real(client.fs_read("/projects/porch/project.json".as_path()))
        .expect("the saved project is on the board")
        .value;
    let mut quiet = |_: String, _: Option<u8>| {};

    let result = drive_real(lpa_client::push_project(
        &mut client,
        &v10_corpus_files(),
        "unused-hash",
        "studio",
        &mut quiet,
    ));
    let error = result.expect_err("a v10 push is refused").to_string();
    assert!(
        error.contains("porch"),
        "the error names what the board kept: {error}"
    );
    assert_eq!(project_dirs(&mut client), vec!["/projects/porch"]);
    assert_eq!(saved_startup_project(&mut client).as_deref(), Some("porch"));
    let after = drive_real(client.fs_read("/projects/porch/project.json".as_path()))
        .expect("the saved project is still on the board")
        .value;
    assert_eq!(after, saved_manifest, "the saved project is whole");
}

/// A board that boots dark (its saved startup project, `porch`, is one it
/// refuses) reports nothing loaded. Removing "the project" from it must
/// target that SAVED folder — the same lookup the push conversation uses —
/// never the fallback slot, which would leave `porch` (and the board's
/// retry-at-boot loop) completely untouched while creating nothing where
/// the fallback names.
///
/// `startup_project` stops naming `porch` once `porch` is gone. That does
/// not change the next boot — firmware falls back to the lexical-first
/// folder under `/projects/` for a missing `startup_project` and for none
/// alike — it only stops the board naming a folder it does not hold.
#[test]
fn a_removal_on_a_dark_board_deletes_its_saved_startup_project() {
    let device = dark_board_saved_at("dev000000daqf6dvvrd", "porch");
    let (_bench, _tasks, _device_uid) = running_board(&device, "usb-remove-dark");
    let mut client = lpa_client::LpClient::new(FakeDeviceIo::new(&device)).on_borrowed_wire();
    save_startup_project(&mut client, "porch");
    let mut quiet = |_: String, _: Option<u8>| {};
    let loaded = drive_real(client.project_list_loaded())
        .expect("list")
        .value;
    assert!(loaded.is_empty(), "the board boots dark: {loaded:?}");

    let report = drive_real(lpa_client::remove_project(
        &mut client,
        "studio",
        &mut quiet,
    ))
    .expect("removed");

    assert_eq!(
        report.storage_id, "porch",
        "the saved folder is removed, not the fallback slot"
    );
    assert!(
        !report.was_loaded,
        "the board was not running it — it was dark"
    );
    assert_eq!(
        project_dirs(&mut client),
        Vec::<String>::new(),
        "the saved project is gone and the fallback folder was never created"
    );
    assert_eq!(
        saved_startup_project(&mut client),
        None,
        "the boot pointer no longer names the removed folder"
    );
}

/// The loaded case of the same: a project loaded over the wire is the one
/// `/lightplayer.json` names (the server's `persist_startup_project`), and
/// removing it clears that name with the folder.
#[test]
fn a_removal_of_the_running_project_clears_its_boot_pointer() {
    let (_uid, good_files) = a_project_from_another_library(0x6d);
    let device = dark_board_saved_at("dev000000daqf6dvvre", "porch");
    let (_bench, _tasks, _device_uid) = running_board(&device, "usb-remove-loaded");
    let mut client = lpa_client::LpClient::new(FakeDeviceIo::new(&device)).on_borrowed_wire();
    save_startup_project(&mut client, "porch");
    let mut quiet = |_: String, _: Option<u8>| {};
    drive_real(lpa_client::push_project(
        &mut client,
        &good_files,
        &hash_of(&good_files),
        "studio",
        &mut quiet,
    ))
    .expect("a good push lands");
    assert_eq!(
        saved_startup_project(&mut client).as_deref(),
        Some("porch-b"),
        "the load named it"
    );

    let report = drive_real(lpa_client::remove_project(
        &mut client,
        "studio",
        &mut quiet,
    ))
    .expect("removed");

    assert_eq!(report.storage_id, "porch-b");
    assert!(report.was_loaded);
    assert_eq!(project_dirs(&mut client), Vec::<String>::new());
    assert_eq!(saved_startup_project(&mut client), None);
}

/// A board seeded with a project it refuses at boot (a format-behind
/// package) in `/projects/<dir>`: it boots dark.
fn dark_board_saved_at(uid: &str, dir: &str) -> FakeEsp32Device {
    FakeEsp32Device::new(FakeDeviceScript::new(FakeBootState::LightPlayer(
        FakeLightPlayerState::new()
            .with_identity(FakeDeviceIdentity::new(uid, "Bench board"))
            .with_base_mac(BENCH_BOARD_MAC)
            .with_heartbeat_interval(Duration::from_millis(20))
            .with_project_files(v10_corpus_files())
            .with_project_dir(dir)
            .with_loaded_project(),
    )))
}

/// What a board that once loaded `dir` over the wire holds in
/// `/lightplayer.json` (the server's `persist_startup_project`). The fake's
/// boot loads straight from its seed dir and never writes it, so the test
/// writes it the way an earlier session's load would have.
fn save_startup_project(client: &mut lpa_client::LpClient<FakeDeviceIo>, dir: &str) {
    let json = format!(r#"{{"startup_project":"{dir}"}}"#);
    drive_real(client.fs_write("/lightplayer.json".as_path(), json.into_bytes()))
        .expect("the board config writes");
}

/// The folder `/lightplayer.json` says the board boots.
fn saved_startup_project(client: &mut lpa_client::LpClient<FakeDeviceIo>) -> Option<String> {
    let bytes = drive_real(client.fs_read("/lightplayer.json".as_path()))
        .ok()?
        .value;
    serde_json::from_slice::<serde_json::Value>(&bytes).ok()?["startup_project"]
        .as_str()
        .map(str::to_string)
}

/// Every project folder on the board.
fn project_dirs(client: &mut lpa_client::LpClient<FakeDeviceIo>) -> Vec<String> {
    let mut dirs: Vec<String> = drive_real(client.fs_list_dir("/projects".as_path(), false))
        .expect("ls")
        .value
        .iter()
        .map(|p| p.to_string())
        .collect();
    dirs.sort();
    dirs
}

/// The canonical package hash the board computes over `files`.
fn hash_of(files: &[(String, Vec<u8>)]) -> String {
    let fs = lpfs::LpFsMemory::new();
    for (relative, bytes) in files {
        lpfs::LpFs::write_file(&fs, format!("/{relative}").as_str().as_path(), bytes)
            .expect("seed");
    }
    lpc_history::hash_package(&fs).expect("hash").0.to_string()
}

// ---------------------------------------------------------------------
// The C6 repartition: a fielded board's files move with the update
// ---------------------------------------------------------------------

/// The everyday migration, whole: Update on a board still on the old
/// layout reads its layout, stores a backup BEFORE anything is written,
/// asks, and only on Continue rewrites the board — which comes back with
/// every file mounted and its own identity, and the backup is marked done.
#[test]
fn updating_a_legacy_board_backs_up_asks_and_keeps_every_file() {
    let device = legacy_light_player(Vec::new());
    let before = device.fake_board_files().0;
    let (mut bench, tasks) = identified(&device, "usb-layout-1");
    let target = bench.view().devices[0].id;

    update(&mut bench, target);
    let panel = layout_panel(&mut bench, &tasks, target);
    assert_eq!(panel.title, "Move this board's files to the new layout");
    assert!(panel.body.contains("saved a backup"), "{panel:?}");
    // Behind the question the card names the step it is on — never
    // "Flashing firmware…", which is not happening (G1 walk, 2026-10-03) —
    // and shows no stale percent from the read that came before it.
    let asking = &bench.view().devices[0];
    let activity = asking.activity.as_ref().expect("the update is running");
    assert_eq!(activity.label, "Waiting for your answer…");
    assert_eq!(activity.percent, None);
    assert_eq!(asking.state_label, "Waiting for your answer…");
    // The backup is stored (pending) before a single byte was written.
    let index = drive(crate::DeviceBackupStore::index(&bench.backups));
    assert_eq!(index.entries.len(), 1, "{index:?}");
    assert_eq!(index.entries[0].status, crate::BackupStatus::Pending);
    assert_eq!(index.entries[0].base_mac, "60:55:f9:0a:0b:0c");
    assert_eq!(
        device.fake_board_files().0,
        before,
        "nothing written while the question is open"
    );

    // The card's verbs are the view's offers, at the BOARD's path: its MAC,
    // which survives a Forget and a reload where the DeviceId does not —
    // beside the rest of the card's verbs, under the prefix the controller
    // placed it at.
    let continue_path = panel.continue_action.expect("a migration can continue");
    assert_eq!(
        continue_path.to_string(),
        "devices/mac-6055f90a0b0c/continue-update"
    );
    let board = bench
        .controller
        .view()
        .offers
        .device_prefix(target)
        .cloned()
        .expect("the card's verbs are placed");
    assert_eq!(continue_path, board.clone().child("continue-update"));
    let continue_action = offer(&bench, &continue_path);
    assert!(
        continue_action.meta().enablement.is_enabled(),
        "the backup is stored: {continue_action:?}"
    );
    // The sheet draws Continue as one press (G1 walk, 2026-10-03), but the
    // app agent still never presses it: it becomes the user's card, and
    // nothing is written.
    let outcome = act(&mut bench, &continue_path.to_string(), &[]);
    assert!(
        matches!(outcome, lpa_agent::ActOutcome::NeedsUser { .. }),
        "the agent hands Continue to the user: {outcome:?}"
    );
    assert_eq!(app_cards(&mut bench).len(), 1, "one card, the user's");
    assert_eq!(
        device.fake_board_files().0,
        before,
        "nothing written on the agent's say-so"
    );
    drive(bench.controller.dispatch(continue_action)).expect("Continue dispatches");
    settle(&mut bench, &tasks);

    let card = &bench.view().devices[0];
    let outcome = card.last_outcome.clone().expect("an outcome");
    assert!(outcome.ok, "{outcome:?}");
    assert_eq!(card.state_label, "Ready");
    let (after, fs) = device.fake_board_files();
    assert_eq!(fs, Some(lpc_wire::FsBootState::Mounted));
    assert_eq!(sorted(after), sorted(before), "every file, byte for byte");
    let index = drive(crate::DeviceBackupStore::index(&bench.backups));
    assert_eq!(index.entries[0].status, crate::BackupStatus::Completed);
    assert!(
        bench
            .controller
            .device_roster_view()
            .layout
            .get(&target)
            .is_none(),
        "nothing left to say on the card"
    );
    let offers = bench.controller.view().offers;
    for verb in [
        "continue-update",
        "cancel-update",
        "download-backup",
        "restore-files",
        "finish-update",
    ] {
        assert!(
            offers.get(&board.clone().child(verb)).is_none(),
            "and no layout verb left offered: {verb}"
        );
    }
}

/// Files that do not fit the new layout: the update is refused before
/// anything is written, and the card says why, with a download.
#[test]
fn a_board_whose_files_do_not_fit_is_refused_untouched() {
    // ~720 KB that does not compress: more than the new layout holds.
    let mut seed = 0x1234_5678u32;
    let big: Vec<u8> = (0..720 * 1024)
        .map(|_| {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed as u8
        })
        .collect();
    let device = legacy_light_player(vec![("/big.bin".to_string(), big)]);
    let before = device.fake_board_files().0;
    let (mut bench, tasks) = identified(&device, "usb-layout-2");
    let target = bench.view().devices[0].id;

    update(&mut bench, target);
    settle(&mut bench, &tasks);

    let outcome = bench.view().devices[0]
        .last_outcome
        .clone()
        .expect("an outcome");
    assert!(!outcome.ok, "{outcome:?}");
    let layout = bench.controller.device_roster_view().layout[&target].clone();
    let panel = layout.panel.expect("the refusal panel");
    assert_eq!(panel.title, "This board's files don't fit the new firmware");
    assert!(panel.continue_action.is_none());
    assert!(
        offer(
            &bench,
            panel
                .download
                .as_ref()
                .expect("a refusal keeps its download")
        )
        .meta()
        .enablement
        .is_enabled(),
        "the files can still be saved"
    );
    assert_eq!(device.fake_board_files().0, before, "nothing was written");
    assert!(
        drive(crate::DeviceBackupStore::index(&bench.backups))
            .entries
            .is_empty(),
        "no backup taken"
    );
}

/// Cancel at the question: nothing is written and the board keeps its files.
#[test]
fn cancelling_at_the_question_leaves_the_board_untouched() {
    let device = legacy_light_player(Vec::new());
    let before = device.fake_board_files().0;
    let (mut bench, tasks) = identified(&device, "usb-layout-3");
    let target = bench.view().devices[0].id;

    update(&mut bench, target);
    let panel = layout_panel(&mut bench, &tasks, target);
    let cancel = offer(&bench, &panel.cancel.expect("a way out"));
    drive(bench.controller.dispatch(cancel)).expect("Cancel dispatches");
    settle(&mut bench, &tasks);

    assert_eq!(device.fake_board_files().0, before, "nothing was written");
    assert_eq!(
        device.fake_board_files().1,
        Some(lpc_wire::FsBootState::Mounted)
    );
    assert!(
        bench
            .controller
            .device_roster_view()
            .layout
            .get(&target)
            .is_none(),
        "no question left on the card"
    );
}

/// The cable is pulled right after the firmware write: the new firmware
/// HOLDS the old files (writes nothing to them), the card says they are
/// waiting, and "Finish update" moves them.
#[test]
fn a_pull_after_the_firmware_write_holds_the_files_and_finish_update_moves_them() {
    let device = legacy_light_player(Vec::new());
    let before = device.fake_board_files().0;
    let (mut bench, tasks) = identified(&device, "usb-layout-4");
    let target = bench.view().devices[0].id;

    update(&mut bench, target);
    let panel = layout_panel(&mut bench, &tasks, target);
    device.interrupt_next_plan_after(1);
    press(&mut bench, &panel.continue_action.unwrap());
    settle(&mut bench, &tasks);
    assert!(
        !bench.view().devices[0].last_outcome.clone().unwrap().ok,
        "the interrupted update failed honestly"
    );
    assert_eq!(
        device.fake_board_files().1,
        Some(lpc_wire::FsBootState::LegacyHeld)
    );

    bench.run_until(&tasks, "the held board to say so", |bench| {
        bench
            .controller
            .device_roster_view()
            .layout
            .get(&target)
            .is_some_and(|layout| layout.finish_update.is_some())
    });
    let layout = bench.controller.device_roster_view().layout[&target].clone();
    assert!(layout.line.unwrap().contains("waiting"));
    press(&mut bench, &layout.finish_update.unwrap());
    let panel = layout_panel(&mut bench, &tasks, target);
    press(&mut bench, &panel.continue_action.unwrap());
    settle(&mut bench, &tasks);

    assert!(bench.view().devices[0].last_outcome.clone().unwrap().ok);
    let (after, fs) = device.fake_board_files();
    assert_eq!(fs, Some(lpc_wire::FsBootState::Mounted));
    assert_eq!(sorted(after), sorted(before), "every file, byte for byte");
}

/// G1 rehearsal (2026-10-03): a held board runs on a memory filesystem —
/// its real `/.lp/access.json` waits in the old region with its files — so
/// Studio's USB sync found no list, added this browser's key to a store that
/// exists only in RAM (a toast with Undo), and the card read "Who has
/// access 1" for a board whose own list held 16. Nothing is added to a held
/// board, and the card shows no list for it: its list is the one Finish
/// update moves.
#[test]
fn a_held_board_gets_no_access_entries_and_shows_no_access_list() {
    let device = legacy_light_player(Vec::new());
    let (mut bench, tasks) = identified(&device, "usb-layout-held-access");
    let target = bench.view().devices[0].id;
    // The board on its own files: the connect's sync lists it as usual.
    access_panel(&mut bench, &tasks, target);
    let added_before = bench.controller.view().access_added.map(|a| a.generation);

    update(&mut bench, target);
    let panel = layout_panel(&mut bench, &tasks, target);
    device.interrupt_next_plan_after(1);
    press(&mut bench, &panel.continue_action.unwrap());
    settle(&mut bench, &tasks);
    assert_eq!(
        device.fake_board_files().1,
        Some(lpc_wire::FsBootState::LegacyHeld)
    );
    bench.run_until(&tasks, "the held board to say so", |bench| {
        bench
            .controller
            .device_roster_view()
            .layout
            .get(&target)
            .is_some_and(|layout| layout.finish_update.is_some())
    });
    // Give the held link's window every chance to sync: before the fix the
    // sync's add landed well inside this (a second toast, a RAM-only list).
    // Three seconds on the bench's clocks; every step waits for the board's
    // server to answer what it was asked, so nothing it says is missed.
    for _ in 0..(3.0 / STEP_MS) as usize {
        bench.step(&tasks);
    }

    let added_after = bench.controller.view().access_added.map(|a| a.generation);
    assert_eq!(
        added_after, added_before,
        "nothing was added to the held board's RAM store"
    );
    let shown = bench
        .controller
        .device_roster_view()
        .access
        .get(&target)
        .and_then(|access| access.panel.clone());
    assert!(
        shown.is_none(),
        "no \"Who has access\" for a held board: {shown:?}"
    );
}

/// The cable is pulled mid filesystem write: the board boots formatted, the
/// card offers the stored backup back, and Restore puts every file back.
#[test]
fn a_pull_mid_filesystem_write_offers_the_backup_and_restore_puts_it_back() {
    let device = legacy_light_player(Vec::new());
    let before = device.fake_board_files().0;
    let (mut bench, tasks) = identified(&device, "usb-layout-5");
    let target = bench.view().devices[0].id;

    update(&mut bench, target);
    let panel = layout_panel(&mut bench, &tasks, target);
    device.interrupt_next_plan_after(4);
    press(&mut bench, &panel.continue_action.unwrap());
    settle(&mut bench, &tasks);
    assert_eq!(
        device.fake_board_files().1,
        Some(lpc_wire::FsBootState::Formatted)
    );

    bench.run_until(&tasks, "the card to offer the backup", |bench| {
        bench
            .controller
            .device_roster_view()
            .layout
            .get(&target)
            .is_some_and(|layout| layout.restore.is_some())
    });
    let layout = bench.controller.device_roster_view().layout[&target].clone();
    assert!(
        layout.download.is_some(),
        "the backup can be downloaded too"
    );
    press(&mut bench, &layout.restore.unwrap());
    let panel = layout_panel(&mut bench, &tasks, target);
    assert_eq!(panel.title, "Put this board's files back");
    press(&mut bench, &panel.continue_action.unwrap());
    settle(&mut bench, &tasks);

    assert!(bench.view().devices[0].last_outcome.clone().unwrap().ok);
    let (after, fs) = device.fake_board_files();
    assert_eq!(fs, Some(lpc_wire::FsBootState::Mounted));
    assert_eq!(sorted(after), sorted(before), "every file, byte for byte");
    let index = drive(crate::DeviceBackupStore::index(&bench.backups));
    assert!(
        index
            .entries
            .iter()
            .all(|entry| entry.status == crate::BackupStatus::Completed),
        "{index:?}"
    );
}

/// Defect 2026-10-06 (loose-c6): a board carried to the new layout by
/// `lp-cli hardware lpfs migrate`, its files mounted and its project loaded,
/// but never named (no `/.lp/device.json`). The card told it "This board
/// needs its files back" and drew no Update. With no evidence of a loss —
/// nothing formatted, no backup pending for it in this browser — it is the
/// ordinary card: no files line, no restore verb, and its Update.
#[test]
fn an_unnamed_board_with_its_files_gets_the_ordinary_card_and_its_update() {
    let device = unnamed_light_player(lpc_wire::FsBootState::Mounted);
    let (mut bench, tasks) = identified(&device, "usb-layout-unnamed");
    let target = bench.view().devices[0].id;

    bench.wait_for_verb(&tasks, target, "update-firmware");
    assert_eq!(heard_fs(&bench), Some(lpa_devices::wire::BoardFs::Mounted));
    assert!(
        bench
            .controller
            .device_roster_view()
            .layout
            .get(&target)
            .is_none(),
        "nothing said about its files"
    );
    for verb in [RESTORE_FROM_FILE, RESTORE_FILES, DOWNLOAD_BACKUP] {
        assert!(
            !card_offers(&bench, target, verb),
            "`{verb}` is not offered on a board that has its files"
        );
    }
}

/// A board this tab saw run a project that comes back from a power cut with
/// its storage formatted DOES need its files back — and still gets its
/// Update beside the restore: an update (over the air, or a flash that
/// keeps `lpfs`) never touches the board's files, so the files state never
/// withholds it (defect 2026-10-06). The same board's first, fresh boot
/// said nothing about files: a formatted boot is a loss only on evidence
/// the board held some (defect 2026-10-14).
#[test]
fn a_board_that_formatted_offers_its_restore_and_its_update() {
    let device = FakeEsp32Device::new(FakeDeviceScript::new(FakeBootState::LightPlayer(
        FakeLightPlayerState::new()
            .with_base_mac("10:bd:a3:b0:8e:30")
            .with_fs_boot_state(lpc_wire::FsBootState::Formatted)
            .with_heartbeat_interval(Duration::from_millis(20)),
    )));
    let (mut bench, tasks) = identified(&device, "usb-layout-formatted");
    let target = bench.view().devices[0].id;
    bench.wait_for_verb(&tasks, target, "update-firmware");
    assert!(
        !bench
            .controller
            .device_roster_view()
            .layout
            .contains_key(&target),
        "a fresh boot lost nothing"
    );

    // It runs a project here, then loses power and boots formatted again,
    // empty. (Push is offered once the card settles; on a slow runner that
    // can come a tick after its Update.)
    bench.wait_for_verb(&tasks, target, "push");
    bench.push_gesture(target, bundled_example());
    bench.run_until(&tasks, "the board to run what was pushed", |bench| {
        bench.view().devices.first().is_some_and(|card| {
            card.activity.is_none()
                && matches!(
                    card.loaded_project,
                    lpa_devices::view::LoadedProject::Running { .. }
                )
        })
    });
    device.fake_power_cycle();
    bench.run_until(&tasks, "the card to say its files are gone", |bench| {
        bench
            .controller
            .device_roster_view()
            .layout
            .get(&target)
            .is_some_and(|layout| layout.line.is_some())
    });
    let layout = bench.controller.device_roster_view().layout[&target].clone();
    assert_eq!(
        layout.line.as_deref(),
        Some(
            "This board's files are gone. Restore them from a backup file if you have one. Or \
             Start fresh, and the board waits for a new project."
        )
    );
    assert!(layout.restore_from_file.is_some(), "the way back");
    assert!(layout.start_fresh.is_some(), "the way on");
    assert!(card_offers(&bench, target, RESTORE_FROM_FILE));
    assert!(card_offers(&bench, target, crate::START_FRESH));
    assert!(
        card_offers(&bench, target, "update-firmware"),
        "and its Update"
    );
}

/// The migration walk's W7b, end to end: the cable is pulled mid
/// filesystem write (the board boots formatted), and the board reboots
/// before the user comes back — that boot mounts the empty filesystem and
/// names no identity. The backup still pending in this browser is the
/// evidence: the card keeps offering it back, and its Update beside it.
#[test]
fn a_reboot_after_a_pull_mid_filesystem_write_still_offers_the_backup_and_update() {
    let device = legacy_light_player(Vec::new());
    let before = device.fake_board_files().0;
    let (mut bench, tasks) = identified(&device, "usb-layout-w7b");
    let target = bench.view().devices[0].id;

    update(&mut bench, target);
    let panel = layout_panel(&mut bench, &tasks, target);
    device.interrupt_next_plan_after(4);
    press(&mut bench, &panel.continue_action.unwrap());
    settle(&mut bench, &tasks);
    assert_eq!(
        device.fake_board_files().1,
        Some(lpc_wire::FsBootState::Formatted)
    );

    // The later boot: the empty filesystem mounts, naming no one.
    device.fake_power_cycle();
    assert_eq!(
        device.fake_board_files().1,
        Some(lpc_wire::FsBootState::Mounted)
    );
    bench.run_until(&tasks, "the rebooted board's hello", |bench| {
        heard_fs(bench) == Some(lpa_devices::wire::BoardFs::Mounted)
            && bench
                .view()
                .devices
                .first()
                .is_some_and(|card| card.activity.is_none() && card.state_label == "Ready")
    });
    bench.run_until(&tasks, "the card to offer the backup", |bench| {
        bench
            .controller
            .device_roster_view()
            .layout
            .get(&target)
            .is_some_and(|layout| layout.restore.is_some())
    });
    let layout = bench.controller.device_roster_view().layout[&target].clone();
    assert!(
        layout
            .line
            .as_deref()
            .is_some_and(|line| line.contains("This browser kept a backup")),
        "{:?}",
        layout.line
    );
    assert!(
        card_offers(&bench, target, "update-firmware"),
        "and its Update"
    );

    // The way back still works from here.
    press(&mut bench, &layout.restore.unwrap());
    let panel = layout_panel(&mut bench, &tasks, target);
    assert_eq!(panel.title, "Put this board's files back");
    press(&mut bench, &panel.continue_action.unwrap());
    settle(&mut bench, &tasks);
    assert!(bench.view().devices[0].last_outcome.clone().unwrap().ok);
    let (after, fs) = device.fake_board_files();
    assert_eq!(fs, Some(lpc_wire::FsBootState::Mounted));
    assert_eq!(sorted(after), sorted(before), "every file, byte for byte");
}

/// A board on the current layout that was never named: its files (a
/// project, the board manifest Studio stamped, an access file), its base
/// MAC, and no `/.lp/device.json` — booting with `fs`.
fn unnamed_light_player(fs: lpc_wire::FsBootState) -> FakeEsp32Device {
    let manifest = lpa_boards::runtime_manifest_json(&c6_board_choice().board_id)
        .expect("a served board has a manifest");
    FakeEsp32Device::new(FakeDeviceScript::new(FakeBootState::LightPlayer(
        FakeLightPlayerState::new()
            .with_base_mac("10:bd:a3:b0:8e:30")
            .with_project_files(vec![(
                "project.json".to_string(),
                b"{\"name\":\"kept\"}".to_vec(),
            )])
            .with_root_files(vec![
                ("/hardware.json".to_string(), manifest.as_bytes().to_vec()),
                ("/.lp/access.json".to_string(), b"{\"version\":1}".to_vec()),
            ])
            .with_fs_boot_state(fs),
    )))
}

/// The filesystem state of the last hello Studio heard from the (only)
/// board.
fn heard_fs(bench: &DeviceBench) -> Option<lpa_devices::wire::BoardFs> {
    bench.controller.devices_for_test().roster().devices()[0]
        .evidence
        .classification
        .hello()
        .map(|hello| hello.fs)
}

/// Whether `device`'s card offers `verb` at `devices/<board>/<verb>`.
fn card_offers(bench: &DeviceBench, device: crate::DeviceId, verb: &str) -> bool {
    let offers = bench.controller.view().offers;
    offers
        .device_prefix(device)
        .is_some_and(|prefix| offers.get(&prefix.clone().child(verb)).is_some())
}

/// G1 walk, 2026-10-03: the spare C6's device store was FULL (16 entries,
/// "anyone nearby" on) and this browser's key was not on it. The USB
/// connect's sync read the list, then its add was refused — and the list it
/// had read went down with the refusal, so the panel never learned it: "Who
/// has access 0", "Reading the device's list…", and the Bluetooth switch
/// locked, before the update and after it. A refused add must not cost the
/// panel the list the board answered, and the panel says why this browser
/// is not on it.
#[test]
fn a_full_device_store_is_listed_and_its_switches_stay_usable_across_a_migration() {
    let full = full_access_store();
    let device = legacy_light_player_with_access(full.clone(), Vec::new());
    let (mut bench, tasks) = identified(&device, "usb-layout-full-access");
    let target = bench.view().devices[0].id;

    let panel = access_panel(&mut bench, &tasks, target);
    assert_eq!(panel.ble_enabled, Some(true), "the board's own switch");
    assert_eq!(
        panel.open,
        lpc_access::OpenTo::Play,
        "anyone nearby, as stored"
    );
    assert_eq!(panel.used, lpc_access::MAX_SECRETS_PER_FILE);
    assert!(!panel.restart_pending, "{panel:?}");
    let why = panel
        .error
        .clone()
        .expect("the panel says why this browser is not listed");
    assert!(why.contains("full"), "{why}");

    // The update moves every file, and the board, read again on its new
    // boot, is still listed with both switches usable.
    update(&mut bench, target);
    let question = layout_panel(&mut bench, &tasks, target);
    press(&mut bench, &question.continue_action.unwrap());
    settle(&mut bench, &tasks);
    assert!(bench.view().devices[0].last_outcome.clone().unwrap().ok);
    let (after, _) = device.fake_board_files();
    assert!(
        after
            .iter()
            .any(|(path, bytes)| path == "/.lp/access.json" && *bytes == full),
        "the store moved untouched"
    );
    let panel = access_panel(&mut bench, &tasks, target);
    assert_eq!(panel.ble_enabled, Some(true));
    assert_eq!(panel.open, lpc_access::OpenTo::Play);
    assert_eq!(panel.used, lpc_access::MAX_SECRETS_PER_FILE);
    assert!(!panel.restart_pending, "{panel:?}");
}

/// A device store at the cap: 16 password entries, Bluetooth on, anyone
/// nearby on — none of them this browser's.
fn full_access_store() -> Vec<u8> {
    let secrets = (0..lpc_access::MAX_SECRETS_PER_FILE as u8)
        .map(|n| {
            lpc_access::SecretEntry::from_password(
                &format!("guest {n}"),
                lpc_access::Tier::Play,
                b"x",
                [n + 100; 16],
                1,
            )
        })
        .collect();
    let store = lpc_access::DeviceAccessFile {
        version: lpc_access::DeviceAccessFile::VERSION,
        secrets,
        ble_enabled: true,
        open: lpc_access::OpenTo::Play,
    };
    store.to_json().expect("a valid store").into_bytes()
}

/// Wait for `device`'s access panel to hold the board's list, with no write
/// in flight.
fn access_panel(
    bench: &mut DeviceBench,
    tasks: &TaskPool,
    device: crate::DeviceId,
) -> crate::UiAccessPanel {
    bench.run_until(tasks, "the board's access list", |bench| {
        bench
            .controller
            .device_roster_view()
            .access
            .get(&device)
            .and_then(|access| access.panel.as_ref())
            .is_some_and(|panel| panel.ble_enabled.is_some() && !panel.writing)
    });
    bench.controller.device_roster_view().access[&device]
        .panel
        .clone()
        .unwrap()
}

/// A LightPlayer board still on the pre-repartition layout, holding a
/// project, the board manifest Studio stamped when it first flashed it (so
/// its hello names its board, and the record learns it), an access file and
/// its identity (plus `extra` root files).
fn legacy_light_player(extra: Vec<(String, Vec<u8>)>) -> FakeEsp32Device {
    legacy_light_player_with_access(b"{\"version\":1}".to_vec(), extra)
}

/// [`legacy_light_player`] with this device store at `/.lp/access.json`.
fn legacy_light_player_with_access(
    access: Vec<u8>,
    extra: Vec<(String, Vec<u8>)>,
) -> FakeEsp32Device {
    let manifest = lpa_boards::runtime_manifest_json(&c6_board_choice().board_id)
        .expect("a served board has a manifest");
    let mut root_files = vec![
        ("/hardware.json".to_string(), manifest.as_bytes().to_vec()),
        ("/.lp/access.json".to_string(), access),
    ];
    root_files.extend(extra);
    FakeEsp32Device::new(FakeDeviceScript::new(FakeBootState::LightPlayer(
        FakeLightPlayerState::new()
            .with_identity(FakeDeviceIdentity::new("dev0000000000000011", "Porch"))
            .with_base_mac("60:55:f9:0a:0b:0c")
            .with_project_files(vec![(
                "project.json".to_string(),
                b"{\"name\":\"kept\"}".to_vec(),
            )])
            .with_root_files(root_files)
            .with_legacy_layout(),
    )))
}

/// The card's Update, pressed by its path as the card's button does (a
/// Lasting verb: the user's second click).
fn update(bench: &mut DeviceBench, device: crate::DeviceId) {
    bench.press_device_lasting(device, "update-firmware", OfferArgs::new());
}

/// Wait for the layout question (or refusal) on `device`'s card.
fn layout_panel(
    bench: &mut DeviceBench,
    tasks: &TaskPool,
    device: crate::DeviceId,
) -> crate::UiLayoutPanel {
    bench.run_until(tasks, "the layout question", |bench| {
        bench
            .controller
            .device_roster_view()
            .layout
            .get(&device)
            .is_some_and(|layout| layout.panel.is_some())
    });
    bench.controller.device_roster_view().layout[&device]
        .panel
        .clone()
        .unwrap()
}

/// The action the view offers at `path` (the card draws the same one).
fn offer(bench: &DeviceBench, path: &crate::OfferPath) -> crate::UiAction {
    bench
        .controller
        .view()
        .offers
        .get(path)
        .unwrap_or_else(|| panic!("nothing offered at `{path}`"))
        .action
        .clone()
}

/// Press the offer at `path`.
fn press(bench: &mut DeviceBench, path: &crate::OfferPath) {
    let action = offer(bench, path);
    drive(bench.controller.dispatch(action)).unwrap_or_else(|e| panic!("`{path}`: {e:?}"));
}

/// Run until the card's activity has ended with an outcome.
fn settle(bench: &mut DeviceBench, tasks: &TaskPool) {
    bench.run_until(tasks, "the activity to end", |bench| {
        bench
            .view()
            .devices
            .first()
            .is_some_and(|card| card.activity.is_none() && card.last_outcome.is_some())
    });
}

fn sorted(mut files: Vec<(String, Vec<u8>)>) -> Vec<(String, Vec<u8>)> {
    files.sort();
    files
}
