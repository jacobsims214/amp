//! History replay, the harness side (protocol.md 6.6, #6245 / #6258): the latest page, the
//! "snapshot on attach" a paired browser asks for with `history {before: null}`.
//!
//! The link builds the page in its actor, between two events it hands to the outbox, and the
//! outbox fills in `through_seq` (the page's own seq − 1) when it signs it. So the page holds
//! exactly the chat as of every event signed before it:
//! 1. the session file's entries ([`crate::chat_event::session_history_entries`]) saved
//!    **before the open run** started (all of them when no run is open), including the chat from
//!    before `/remote` was turned on;
//! 2. the open run as the link sent it ([`LiveState`]): its `user_message` and `run_start`, its
//!    finished messages and tools and the message still streaming, all with their **live** ids,
//!    so the live events after the page continue them;
//! 3. the live state: `queue`, `worker_status`, an active `compaction`.
//!
//! Nothing of the open run comes from the file, and nothing before it from the link, so a
//! browser that replaces its transcript with the page and applies the later events sees every
//! message once.
//!
//! Older pages (`before: <cursor>`, 6.6.5, #6262) are static: [`older_page`] takes the whole
//! entries strictly before the cursor's entry, with no live tail and no `through_seq`.

use serde_json::Value;

use super::envelope::{AttachmentInfo, MAX_HISTORY_PAGE_BYTES};
use super::redact;
use super::uploads::safe_name;
use crate::chat_event::{
    ChatEvent, DELTA_MAX, HistoryEntry, NoticeLevel, QueueItem, WorkerChip, cut,
};

/// The harness refuses more than this many `history` commands a minute per device (6.6.3).
pub const HISTORY_PER_DEVICE_PER_MIN: f64 = 20.0;
/// A page holds at most this many ChatEvents, whatever its `limit` (6.6.6).
pub const PAGE_EVENTS_MAX: usize = 500;
/// The page body's byte budget: the envelope's 512 KiB less room for the other members, the
/// signature, and redaction markers that may be longer than what they replace.
pub const PAGE_BODY_BUDGET: usize = MAX_HISTORY_PAGE_BYTES - 16 * 1024;
/// The notice that marks a message cut to fit a page (6.6.6).
pub const TRUNCATED_CODE: &str = "history_truncated";
pub const TRUNCATED_TEXT: &str =
    "This message is too long to show here; the full text is on the laptop.";

/// The image types the link sniffs ([`super::uploads::sniff_image`]); a model line names one of
/// these exactly when the upload was sniffed as an image.
const IMAGE_MIMES: [&str; 4] = ["image/png", "image/jpeg", "image/gif", "image/webp"];

/// One `[attached: <name> (<mime>, <size> bytes) at <path>]` line
/// ([`super::uploads::PromptAttachment::model_line`]) as the `attachments` item it was made from.
/// The `upload_id` comes back from the file name `<upload_id>-<safe name>`; the name is the
/// line's (brackets and control characters already `_`).
fn attached_line(line: &str) -> Option<AttachmentInfo> {
    let inner = line.strip_prefix("[attached: ")?.strip_suffix(']')?;
    let (head, path) = inner.rsplit_once(" bytes) at ")?;
    let (head, size) = head.rsplit_once(", ")?;
    let size: u64 = size.parse().ok()?;
    let (name, mime) = head.rsplit_once(" (")?;
    if name.is_empty() || mime.is_empty() || !path.starts_with('/') {
        return None;
    }
    let file = path.rsplit('/').next().unwrap_or_default();
    let upload_id = file
        .strip_suffix(&safe_name(name))
        .and_then(|id| id.strip_suffix('-'))
        .or_else(|| file.split_once('-').map(|(id, _)| id))
        .filter(|id| super::uploads::is_plain_id(id))?;
    Some(AttachmentInfo {
        upload_id: upload_id.to_owned(),
        name: name.to_owned(),
        mime: mime.to_owned(),
        size,
        image: IMAGE_MIMES.contains(&mime),
    })
}

