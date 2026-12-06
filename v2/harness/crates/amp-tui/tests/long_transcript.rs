//! Req #7 (story #744, AMP #6124): the repaint cost stays flat in a very long transcript.
//!
//! A multi-day session holds tens of thousands of transcript blocks. A repaint with nothing
//! changed, or after a scroll or a selection, must not ask every block for its rows, rejoin them,
//! or strip and paint every row. This test builds 20,000 settled blocks in a real `ChatView` and
//! renders it the way the terminal loop does (`render_frame`). It asserts on work counters,
//! never on wall-clock time:
//!
//! - `transcript_builds()` (#6089): how many times the transcript rebuilt its joined rows.
//! - `selection_work()` (#6107): the rows the selection layer stripped and painted last render.
//! - A black-box probe that needs no counter: some settled blocks are changed in place *without*
//!   a revision bump. A repaint that asks the blocks for their rows would show the new text. The
//!   cached transcript keeps showing the old text until something bumps the revision. A control
//!   at the end bumps it and the new text appears, so the stale rows come from the transcript
//!   cache and from no other cache further up the tree.
//!
//! How this fails against the behavior before #c1 (#6089 transcript cache, #6107 incremental
//! selection layer):
//! - Before #6089 the transcript was a plain rpi-tui `Container` that called `render` on all
//!   20,000 children and joined their rows on every frame. The probe then shows `MUTATED-…` on
//!   the unchanged repaint and after the scroll, so the `!contains("MUTATED")` assertions fail.
//!   `transcript_builds` did not exist either.
//! - Before #6107 the selection layer stripped the in-band row markers from every row on every
//!   render and painted the whole selection. `selection_work()` then reports about 20,000 rows
//!   stripped on each repaint instead of 0, and about 20,000 rows painted for the select-all
//!   instead of at most one viewport.

use std::collections::BTreeMap;
use std::sync::Arc;

use amp_tui::amp_render::{ApprovalNotice, MarkerKind, TicketMarker};
use amp_tui::roster::NoticeKind;
use amp_tui::selection::Pos;
use amp_tui::transcript::WrapText;
use amp_tui::{ChatView, Phase, WorkerEntry};
use rpi_agent::AgentEvent;
use serde_json::json;

const W: usize = 100;
const H: usize = 30;
/// Blocks in the transcript: a multi-day session.
const N: usize = 20_000;
/// The block the scroll brings into sight.
const MID: usize = 10_000;

fn label(i: usize) -> String {
    format!("block-{i:05}")
}

fn shows(frame: &[String], text: &str) -> bool {
    frame.iter().any(|row| row.contains(text))
}

