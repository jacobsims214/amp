//! Scrolling the transcript from the keyboard, and the "↓ new output" pill (#2185).
//!
//! The transcript is rpi-tui's primary [`ScrollView`] (follow-end). The wheel scrolls it 3 lines;
//! PageUp/PageDown a page (the viewport less 2 lines of overlap), Ctrl+U/Ctrl+D half a page, and
//! End (or Ctrl+End) jumps back to the latest output, which follows the stream again.
//!
//! While the transcript is scrolled up and something new is added to it (a streamed reply, a tool
//! call, a notice), [`TranscriptScroll::pill`] is [`NEW_OUTPUT`]. It is drawn centred on the
//! transcript's last row: in the terminal by rpi-tui's own jump-to-end indicator (so clicking it
//! jumps too), in [`crate::ChatView::render_frame`] by [`paint_pill`]. Reaching the bottom again,
//! by any route, takes it away.

use std::sync::{
    Arc, Mutex, OnceLock, Weak,
    atomic::{AtomicU64, Ordering},
};

use rpi_tui::{
    Component, LayoutBox, LayoutFrame, ScrollView, composite_tui_line, theme, visible_width,
};

use crate::inset::{FLUSH_LEFT, Padding};
use crate::selection::{self, Press, Selection};
use crate::wrap::{RowMeta, take_row_meta};

/// The pill shown while the transcript is scrolled up and new output has arrived below.
pub const NEW_OUTPUT: &str = " ↓ new output · End ";

/// Wheel lines per notch (as before #2185).
pub const WHEEL_LINES: i32 = 3;

/// Where the transcript was when it was scrolled away from the end.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Mark {
    /// [`TranscriptScroll::touch`]'s count then.
    generation: u64,
    /// The transcript's height then.
    height: usize,
}

/// A saved scroll position ([`TranscriptScroll::position`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScrollPos {
    pub top: usize,
    pub content: usize,
    pub viewport: usize,
    pub at_end: bool,
}

/// The transcript's scroll position and whether output arrived while it was scrolled up.
/// Cloneable: the clones share their state (the terminal's pill label holds one).
#[derive(Clone)]
pub struct TranscriptScroll {
    view: Arc<ScrollView>,
    /// Bumped whenever something is added to or streamed into the transcript.
    generation: Arc<AtomicU64>,
    /// Set while scrolled up: what the transcript was when the person left the end.
    mark: Arc<Mutex<Option<Mark>>>,
}

impl TranscriptScroll {
    pub fn new(view: Arc<ScrollView>) -> Self {
        Self {
            view,
            generation: Arc::new(AtomicU64::new(0)),
            mark: Arc::new(Mutex::new(None)),
        }
    }

    /// The scroll view itself (for the layout).
    pub fn view(&self) -> &Arc<ScrollView> {
        &self.view
    }

    /// Something was added to the transcript or streamed into it.
    pub fn touch(&self) {
        self.generation.fetch_add(1, Ordering::Relaxed);
    }

    /// Whether the view is following the end (new output scrolls into view).
    pub fn at_end(&self) -> bool {
        self.view.is_following_end()
    }

    /// The first transcript line shown.
    pub fn top(&self) -> usize {
        self.view.scroll_top()
    }

    /// Lines the transcript can show at once (0 before the first layout).
    pub fn viewport(&self) -> usize {
        self.view.viewport_height()
    }

    /// Scrolls by `lines` (negative = up, towards older output).
    pub fn scroll_by(&self, lines: i32) {
        self.view.scroll_by(lines);
        self.note_position();
    }

    /// A page: the viewport less two lines, so the last lines of the old page stay in sight.
    pub fn page(&self) -> i32 {
        self.viewport().saturating_sub(2).max(1) as i32
    }

    /// Half the viewport.
    pub fn half_page(&self) -> i32 {
        (self.viewport() / 2).max(1) as i32
    }

    /// Puts transcript line `line` at the top of the view (a thinking header that opened, #2345).
    pub fn scroll_to(&self, line: usize) {
        self.view.scroll_to(line);
        self.note_position();
    }