/// A saved remote prompt's text split back into what the live `user_message` carried (5.9.5):
/// the text without the trailing `[attached: …]` lines
/// ([`super::uploads::prompt_with_attachments`]), and those lines as `attachments`. Text with
/// no such lines comes back whole with an empty list.
pub fn split_attached(text: &str) -> (&str, Vec<AttachmentInfo>) {
    let mut rest = text;
    let mut found = Vec::new();
    loop {
        let (before, last) = match rest.rsplit_once('\n') {
            Some((b, l)) => (Some(b), l),
            None => (None, rest),
        };
        let Some(info) = attached_line(last) else {
            break;
        };
        found.push(info);
        match before {
            Some(b) => rest = b,
            None => {
                rest = "";
                break;
            }
        }
    }
    if found.is_empty() {
        return (text, found);
    }
    found.reverse();
    // `text` + a blank line + the lines; the lines alone when the text was empty.
    let rest = rest.strip_suffix('\n').unwrap_or(rest);
    (rest, found)
}

/// A tool event the feed cut short loses its trailing partial word, so a secret cut in half
/// can't slip past redaction (as the link does with live events).
pub fn tidy(event: ChatEvent) -> ChatEvent {
    match event {
        ChatEvent::ToolStart {
            message_id,
            tool_call_id,
            name,
            arguments_json,
            truncated: true,
        } => ChatEvent::ToolStart {
            arguments_json: redact::drop_partial_tail(&arguments_json).to_owned(),
            message_id,
            tool_call_id,
            name,
            truncated: true,
        },
        ChatEvent::ToolEnd {
            tool_call_id,
            name,
            is_error,
            text,
            truncated: true,
            full_bytes,
            refused_line,
        } => ChatEvent::ToolEnd {
            text: redact::drop_partial_tail(&text).to_owned(),
            tool_call_id,
            name,
            is_error,
            truncated: true,
            full_bytes,
            refused_line,
        },
        other => other,
    }
}

/// The run in progress, as the link sent it.
#[derive(Debug, Clone)]
struct OpenRun {
    /// When its first event got its feed number (Unix ms): file entries saved before this are
    /// not part of it.
    started_at_ms: i64,
    /// Opened by agent activity without a `user_message` / `run_start` the link saw (a compaction,
    /// or a run older than the feed's memory); a compaction's end closes it.
    implicit: bool,
    events: Vec<ChatEvent>,
}

/// What the latest page needs beyond the session file (6.6.4 items 2 and 3), kept from the
/// events the link sends (deltas after its redaction guard), in order.
#[derive(Debug, Clone, Default)]
pub struct LiveState {
    run: Option<OpenRun>,
    queue: Vec<QueueItem>,
    workers: Vec<WorkerChip>,
    /// `Some(manual)` while a compaction runs.
    compaction: Option<bool>,
}

impl LiveState {
    /// Takes in one chat event the link sent; `at_ms` is when the feed numbered it.
    pub fn observe(&mut self, event: &ChatEvent, at_ms: i64) {
        match event {
            ChatEvent::UserMessage { .. } => self.open(at_ms, false, event),
            ChatEvent::RunStart { .. } => match &mut self.run {
                Some(run)
                    if !run.implicit
                        && matches!(&run.events[..], [ChatEvent::UserMessage { .. }]) =>
                {
                    run.events.push(event.clone());
                }
                _ => self.open(at_ms, false, event),
            },
            ChatEvent::RunEnd { .. } => self.run = None,
            ChatEvent::TextDelta { message_id, delta }
            | ChatEvent::ThinkingDelta { message_id, delta } => {
                let thinking = matches!(event, ChatEvent::ThinkingDelta { .. });
                let run = self.run_or_implicit(at_ms);
                match run.events.last_mut() {
                    Some(ChatEvent::TextDelta {
                        message_id: id,
                        delta: d,
                    }) if !thinking && id == message_id && d.len() + delta.len() <= DELTA_MAX => {
                        d.push_str(delta)
                    }
                    Some(ChatEvent::ThinkingDelta {
                        message_id: id,
                        delta: d,
                    }) if thinking && id == message_id && d.len() + delta.len() <= DELTA_MAX => {
                        d.push_str(delta)
                    }
                    _ => run.events.push(event.clone()),
                }
            }
            ChatEvent::MessageStart { .. } | ChatEvent::ToolStart { .. } => {
                self.run_or_implicit(at_ms).events.push(event.clone());
            }
            ChatEvent::MessageEnd { .. }
            | ChatEvent::ToolEnd { .. }
            | ChatEvent::Retry { .. }
            | ChatEvent::Notice { .. } => {
                if let Some(run) = &mut self.run {
                    run.events.push(event.clone());
                }
            }
            ChatEvent::Queue { items } => self.queue = items.clone(),
            ChatEvent::WorkerStatus { workers } => self.workers = workers.clone(),
            ChatEvent::Compaction { active, manual } => {
                self.compaction = active.then_some(*manual);
                if !active && self.run.as_ref().is_some_and(|r| r.implicit) {
                    self.run = None;
                }
            }
        }
    }