#[test]
fn repaint_cost_stays_flat_for_a_very_long_transcript() {
    let view = ChatView::new();
    // One row each (no blank rows around), all settled.
    let blocks: Vec<Arc<WrapText>> = (0..N)
        .map(|i| Arc::new(WrapText::new(label(i), 1, 0)))
        .collect();
    for block in &blocks {
        view.add_to_transcript(block.clone());
    }

    // First frame: the transcript is joined once, and every row is stripped once.
    let frame = view.render_plain(W, H);
    assert!(shows(&frame, &label(N - 1)), "follows the end: {frame:#?}");
    let builds = view.transcript_builds();
    assert!(builds >= 1, "the first frame builds the joined rows");
    let (stripped, _) = view.selection_work();
    assert!(
        stripped >= N,
        "the first frame strips every row: {stripped}"
    );
    let revision = view.transcript_revision();
    let top = view.scroll().top();
    let viewport = view.scroll().viewport();
    assert!(viewport > 0 && viewport < H, "viewport {viewport}");
    assert!(top >= N - viewport, "scrolled to the end: top {top}");

    // The probe: change two settled blocks in place, with no revision bump. The one in sight
    // now and the one the scroll will bring into sight.
    blocks[N - 1].set_text("MUTATED-last");
    blocks[MID].set_text("MUTATED-mid");
    assert_eq!(view.transcript_revision(), revision);

    // A repaint with nothing changed: no rebuild, no row stripped, no block asked for its rows.
    let layouts = view.layout_count();
    for _ in 0..3 {
        let frame = view.render_plain(W, H);
        assert!(shows(&frame, &label(N - 1)), "{frame:#?}");
        assert!(
            !shows(&frame, "MUTATED"),
            "a block was re-rendered: {frame:#?}"
        );
        assert_eq!(
            view.transcript_builds(),
            builds,
            "rebuilt on an unchanged repaint"
        );
        assert_eq!(
            view.selection_work(),
            (0, 0),
            "stripped or painted on an unchanged repaint"
        );
    }
    assert_eq!(
        view.layout_count(),
        layouts + 3,
        "one layout per frame, nothing more"
    );

    // Scroll up to bring the middle of the transcript into sight. The block at the bottom row
    // moves from N-1 to MID.
    view.scroll().scroll_to(top - (N - 1 - MID));
    let frame = view.render_plain(W, H);
    assert!(
        shows(&frame, &label(MID)),
        "scrolled to the middle: {frame:#?}"
    );
    assert!(!shows(&frame, &label(N - 1)));
    assert!(
        !shows(&frame, "MUTATED"),
        "a block was re-rendered on scroll: {frame:#?}"
    );
    assert_eq!(view.transcript_builds(), builds, "rebuilt on a scroll");
    assert_eq!(
        view.selection_work(),
        (0, 0),
        "stripped or painted on a scroll"
    );
    assert_eq!(view.transcript_revision(), revision);

    // Select the whole transcript. Only the rows in sight are painted, nothing is stripped again,
    // and the copy still reaches rows far off screen.
    view.select_start(Pos::new(0, 0));
    view.select_extend(Pos::new(top + viewport - 1, W));
    let rendered = view.render_frame(W, H);
    let (stripped, painted) = view.selection_work();
    assert_eq!(stripped, 0, "a selection re-stripped rows");
    assert!(
        painted > 0 && painted <= viewport,
        "painted {painted} rows for a {viewport}-row viewport"
    );
    assert!(
        rendered.iter().any(|row| row.contains("\x1b[7m")),
        "the highlight shows"
    );
    assert_eq!(view.transcript_builds(), builds, "rebuilt on a selection");
    let copied = view.select_text().expect("a selection");
    assert!(copied.contains(&label(0)) && copied.contains(&label(N - 1)));
    view.clear_selection();

    // Control: adding a block bumps the revision, the transcript rebuilds once, and the
    // in-place change made earlier now shows. So the stale rows above came from the transcript's
    // cache, and the render path does reach the blocks when something really changed.
    view.add_to_transcript(Arc::new(WrapText::new("tail", 1, 0)));
    view.scroll().to_end();
    let frame = view.render_plain(W, H);
    assert!(view.transcript_revision() > revision);
    assert_eq!(
        view.transcript_builds(),
        builds + 1,
        "one rebuild for one change"
    );
    assert!(shows(&frame, "tail"), "{frame:#?}");
    assert!(shows(&frame, "MUTATED-last"), "{frame:#?}");
}

/// Blocks in the manager-session transcript.
const M: usize = 4_000;
/// A dispatch (with its notices, marker and approval notice) every this many blocks.
const EVERY: usize = 20;

fn worker(task_id: i64, phase: Phase, state: &str) -> WorkerEntry {
    WorkerEntry {
        task_id,
        name: format!("ticket {task_id}"),
        agent_id: "amp:amp-worker-backend".into(),
        phase,
        state: state.into(),
        outcome: (phase == Phase::Finished).then(|| "completed".into()),
        local: true,
        ..WorkerEntry::default()
    }
}

fn call(view: &mut ChatView, id: &str, name: &str, args: serde_json::Value, result: &str) {
    view.apply(&AgentEvent::ToolExecutionStart {
        tool_call_id: id.into(),
        tool_name: name.into(),
        args,
    });
    view.apply(&AgentEvent::ToolExecutionEnd {
        tool_call_id: id.into(),
        tool_name: name.into(),
        result: rpi_agent::AgentToolResult::text(result),
        is_error: false,
    });
}