    /// PageUp (`-1`) / PageDown (`1`).
    pub fn page_by(&self, pages: i32) {
        self.scroll_by(pages * self.page());
    }

    /// Ctrl+U (`-1`) / Ctrl+D (`1`).
    pub fn half_page_by(&self, halves: i32) {
        self.scroll_by(halves * self.half_page());
    }

    /// Where the view is now, to come back to with [`Self::restore`] (#2347: a worker's session
    /// shown in its place and closed again).
    pub fn position(&self) -> ScrollPos {
        ScrollPos {
            top: self.view.scroll_top(),
            content: self.view.content_height(),
            viewport: self.view.viewport_height(),
            at_end: self.at_end(),
        }
    }

    /// Back to `pos`. The transcript only grows, so its old top is still a valid place; at the
    /// end, it follows the end again.
    pub fn restore(&self, pos: ScrollPos) {
        if pos.at_end {
            self.to_end();
            return;
        }
        self.view.update_layout(pos.content, pos.viewport, None);
        self.view.scroll_to(pos.top);
        self.note_position();
    }

    /// End: back to the latest output, following the stream again.
    pub fn to_end(&self) {
        self.view.scroll_to_end();
        self.clear_mark();
    }

    /// [`NEW_OUTPUT`] while scrolled up with new output below, else `None`.
    pub fn pill(&self) -> Option<&'static str> {
        if self.at_end() {
            self.clear_mark();
            return None;
        }
        let mark = (*self.mark.lock().unwrap_or_else(|e| e.into_inner()))?;
        let newer = self.generation.load(Ordering::Relaxed) != mark.generation;
        (newer && self.view.content_height() > mark.height).then_some(NEW_OUTPUT)
    }

    /// The pill styled for the terminal, or `""` (nothing drawn): rpi-tui's indicator label.
    pub fn pill_label(&self) -> String {
        match self.pill() {
            Some(text) => styled(text),
            None => String::new(),
        }
    }

    /// After a scroll: leaving the end remembers where the transcript was; reaching it forgets.
    fn note_position(&self) {
        if self.at_end() {
            self.clear_mark();
            return;
        }
        let mut mark = self.mark.lock().unwrap_or_else(|e| e.into_inner());
        if mark.is_none() {
            *mark = Some(Mark {
                generation: self.generation.load(Ordering::Relaxed),
                height: self.view.content_height(),
            });
        }
    }

    fn clear_mark(&self) {
        *self.mark.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
}

/// The pill in the theme's accent, inverted so it stands out from the transcript text.
fn styled(text: &str) -> String {
    let c = theme().colors;
    format!("\x1b[7m{}\x1b[27m", c.accent.fg(&rpi_tui::bold(text)))
}

/// Draws `pill` centred on the last row of the frame's primary scroll view, the way rpi-tui's
/// jump-to-end indicator does in the terminal. For [`crate::ChatView::render_frame`] (tests and
/// `--snapshot`); the terminal draws its own.
pub fn paint_pill(frame: &LayoutFrame, lines: &mut [String], pill: &str) {
    let Some(view) = primary_box(&frame.root) else {
        return;
    };
    let clip = view.clip;
    if clip.width == 0 || clip.height == 0 {
        return;
    }
    let row = clip.y + clip.height - 1;
    let Some(line) = lines.get_mut(row) else {
        return;
    };
    let label = styled(pill);
    let width = visible_width(&label).min(clip.width);
    let column = clip.x + (clip.width - width) / 2;
    *line = composite_tui_line(line, &label, column, width, frame.width);
}