    fn open(&mut self, at_ms: i64, implicit: bool, first: &ChatEvent) {
        self.run = Some(OpenRun {
            started_at_ms: at_ms,
            implicit,
            events: vec![first.clone()],
        });
    }

    fn run_or_implicit(&mut self, at_ms: i64) -> &mut OpenRun {
        self.run.get_or_insert_with(|| OpenRun {
            started_at_ms: at_ms,
            implicit: true,
            events: Vec::new(),
        })
    }

    /// When the open run started, if one is open.
    pub fn run_started_at(&self) -> Option<i64> {
        self.run.as_ref().map(|r| r.started_at_ms)
    }

    /// The page's live tail: the open run's events, then the queue (when not empty), the
    /// worker chips (when there are any) and an active compaction.
    pub fn tail(&self) -> Vec<ChatEvent> {
        let mut out: Vec<ChatEvent> = self
            .run
            .as_ref()
            .map(|r| r.events.clone())
            .unwrap_or_default();
        if !self.queue.is_empty() {
            out.push(ChatEvent::Queue {
                items: self.queue.clone(),
            });
        }
        if !self.workers.is_empty() {
            out.push(ChatEvent::WorkerStatus {
                workers: self.workers.clone(),
            });
        }
        if let Some(manual) = self.compaction {
            out.push(ChatEvent::Compaction {
                active: true,
                manual,
            });
        }
        out
    }
}

/// The latest page's members besides `ref`, `before` and `through_seq`.
#[derive(Debug, Clone, PartialEq)]
pub struct PageParts {
    pub events: Vec<Value>,
    pub cursor: Option<String>,
    pub entries: u64,
    pub truncated: bool,
}

fn value(e: &ChatEvent) -> Value {
    serde_json::to_value(e).unwrap_or(Value::Null)
}

/// One event's share of the page: its compact JSON and a separator.
fn size(v: &Value) -> usize {
    serde_json::to_string(v).map_or(0, |s| s.len()) + 1
}

fn sizes(vs: &[Value]) -> usize {
    vs.iter().map(size).sum()
}

fn truncated_notice() -> Value {
    value(&ChatEvent::notice(
        NoticeLevel::Info,
        Some(TRUNCATED_CODE),
        TRUNCATED_TEXT,
    ))
}

/// The cursor naming the position just before entry `index` (6.6.2).
pub fn cursor_before(index: u64) -> String {
    format!("e_{index}")
}

/// The latest page (6.6.4): the newest whole entries saved before the open run (all entries
/// when none is open) that fit `limit` (at most [`PAGE_EVENTS_MAX`]) and `budget` bytes together
/// with the live tail, which is always included. `entries` is the session file's, oldest first.
pub fn latest_page(
    entries: &[HistoryEntry],
    live: &LiveState,
    limit: u32,
    budget: usize,
) -> PageParts {
    let max_events = (limit as usize).clamp(1, PAGE_EVENTS_MAX);
    let mut tail: Vec<Value> = live.tail().iter().map(value).collect();
    let mut truncated = trim_tail(&mut tail, max_events, budget);
    let count = tail.len();
    let bytes = sizes(&tail);
    // The open run's own entries are in the tail with their live ids, never from the file.
    let eligible = match live.run_started_at() {
        Some(t) => {
            let end = entries
                .iter()
                .position(|e| e.saved_ms.is_some_and(|s| s >= t))
                .unwrap_or(entries.len());
            &entries[..end]
        }
        None => entries,
    };
    let (taken, cut) = fill(eligible, max_events, budget, count, bytes);
    truncated |= cut;
    let cursor = next_cursor(eligible, taken.len());
    let n_entries = taken.len() as u64;
    let events = taken.into_iter().rev().flatten().chain(tail).collect();
    PageParts {
        events,
        cursor,
        entries: n_entries,
        truncated,
    }
}