/// AMP #6182: a manager session is mostly dispatches, worker notices, ticket markers and
/// approval notices. Once their workers finish they are cached like plain text: an unchanged
/// repaint rebuilds nothing and draws no entry fresh, and the WrapText probe stays stale. Only
/// a worker still running is drawn every frame, and its row keeps updating.
///
/// Before #6182 every dispatch group (its worker row never cleared) and every notice type the
/// cache didn't know were live: `transcript_live_rendered()` was about 4 per dispatch (here
/// about 800) on every repaint instead of 0.
#[test]
fn finished_dispatches_and_notices_stay_cached_in_a_manager_session() {
    let mut view = ChatView::new();
    let meta = amp_core::meta::AmpMeta::default();
    let mut probes = Vec::new();
    let mut finished = BTreeMap::new();
    for i in 0..M {
        let block = Arc::new(WrapText::new(label(i), 1, 0));
        view.add_to_transcript(block.clone());
        probes.push(block);
        if i % EVERY != 0 {
            continue;
        }
        let task = 10_000 + i as i64;
        call(
            &mut view,
            &format!("l{i}"),
            "amp_list_tasks",
            json!({ "project_id": 2 }),
            "[]",
        );
        call(
            &mut view,
            &format!("d{i}"),
            "amp_dispatch_task",
            json!({ "task_id": task }),
            r#"{"dispatch_id":"d"}"#,
        );
        view.add_worker_notice(task, NoticeKind::Started);
        view.add_worker_notice(task, NoticeKind::Finished);
        view.add_to_transcript(Arc::new(TicketMarker::new(
            MarkerKind::Unavailable(task),
            &meta,
        )));
        view.add_to_transcript(Arc::new(ApprovalNotice::new(
            amp_core::approval::Refusal {
                kind: amp_core::approval::RefusalKind::PlanApproval,
                message: "The plan waits for approval.".into(),
                link: None,
                project_id: Some(2),
                ticket_id: None,
                per_ticket: false,
            },
            None,
        )));
        finished.insert(task, worker(task, Phase::Finished, "completed after 3m10s"));
    }
    // One worker still running, dispatched last.
    let running = 99_999;
    call(
        &mut view,
        "d-running",
        "amp_dispatch_task",
        json!({ "task_id": running }),
        r#"{"dispatch_id":"d"}"#,
    );
    let mut entries = finished.clone();
    entries.insert(running, worker(running, Phase::Running, "running 3s"));
    view.roster().set(entries.clone());

    let frame = view.render_plain(W, H);
    assert!(
        shows(&frame, "running 3s"),
        "the running worker's row: {frame:#?}"
    );
    let builds = view.transcript_builds();
    assert_eq!(
        view.transcript_live_rendered(),
        1,
        "only the running dispatch is drawn fresh"
    );
    let revision = view.transcript_revision();

    // The probe: a settled block in sight changed in place with no bump.
    let last = probes.len() - 1;
    probes[last].set_text("MUTATED-last");
    assert!(shows(&frame, &label(last)), "{frame:#?}");

    // The running worker's row updates every frame; nothing else is rebuilt or redrawn.
    for s in 4..7 {
        entries.insert(
            running,
            worker(running, Phase::Running, &format!("running {s}s")),
        );
        view.roster().set(entries.clone());
        let frame = view.render_plain(W, H);
        assert!(shows(&frame, &format!("running {s}s")), "{frame:#?}");
        assert!(
            !shows(&frame, "MUTATED"),
            "a settled block was re-rendered: {frame:#?}"
        );
        assert_eq!(
            view.transcript_builds(),
            builds,
            "rebuilt on a running worker's tick"
        );
        assert_eq!(view.transcript_live_rendered(), 1);
    }
    assert_eq!(view.transcript_revision(), revision);

    // The last worker finishes: its group settles (one rebuild, no bump), then nothing is live.
    entries.insert(
        running,
        worker(running, Phase::Finished, "completed after 9s"),
    );
    view.roster().set(entries);
    let frame = view.render_plain(W, H);
    assert!(shows(&frame, "completed after 9s"), "{frame:#?}");
    assert_eq!(
        view.transcript_builds(),
        builds + 1,
        "one rebuild as it settles"
    );
    assert_eq!(view.transcript_live_rendered(), 0);
    let builds = view.transcript_builds();
    probes[last].set_text("MUTATED-again");
    for _ in 0..3 {
        let frame = view.render_plain(W, H);
        assert!(!shows(&frame, "MUTATED-again"), "re-rendered: {frame:#?}");
        assert_eq!(
            view.transcript_builds(),
            builds,
            "rebuilt on an unchanged repaint"
        );
        assert_eq!(
            view.transcript_live_rendered(),
            0,
            "an entry was drawn fresh"
        );
    }
    assert_eq!(view.transcript_revision(), revision);

    // Control: a bump shows the in-place change, so the stale rows came from the cache.
    view.add_to_transcript(Arc::new(WrapText::new("tail", 1, 0)));
    view.scroll().to_end();
    let frame = view.render_plain(W, H);
    assert!(shows(&frame, "MUTATED-again"), "{frame:#?}");
}