/// Select-to-copy's highlight (story #580, #4215): sits between the transcript's [`ScrollView`]
/// and its [`crate::inset::Inset`], so every chat (the manager's, a worker's session, a restored
/// one) goes through it.
///
/// On every render it takes the in-band row markers ([`crate::wrap::encode_row_meta`]) off the
/// rows, so none reaches the scroll view's cache or the terminal, and keeps the rows and their
/// [`RowMeta`] for [`Self::text`]. A marked row's nonzero `prefix` gets the inset's padding
/// added, since it is measured inside the inset. The selection is held in content coordinates and painted in
/// reverse video ([`selection::paint`]), so it scrolls with the text.
///
/// AMP #6107: the work per frame does not grow with the transcript. Stripping is a pure function
/// of the raw row and the pad, so the rows a render shares with the last one (the common prefix
/// and suffix: everything but the streamed tail or a toggled block) keep their stripped text and
/// meta, and only the changed rows are parsed. With the scroll view known ([`Self::set_view`]),
/// the highlight is painted on the rows in sight only. Selection coordinates stay in content
/// rows, so a selection whose start is scrolled off still copies all of its text.
///
/// A selection change needs a full render of the scroll view's child (amp's `repaint()`), not
/// a pure-scroll frame, which reuses the cached rows. A render at another width clears the
/// selection: its coordinates belong to the old wrapping.
pub struct SelectionLayer {
    child: Arc<dyn Component>,
    padding: Padding,
    /// The scroll view showing this layer, for the rows in sight (#6107). Weak: it owns us.
    view: OnceLock<Weak<ScrollView>>,
    state: Mutex<LayerState>,
}

#[derive(Default)]
struct LayerState {
    /// The width of the last render, and its rows (markers taken out) with their meta.
    width: Option<usize>,
    rows: Vec<String>,
    meta: Vec<RowMeta>,
    /// The last render's rows as the child gave them (markers in), and the pad then: what
    /// `rows` and `meta` were made from, so unchanged rows are not stripped again (#6107).
    raw: Vec<String>,
    pad: usize,
    /// The press in progress or the selection made, in content coordinates.
    press: Option<Press>,
    /// The last render's work: rows stripped, rows painted (#6107; the tests read them).
    stripped: usize,
    painted: usize,
}

impl SelectionLayer {
    /// `padding` is the wrapped inset's, to add to marked rows' prefixes.
    pub fn new(child: Arc<dyn Component>, padding: Padding) -> Self {
        Self {
            child,
            padding,
            view: OnceLock::new(),
            state: Mutex::new(LayerState::default()),
        }
    }

    /// The scroll view this layer is the child of: the highlight is then painted on the rows in
    /// sight only (#6107). Without one, the whole selection is painted. Set once.
    pub fn set_view(&self, view: &Arc<ScrollView>) {
        let _ = self.view.set(Arc::downgrade(view));
    }

    /// The content rows the scroll view will show for `content` rows, as `update_layout` will
    /// place them after this render; `None` before the view has a viewport.
    fn in_sight(&self, content: usize) -> Option<std::ops::Range<usize>> {
        let view = self.view.get()?.upgrade()?;
        let height = view.viewport_height();
        if height == 0 {
            return None;
        }
        let max = content.saturating_sub(height);
        let top = if view.follows_end() && view.is_following_end() {
            max
        } else {
            view.scroll_top().min(max)
        };
        Some(top..(top + height).min(content))
    }