/// The newest whole entries of `eligible` that fit beside `count` events and `bytes` already
/// on the page, newest first, and whether the one taken had to be cut: when not even the newest
/// fits whole, it is cut to fit rather than leaving the page without an entry (6.6.6).
fn fill(
    eligible: &[HistoryEntry],
    max_events: usize,
    budget: usize,
    mut count: usize,
    mut bytes: usize,
) -> (Vec<Vec<Value>>, bool) {
    let mut taken: Vec<Vec<Value>> = Vec::new();
    for entry in eligible.iter().rev() {
        let vals: Vec<Value> = entry
            .events
            .iter()
            .cloned()
            .map(tidy)
            .map(|e| value(&e))
            .collect();
        let b = sizes(&vals);
        if count + vals.len() > max_events || bytes + b > budget {
            break;
        }
        count += vals.len();
        bytes += b;
        taken.push(vals);
    }
    if taken.is_empty()
        && let Some(newest) = eligible.last()
        && let Some(vals) = cut_entry(
            newest,
            max_events.saturating_sub(count),
            budget.saturating_sub(bytes),
        )
    {
        taken.push(vals);
        return (taken, true);
    }
    (taken, false)
}

/// The cursor for the page before one that took the newest `taken` entries of `eligible`;
/// `None` when it reached the first entry.
fn next_cursor(eligible: &[HistoryEntry], taken: usize) -> Option<String> {
    (taken < eligible.len()).then(|| match taken {
        // Nothing fit: the next page ends where this one would have started.
        0 => cursor_before(eligible.last().map_or(0, |e| e.index + 1)),
        n => cursor_before(eligible[eligible.len() - n].index),
    })
}

