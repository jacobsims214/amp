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

use std::sync::Arc;

use amp_tui::ChatView;
use amp_tui::selection::Pos;
use amp_tui::transcript::WrapText;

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