    fn state(&self) -> std::sync::MutexGuard<'_, LayerState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The last render's work as (rows stripped, rows painted) (#6107; read by the
    /// long-transcript regression test, AMP #6124).
    pub fn last_work(&self) -> (usize, usize) {
        let state = self.state();
        (state.stripped, state.painted)
    }

    /// Button down at content cell `at`: a pending press, nothing selected or painted yet.
    pub fn start(&self, at: selection::Pos) {
        self.state().press = Some(Press::down(at));
    }

    /// The pointer moved to `to`. Moving to another cell than the press starts the selection.
    /// Without a press first, this does nothing.
    pub fn extend(&self, to: selection::Pos) {
        let mut state = self.state();
        state.press = state.press.map(|p| p.drag(to));
    }

    /// The selection, once the pointer has left the pressed cell.
    pub fn selection(&self) -> Option<Selection> {
        self.state().press.and_then(|p| p.selection())
    }

    /// Forgets the press and the selection.
    pub fn clear(&self) {
        self.state().press = None;
    }

    /// The selected text as the last render showed it ([`selection::extract`]). `None` for no
    /// selection, or one of nothing but whitespace.
    pub fn text(&self) -> Option<String> {
        let state = self.state();
        let sel = state.press?.selection()?;
        selection::extract(&state.rows, &state.meta, sel)
    }

    /// Rows in the last render (0 before one).
    pub fn rows(&self) -> usize {
        self.state().rows.len()
    }

    /// The visible width of content row `row` in the last render.
    pub fn row_width(&self, row: usize) -> usize {
        self.state().rows.get(row).map_or(0, |r| visible_width(r))
    }
}

/// `line` without any row markers, and the meta of its last (outermost) one.
fn strip_markers(line: String) -> (String, Option<RowMeta>) {
    let (mut row, meta) = take_row_meta(&line);
    if meta.is_none() {
        return (line, None);
    }
    loop {
        match take_row_meta(&row) {
            (rest, Some(_)) => row = rest,
            _ => return (row, meta),
        }
    }
}

/// A raw row stripped, with the inset's `pad` added to a marked row's decoration prefix.
fn strip_row(line: String, pad: usize) -> (String, RowMeta) {
    let (row, m) = strip_markers(line);
    let m = m.map(|mut m| {
        // A count of 0 means nothing marked to skip (leading spaces are handled by
        // extract), so only real decoration counts move with the inset.
        if m.prefix > 0 && !row.is_empty() && !row.starts_with(FLUSH_LEFT) {
            m.prefix += pad;
        }
        m
    });
    (row, m.unwrap_or_default())
}

/// `sel` painted on `rows[range]` only: the rows in sight (#6107). A selection end outside the
/// range is clamped to its edge, so a selection that starts above it fills its first row from
/// column 0, and one that ends below fills its last row. Returns the rows painted.
fn paint_range(rows: &mut [String], sel: Selection, range: std::ops::Range<usize>) -> usize {
    let (start, end) = sel.normalized();
    let range = range.start.min(rows.len())..range.end.min(rows.len());
    if range.is_empty() || end.row < range.start || start.row >= range.end {
        return 0;
    }
    let from = if start.row < range.start {
        selection::Pos::new(0, 0)
    } else {
        selection::Pos::new(start.row - range.start, start.col)
    };
    let to = if end.row >= range.end {
        selection::Pos::new(range.len() - 1, usize::MAX - 1)
    } else {
        selection::Pos::new(end.row - range.start, end.col)
    };
    let slice = &mut rows[range];
    selection::paint(slice, Selection::new(from, to));
    to.row - from.row + 1
}

impl Component for SelectionLayer {
    fn render(&self, width: usize) -> Vec<String> {
        let lines = self.child.render(width);
        let pad = self.padding.at(width);
        let in_sight = self.in_sight(lines.len());
        let mut state = self.state();
        if state.width.is_some_and(|w| w != width) {
            state.press = None;
        }
        state.width = Some(width);
        // #6107: what this render shares with the last one, by row, from the top and from the
        // bottom. Those rows keep their stripped text and meta; only the rows between are parsed.
        // A pad change (the flush toggle) changes every marked prefix, so nothing is kept.
        let mut old_rows = std::mem::take(&mut state.rows);
        let old_meta = std::mem::take(&mut state.meta);
        let old_raw = std::mem::take(&mut state.raw);
        let (head, tail) = if state.pad == pad && old_rows.len() == old_raw.len() {
            let shared = lines.len().min(old_raw.len());
            let head = lines
                .iter()
                .zip(&old_raw)
                .take_while(|(a, b)| a == b)
                .count();
            let tail = lines[head..]
                .iter()
                .rev()
                .zip(old_raw[head..].iter().rev())
                .take(shared - head)
                .take_while(|(a, b)| a == b)
                .count();
            (head, tail)
        } else {
            (0, 0)
        };
        state.pad = pad;
        let (n, m) = (lines.len(), old_raw.len());
        let mut rows = Vec::with_capacity(n);
        let mut meta = Vec::with_capacity(n);
        let mut stripped = 0;
        for (i, line) in lines.iter().enumerate() {
            let old = if i < head {
                Some(i)
            } else if i >= n - tail {
                Some(m - (n - i))
            } else {
                None
            };
            match old {
                Some(j) => {
                    rows.push(std::mem::take(&mut old_rows[j]));
                    meta.push(old_meta[j]);
                }
                None => {
                    let (row, m) = strip_row(line.clone(), pad);
                    rows.push(row);
                    meta.push(m);
                    stripped += 1;
                }
            }
        }
        // The one owned copy per frame the `Component` API needs (the scroll view keeps it).
        let mut out = rows.clone();
        let sel = state.press.and_then(|p| p.selection());
        state.painted = match (sel, in_sight) {
            (Some(sel), Some(range)) => paint_range(&mut out, sel, range),
            (Some(sel), None) => paint_range(&mut out, sel, 0..usize::MAX),
            (None, _) => 0,
        };
        state.rows = rows;
        state.meta = meta;
        state.raw = lines;
        state.stripped = stripped;
        out
    }