/// The entry index a cursor names, if it has the shape this harness gives them. Whether this
/// remote session issued it is the caller's check (6.6.2: `bad_cursor` otherwise).
pub fn cursor_index(cursor: &str) -> Option<u64> {
    let digits = cursor.strip_prefix("e_")?;
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

/// An older page (6.6.5): the newest whole entries strictly before entry `before` that fit
/// `limit` (at most [`PAGE_EVENTS_MAX`]) and `budget` bytes, at least one when one is left (cut
/// to fit, with the `history_truncated` notice). Static: completed entries only, no live tail.
/// `entries` is the session file's, oldest first.
pub fn older_page(entries: &[HistoryEntry], before: u64, limit: u32, budget: usize) -> PageParts {
    let max_events = (limit as usize).clamp(1, PAGE_EVENTS_MAX);
    let end = entries.partition_point(|e| e.index < before);
    let eligible = &entries[..end];
    let (taken, truncated) = fill(eligible, max_events, budget, 0, 0);
    let cursor = next_cursor(eligible, taken.len());
    let n_entries = taken.len() as u64;
    PageParts {
        events: taken.into_iter().rev().flatten().collect(),
        cursor,
        entries: n_entries,
        truncated,
    }
}

/// The live tail over the page's bounds (a very long run): earlier deltas go first, then the
/// earlier finished events, never the run's header, the streaming message's start or an open
/// call's start. Returns whether anything was cut (a notice then follows the header).
fn trim_tail(tail: &mut Vec<Value>, max_events: usize, budget: usize) -> bool {
    let header = tail
        .iter()
        .take_while(|v| v["type"] == "user_message" || v["type"] == "run_start")
        .count();
    // Room for the notice.
    let notice = truncated_notice();
    let fits = |t: &Vec<Value>| t.len() < max_events && sizes(t) + size(&notice) <= budget;
    if tail.len() <= max_events && sizes(tail) <= budget {
        return false;
    }
    let ty = |v: &Value| v["type"].as_str().unwrap_or("").to_owned();
    while !fits(tail) {
        let delta = tail
            .iter()
            .skip(header)
            .position(|v| matches!(ty(v).as_str(), "text_delta" | "thinking_delta"));
        let other = || {
            tail.iter().skip(header).position(|v| {
                !matches!(
                    ty(v).as_str(),
                    "message_start" | "tool_start" | "queue" | "worker_status" | "compaction"
                )
            })
        };
        match delta.or_else(other) {
            Some(i) => {
                tail.remove(header + i);
            }
            None => break,
        }
    }
    tail.insert(header, notice);
    true
}

/// `entry` cut to at most `max_events` events and `max_bytes`: long tool text and arguments
/// are cut (`truncated: true`), assistant text stops after the last delta that fits and is
/// followed by the `history_truncated` notice. `None` when nothing of it fits.
fn cut_entry(entry: &HistoryEntry, max_events: usize, max_bytes: usize) -> Option<Vec<Value>> {
    let notice = truncated_notice();
    let reserve = size(&notice);
    if max_events < 2 || max_bytes < reserve + 1024 {
        return None;
    }
    let room = max_bytes - reserve;
    let mut out: Vec<Value> = Vec::new();
    let mut bytes = 0usize;
    let mut text_cut = false;
    for event in entry.events.iter().cloned().map(tidy) {
        if out.len() + 1 >= max_events {
            break;
        }
        let is_delta = matches!(
            event,
            ChatEvent::TextDelta { .. } | ChatEvent::ThinkingDelta { .. }
        );
        if is_delta && text_cut {
            continue;
        }
        let v = value(&event);
        let s = size(&v);
        if bytes + s <= room {
            bytes += s;
            out.push(v);
            continue;
        }
        let left = room - bytes;
        if let Some(v) = shrink(event, left) {
            bytes += size(&v);
            out.push(v);
        }
        if is_delta {
            text_cut = true;
            bytes += reserve;
            out.push(notice.clone());
        }
    }
    (!out.is_empty()).then_some(out)
}

/// A delta, tool start or tool end cut until it fits `left` bytes; `None` for anything else or
/// when nothing of it fits.
fn shrink(event: ChatEvent, left: usize) -> Option<Value> {
    let mut keep = left;
    loop {
        if keep < 16 {
            return None;
        }
        let shrunk = match &event {
            ChatEvent::TextDelta { message_id, delta } => ChatEvent::TextDelta {
                message_id: message_id.clone(),
                delta: cut(delta, keep).0.to_owned(),
            },
            ChatEvent::ThinkingDelta { message_id, delta } => ChatEvent::ThinkingDelta {
                message_id: message_id.clone(),
                delta: cut(delta, keep).0.to_owned(),
            },
            ChatEvent::ToolStart {
                message_id,
                tool_call_id,
                name,
                arguments_json,
                ..
            } => ChatEvent::ToolStart {
                message_id: message_id.clone(),
                tool_call_id: tool_call_id.clone(),
                name: name.clone(),
                arguments_json: redact::drop_partial_tail(cut(arguments_json, keep).0).to_owned(),
                truncated: true,
            },
            ChatEvent::ToolEnd {
                tool_call_id,
                name,
                is_error,
                text,
                full_bytes,
                refused_line,
                ..
            } => ChatEvent::ToolEnd {
                tool_call_id: tool_call_id.clone(),
                name: name.clone(),
                is_error: *is_error,
                text: redact::drop_partial_tail(cut(text, keep).0).to_owned(),
                truncated: true,
                full_bytes: *full_bytes,
                refused_line: refused_line.clone(),
            },
            _ => return None,
        };
        let v = value(&shrunk);
        if size(&v) <= left {
            return Some(v);
        }
        keep = keep * 3 / 4;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat_event::{ChatUsage, PromptOrigin, session_history_entries};

    fn user(id: &str, text: &str) -> ChatEvent {
        ChatEvent::user_message(id, text, &PromptOrigin::Local)
    }

    fn start(id: &str) -> ChatEvent {
        ChatEvent::MessageStart {
            message_id: id.into(),
            model: "m".into(),
            provider: "faux".into(),
        }
    }

    fn text(id: &str, t: &str) -> ChatEvent {
        ChatEvent::TextDelta {
            message_id: id.into(),
            delta: t.into(),
        }
    }

    fn end(id: &str) -> ChatEvent {
        ChatEvent::MessageEnd {
            message_id: id.into(),
            stop_reason: "stop".into(),
            error: None,
            model: "m".into(),
            provider: "faux".into(),
            usage: ChatUsage::default(),
            error_summary: None,
        }
    }

    fn entry(index: u64, saved_ms: i64, events: Vec<ChatEvent>) -> HistoryEntry {
        HistoryEntry {
            index,
            saved_ms: Some(saved_ms),
            events,
        }
    }

    fn file() -> Vec<HistoryEntry> {
        vec![
            entry(0, 100, vec![user("hp_0", "first")]),
            entry(
                1,
                200,
                vec![start("hm_1"), text("hm_1", "one"), end("hm_1")],
            ),
            entry(2, 300, vec![user("hp_2", "second")]),
            entry(
                3,
                400,
                vec![start("hm_3"), text("hm_3", "two"), end("hm_3")],
            ),
        ]
    }

    fn types(p: &PageParts) -> Vec<String> {
        p.events
            .iter()
            .map(|v| v["type"].as_str().unwrap().to_owned())
            .collect()
    }

    /// No run open: the whole file, nothing live.
    #[test]
    fn at_rest_the_page_is_the_file() {
        let page = latest_page(&file(), &LiveState::default(), 200, PAGE_BODY_BUDGET);
        assert_eq!(page.entries, 4);
        assert_eq!(page.cursor, None);
        assert!(!page.truncated);
        assert_eq!(page.events.len(), 8);
        assert_eq!(page.events[0]["prompt_id"], "hp_0");
    }

    /// A run in progress: the entries saved before it from the file, the run from the link with
    /// its live ids (its user turn is in the file already, and not repeated), then the queue.
    #[test]
    fn an_open_run_comes_from_the_link_not_the_file() {
        let mut entries = file();
        entries.push(entry(4, 1000, vec![user("hp_4", "third")]));
        entries.push(entry(
            5,
            1100,
            vec![start("hm_5"), text("hm_5", "done part"), end("hm_5")],
        ));
        let mut live = LiveState::default();
        // A finished run: forgotten at its end.
        live.observe(&user("p_1", "second"), 250);
        live.observe(
            &ChatEvent::RunStart {
                run_id: "run_1".into(),
                prompt_id: "p_1".into(),
            },
            250,
        );
        live.observe(
            &ChatEvent::RunEnd {
                run_id: "run_1".into(),
                outcome: crate::chat_event::RunOutcome::Completed,
                error: None,
            },
            450,
        );
        live.observe(&user("p_2", "third"), 999);
        live.observe(
            &ChatEvent::RunStart {
                run_id: "run_2".into(),
                prompt_id: "p_2".into(),
            },
            999,
        );
        live.observe(&start("msg_7"), 1001);
        live.observe(&text("msg_7", "done "), 1002);
        live.observe(&text("msg_7", "part"), 1003);
        live.observe(&end("msg_7"), 1100);
        live.observe(&start("msg_8"), 1200);
        live.observe(&text("msg_8", "stream"), 1201);
        live.observe(&text("msg_8", "ing"), 1202);
        live.observe(
            &ChatEvent::Queue {
                items: vec![QueueItem::new("r_1", "next", &PromptOrigin::Local)],
            },
            1203,
        );
        let page = latest_page(&entries, &live, 200, PAGE_BODY_BUDGET);
        assert_eq!(page.entries, 4, "entries 4 and 5 belong to the open run");
        assert_eq!(
            types(&page),
            [
                "user_message",
                "message_start",
                "text_delta",
                "message_end",
                "user_message",
                "message_start",
                "text_delta",
                "message_end",
                // The open run, live ids.
                "user_message",
                "run_start",
                "message_start",
                "text_delta",
                "message_end",
                "message_start",
                "text_delta",
                "queue",
            ]
        );
        assert_eq!(page.events[8]["prompt_id"], "p_2");
        assert_eq!(page.events[13]["message_id"], "msg_8");
        assert_eq!(page.events[14]["delta"], "streaming", "deltas merged");
        assert!(
            !page
                .events
                .iter()
                .any(|v| v["prompt_id"] == "hp_4" || v["message_id"] == "hm_5")
        );
    }

    /// The limit keeps the newest whole entries and names the position before them.
    #[test]
    fn the_limit_keeps_whole_entries_and_gives_a_cursor() {
        let page = latest_page(&file(), &LiveState::default(), 5, PAGE_BODY_BUDGET);
        assert_eq!(page.entries, 2);
        assert_eq!(page.cursor.as_deref(), Some("e_2"));
        assert_eq!(page.events.len(), 4);
        // One event: the newest entry has three, so it is cut rather than leaving the page empty.
        let page = latest_page(&file(), &LiveState::default(), 2, PAGE_BODY_BUDGET);
        assert!(page.entries == 1 && page.truncated, "{page:?}");
        assert!(page.events.len() <= 2);
    }

    /// A reply over 512 KiB is cut after the last delta that fits, with the notice.
    #[test]
    fn an_oversized_entry_is_cut_with_a_notice() {
        let big = "word ".repeat(DELTA_MAX / 5);
        let mut events = vec![start("hm_0")];
        for _ in 0..40 {
            events.push(text("hm_0", &big));
        }
        events.push(end("hm_0"));
        let page = latest_page(
            &[entry(0, 1, events)],
            &LiveState::default(),
            500,
            PAGE_BODY_BUDGET,
        );
        assert!(page.truncated);
        assert_eq!(page.entries, 1);
        assert_eq!(page.cursor, None);
        assert!(sizes(&page.events) <= PAGE_BODY_BUDGET);
        assert!(page.events.iter().any(|v| v["code"] == TRUNCATED_CODE));
        assert_eq!(page.events.last().unwrap()["type"], "message_end");
    }

    /// Older pages walk back from the latest page's cursor to the first entry, whole entries
    /// only, each within the limit, the last one with no cursor.
    #[test]
    fn older_pages_walk_back_to_the_first_entry() {
        let entries = file();
        let latest = latest_page(&entries, &LiveState::default(), 3, PAGE_BODY_BUDGET);
        assert_eq!(latest.cursor.as_deref(), Some("e_3"));
        let mut pages = vec![latest.clone()];
        let mut cursor = latest.cursor;
        while let Some(c) = cursor {
            let page = older_page(&entries, cursor_index(&c).unwrap(), 3, PAGE_BODY_BUDGET);
            assert!(page.entries >= 1 && page.events.len() <= 3, "{page:?}");
            assert!(!page.truncated);
            cursor = page.cursor.clone();
            pages.push(page);
            assert!(pages.len() <= 5, "no progress: {pages:?}");
        }
        assert_eq!(
            pages.iter().map(|p| p.entries).collect::<Vec<_>>(),
            [1, 1, 1, 1]
        );
        assert_eq!(pages[1].cursor.as_deref(), Some("e_2"));
        // Prepended, the pages are the whole file in order, each event once.
        let all: Vec<Value> = pages.iter().rev().flat_map(|p| p.events.clone()).collect();
        let whole = latest_page(&entries, &LiveState::default(), 500, PAGE_BODY_BUDGET);
        assert_eq!(all, whole.events);
    }

    /// The byte budget bounds an older page like the latest one; an entry over it alone is cut
    /// with the notice; nothing before the first entry is an empty page at the start.
    #[test]
    fn older_pages_keep_the_byte_bound() {
        let big = "word ".repeat(DELTA_MAX / 5);
        let reply = |i: u64| {
            let id = format!("hm_{i}");
            let mut events = vec![start(&id)];
            for _ in 0..40 {
                events.push(text(&id, &big));
            }
            events.push(end(&id));
            entry(i, i as i64, events)
        };
        let entries = vec![entry(0, 0, vec![user("hp_0", "go")]), reply(1), reply(2)];
        let page = older_page(&entries, 3, 500, PAGE_BODY_BUDGET);
        assert!(page.truncated && page.entries == 1, "{:?}", page.cursor);
        assert!(sizes(&page.events) <= PAGE_BODY_BUDGET);
        assert!(page.events.iter().any(|v| v["code"] == TRUNCATED_CODE));
        assert_eq!(page.events[0]["message_id"], "hm_2");
        assert_eq!(page.cursor.as_deref(), Some("e_2"));
        let page = older_page(&entries, 1, 500, PAGE_BODY_BUDGET);
        assert_eq!((page.entries, page.cursor), (1, None));
        let page = older_page(&entries, 0, 500, PAGE_BODY_BUDGET);
        assert_eq!((page.entries, page.cursor, page.events.len()), (0, None, 0));
        // Small entries that together pass the budget: whole entries only, the rest later.
        let mid = "x".repeat(DELTA_MAX - 64);
        let many: Vec<HistoryEntry> = (0..60)
            .map(|i| {
                let id = format!("hm_{i}");
                entry(i, i as i64, vec![start(&id), text(&id, &mid), end(&id)])
            })
            .collect();
        let page = older_page(&many, 60, 500, PAGE_BODY_BUDGET);
        assert!(!page.truncated && page.entries > 1 && page.entries < 60);
        assert!(sizes(&page.events) <= PAGE_BODY_BUDGET);
        assert_eq!(page.events.len() as u64, page.entries * 3);
        // The 500-event cap holds whatever the limit asks.
        let tiny: Vec<HistoryEntry> = (0..600)
            .map(|i| entry(i, i as i64, vec![user(&format!("hp_{i}"), "q")]))
            .collect();
        let page = older_page(&tiny, 600, u32::MAX, PAGE_BODY_BUDGET);
        assert_eq!(
            (page.events.len(), page.cursor.as_deref()),
            (500, Some("e_100"))
        );
    }

    #[test]
    fn cursors_name_an_entry_index() {
        assert_eq!(cursor_index(&cursor_before(412)), Some(412));
        for bad in [
            "e_",
            "e_x",
            "412",
            "e_-1",
            "e_1_2",
            "x_1",
            "e_99999999999999999999999",
        ] {
            assert_eq!(cursor_index(bad), None, "{bad}");
        }
    }

    /// History entries straight from a file, through the page.
    #[test]
    fn a_session_file_through_the_page() {
        let text = [
            r#"{"kind":"entry","type":"message","timestamp":900,"message":{"kind":"user","role":"user","content":"[remote: Phone] hi","timestamp":900}}"#,
        ]
        .join("\n");
        let page = latest_page(
            &session_history_entries(&text),
            &LiveState::default(),
            200,
            PAGE_BODY_BUDGET,
        );
        assert_eq!(page.events[0]["origin"], "remote");
        assert_eq!(page.events[0]["device_name"], "Phone");
        assert_eq!(page.events[0]["text"], "hi");
    }
    fn attachment(id: &str, name: &str, mime: &str, size: u64, image: bool) -> AttachmentInfo {
        AttachmentInfo {
            upload_id: id.into(),
            name: name.into(),
            mime: mime.into(),
            size,
            image,
        }
    }

    /// The model text a remote prompt with files is saved as, built by the real
    /// `prompt_with_attachments` (file name `<upload_id>-<safe name>` as the store writes it).
    fn saved_prompt(device: &str, text: &str, list: &[AttachmentInfo]) -> String {
        use crate::remote::uploads::{PromptAttachment, prompt_with_attachments};
        let atts: Vec<PromptAttachment> = list
            .iter()
            .map(|info| PromptAttachment {
                path: std::path::PathBuf::from(format!(
                    "/state/uploads/chat-1/{}-{}",
                    info.upload_id,
                    safe_name(&info.name)
                )),
                image_mime: IMAGE_MIMES
                    .into_iter()
                    .find(|m| info.image && *m == info.mime),
                info: info.clone(),
            })
            .collect();
        format!(
            "[remote: {device}] {}",
            prompt_with_attachments(text, &atts)
        )
    }

    fn user_line(ts: i64, content: &str) -> String {
        serde_json::json!({
            "kind": "entry", "type": "message", "timestamp": ts,
            "message": {"kind": "user", "role": "user", "content": content, "timestamp": ts},
        })
        .to_string()
    }

    /// A replayed remote prompt with files reads as the live one did: `attachments` listed,
    /// no `[attached: …]` path lines in the text, on the latest page and on older pages (#6323).
    #[test]
    fn replayed_attachments_are_listed_not_path_lines() {
        let two = [
            attachment("u-1_a", "shot 1 [x].png", "image/png", 2048, true),
            attachment("u2", "notes-v2.txt", "text/plain", 17, false),
        ];
        let one = [attachment("u3", "a.pdf", "application/pdf", 9, false)];
        let text = [
            user_line(900, &saved_prompt("Phone", "look at these", &two)),
            user_line(1000, &saved_prompt("Phone", "", &one)),
            user_line(1100, "[remote: Phone] no files\n[attached: not a line]"),
        ]
        .join("\n");
        let entries = session_history_entries(&text);
        // The name the model saw has its brackets as `_`; that is the name replay can know.
        let mut want_two = two.to_vec();
        want_two[0].name = "shot 1 _x_.png".into();
        let latest = latest_page(&entries, &LiveState::default(), 200, PAGE_BODY_BUDGET);
        let older = older_page(&entries, 3, 200, PAGE_BODY_BUDGET);
        for page in [&latest, &older] {
            let ev = &page.events;
            assert_eq!(ev.len(), 3);
            assert_eq!(ev[0]["text"], "look at these");
            assert_eq!(
                ev[0]["attachments"],
                serde_json::to_value(&want_two).unwrap()
            );
            assert_eq!(ev[1]["text"], "");
            assert_eq!(ev[1]["attachments"], serde_json::to_value(&one).unwrap());
            assert_eq!(ev[2]["text"], "no files\n[attached: not a line]");
            assert!(ev[2]["attachments"].is_null());
            for e in ev {
                assert_eq!(e["origin"], "remote");
                assert!(!e["text"].as_str().unwrap().contains(" at /state/"), "{e}");
            }
        }
    }

    #[test]
    fn split_attached_keeps_text_without_lines() {
        for t in [
            "",
            "hi",
            "a\n\nb",
            "[attached: x (a/b, 1 bytes) at relative]",
        ] {
            assert_eq!(split_attached(t), (t, vec![]), "{t:?}");
        }
        // An id that doesn't match the safe name falls back to the part before the first `-`.
        let (rest, list) = split_attached("q\n\n[attached: n (a/b, 3 bytes) at /x/id9-other]");
        assert_eq!(rest, "q");
        assert_eq!(list, [attachment("id9", "n", "a/b", 3, false)]);
    }
}
