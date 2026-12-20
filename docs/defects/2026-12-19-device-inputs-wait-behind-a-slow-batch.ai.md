---
status: open
found: 2026-12-19      # how: Yona's sitting with a dress board on lightplayer.app; the browser's saved device trace
area: lpa-studio-core app/studio/studio_actor.rs (`process_batch`) × whatever a batch awaits (the library host, a wire read)
class: device-fold-behind-slow-await
related:
  - 2026-10-06-a-board-out-of-range-flashes-a-transport-error.ai.md
---
# Device inputs wait behind a slow stage of the actor's batch

**Symptom** — a healthy ESP32-S3 on USB (rendering at 117 fps, answering a
hello to `lp-cli link capture` in 2 ms) sat on "Identifying" in
lightplayer.app for minutes, then connected on a later page load with nothing
changed on the board.

**What the trace shows** — the stuck page load's trace was not recovered (its
`localStorage` copy had rotated away before anyone read it). The page load
that worked was, and it holds the same shape with a harmless ending: identify
succeeded at 1.73 s, then the device model folded nothing for 13.0 s. Every
link event of those 13 s (the answer to the next hello, two heartbeats, the
board's log lines) is stamped 14.70 s, in the same batch as two cloud sync
errors stamped 14.69 s. Commands kept being *sent* meanwhile (`LibraryChanged`
at 6.0, 8.1, 10.8 and 13.4 s), so the page's thread was free: the actor was
inside one batch, awaiting.

**Why** — the actor runs one batch at a time and folds device inputs only at
the start of a batch. Each batch then awaits the registry writes
(`settle_device_records`), the lens steps, the project pull, the card feeds,
the Graph and the library snapshot (`settle_library`). While any one of them
waits, link events and timer fires queue: a board that has already said hello
reads "Identifying", and identify's own 5 s deadline cannot fire either,
because a timer fire is a queued command too. A wait that starts before the
hello folds therefore lasts as long as that await does, with no bound.

**Not yet known** — which await held the 13 s, and why it ended with cloud
sync's pass. The library host is the likely one (the registry write for the
board that had just merged, or the snapshot the `LibraryChanged`s asked for,
behind the sync's use of the same store), but the trace of the time could not
say.

**Instrumented, 2026-12-19** — the trace now names it: a `stall` line for any
batch stage that holds the actor a second or more (its stage, how long, and
how many device inputs were waiting), a `page-thread` stall when the page's
own thread does not yield for a second, and `lpDeviceTrace()` in the console
to download the saved trace of this page load and the one before
(`docs/recording-a-studio-session.ai.md`, "After the fact").

**Fix** — open. Once a `stall` line names the stage: either that await moves
off the batch, or device inputs are folded while it waits
(`fold_device_inputs_heard_during_the_pull` already does this after an
unanswered pull).