    fn handle_input(&self, data: &str) -> bool {
        self.child.handle_input(data)
    }

    fn wants_key_release(&self) -> bool {
        self.child.wants_key_release()
    }

    fn invalidate(&self) {
        self.child.invalidate();
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

fn primary_box(node: &LayoutBox) -> Option<&LayoutBox> {
    if node.scroll_view.as_ref().is_some_and(|s| s.is_primary()) {
        return Some(node);
    }
    node.children.iter().find_map(primary_box)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::inset::Inset;
    use crate::selection::Pos;
    use crate::wrap::{encode_row_meta, reflow_row_marked, wrap_marked};

    struct Marked(String, bool);

    impl Component for Marked {
        fn render(&self, width: usize) -> Vec<String> {
            let (rows, meta) = if self.1 {
                reflow_row_marked(&self.0, width)
            } else {
                wrap_marked(&self.0, width)
            };
            rows.into_iter()
                .zip(meta)
                .map(|(r, m)| format!("{r}{}", encode_row_meta(&m)))
                .collect()
        }

        fn invalidate(&self) {}

        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
    }

    fn layer(text: &str, reflow: bool, pad: usize) -> SelectionLayer {
        let padding = Padding::new(pad);
        let inset = Arc::new(Inset::new(
            Arc::new(Marked(text.into(), reflow)),
            padding.clone(),
        ));
        SelectionLayer::new(inset, padding)
    }

    #[test]
    fn inset_padding_is_part_of_marked_rows_prefix() {
        let words: Vec<String> = (0..30).map(|i| format!("w{i:02}")).collect();
        let text = words.join(" ");
        let item = format!("• {text}");
        for (text, reflow) in [(text.as_str(), false), (item.as_str(), true)] {
            let layer = layer(text, reflow, 4);
            let rows = layer.render(50);
            assert!(rows.len() > 2, "{rows:?}");
            assert_eq!(layer.rows(), rows.len());
            assert!(rows.iter().all(|r| !r.contains("\x1b_amp:")));
            // Padding 4 is halved at 80 columns or fewer.
            assert!(
                rows.iter()
                    .all(|r| r.starts_with("  ") && !r.starts_with("   w"))
            );
            layer.start(Pos::new(0, 0));
            layer.extend(Pos::new(rows.len(), 0));
            assert_eq!(layer.text().as_deref(), Some(text));
        }
    }

    #[test]
    fn width_change_clears_and_unmarked_rows_default_to_newlines() {
        let layer = SelectionLayer::new(
            Arc::new(Marked(String::new(), false)) as Arc<dyn Component>,
            Padding::new(0),
        );
        layer.render(60);
        layer.start(Pos::new(0, 0));
        layer.extend(Pos::new(0, 1));
        assert!(layer.selection().is_some());
        layer.render(60);
        assert!(layer.selection().is_some());
        layer.render(61);
        assert_eq!(layer.selection(), None);
    }

    /// Rows the test can change: each is a marked word, `row{i}`.
    struct Rows(Mutex<Vec<String>>);

    impl Rows {
        fn new(n: usize) -> Arc<Self> {
            Arc::new(Self(Mutex::new(
                (0..n).map(|i| format!("row{i:04}")).collect(),
            )))
        }
    }

    impl Component for Rows {
        fn render(&self, _width: usize) -> Vec<String> {
            let meta = RowMeta::default();
            self.0
                .lock()
                .unwrap()
                .iter()
                .map(|r| format!("{r}{}", encode_row_meta(&meta)))
                .collect()
        }

        fn invalidate(&self) {}

        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
    }

    /// A layer over `rows` inside a primary scroll view with a `height`-row viewport.
    fn scrolled(rows: &Arc<Rows>, height: usize) -> (Arc<SelectionLayer>, Arc<ScrollView>) {
        let layer = Arc::new(SelectionLayer::new(
            rows.clone() as Arc<dyn Component>,
            Padding::new(0),
        ));
        let view = Arc::new(ScrollView::primary(layer.clone()));
        layer.set_view(&view);
        view.render_with_viewport(40, height);
        (layer, view)
    }

    fn work(layer: &SelectionLayer) -> (usize, usize) {
        let state = layer.state();
        (state.stripped, state.painted)
    }

    #[test]
    fn selection_layer_work_follows_the_viewport_not_the_transcript() {
        let rows = Rows::new(5_000);
        let (layer, view) = scrolled(&rows, 10);
        assert_eq!(work(&layer).0, 5_000, "the first render strips every row");
        // Nothing changed: nothing is parsed again.
        let shown = view.render_with_viewport(40, 10);
        assert_eq!(work(&layer).0, 0);
        assert_eq!(shown.last().map(String::as_str), Some("row4999"));
        // Streaming: the last row changes and one is added; only those two are parsed.
        {
            let mut r = rows.0.lock().unwrap();
            r[4_999] = "row4999 more".into();
            r.push("row5000".into());
        }
        let shown = view.render_with_viewport(40, 10);
        assert_eq!(work(&layer).0, 2);
        assert_eq!(shown.last().map(String::as_str), Some("row5000"));
        // A block in the middle grows by one row: the shared head and tail are kept.
        rows.0.lock().unwrap().insert(2_500, "inserted".into());
        view.render_with_viewport(40, 10);
        assert_eq!(work(&layer).0, 1);
        assert_eq!(layer.rows(), 5_002);
        assert!(!layer.state().rows.iter().any(|r| r.contains("\x1b_amp:")));
        // Select everything: only the 10 rows in sight are painted.
        layer.start(Pos::new(0, 0));
        layer.extend(Pos::new(5_001, 7));
        let shown = view.render_with_viewport(40, 10);
        assert_eq!(work(&layer), (0, 10));
        assert!(shown.iter().all(|r| r.contains("\x1b[7m")), "{shown:?}");
    }

    #[test]
    fn selection_started_above_the_viewport_copies_all_of_it() {
        let rows = Rows::new(100);
        let (layer, view) = scrolled(&rows, 10);
        // Press on row 50, scroll to the end (follow), drag to row 95.
        layer.start(Pos::new(50, 3));
        layer.extend(Pos::new(95, 6));
        let shown = view.render_with_viewport(40, 10);
        assert_eq!(view.scroll_top(), 90);
        // The rows in sight from 90 to 95 are painted. Row 90 is painted from column 0.
        assert_eq!(work(&layer).1, 6);
        assert!(
            shown[0].contains("\x1b[7mrow0090\x1b[27m"),
            "{:?}",
            shown[0]
        );
        assert!(!shown[6].contains("\x1b[7m"));
        let text = layer.text().unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 46, "{text:?}");
        assert_eq!(lines[0], "0050");
        assert_eq!(lines[45], "row0095");
        // Scrolled up past the selection's end: nothing in sight is painted, the copy is the same.
        view.scroll_to(0);
        let shown = view.render_with_viewport(40, 10);
        assert_eq!(work(&layer).1, 0);
        assert!(shown.iter().all(|r| !r.contains("\x1b[7m")));
        assert_eq!(layer.text(), Some(text));
    }

    #[test]
    fn a_pad_change_strips_every_row_again() {
        let rows = Rows::new(20);
        let layer = SelectionLayer::new(rows.clone() as Arc<dyn Component>, Padding::new(0));
        layer.render(100);
        layer.render(100);
        assert_eq!(work(&layer).0, 0);
        layer.padding.set(2);
        layer.render(100);
        assert_eq!(work(&layer).0, 20);
    }
}
