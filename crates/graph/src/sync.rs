//! The read sync of one calendar: `calendarView/delta` (docs/adr/0016 D5, "Graph is a windowed
//! backend").
//!
//! A delta round is bound to the window of its first request: Graph encodes `startDateTime`
//! and `endDateTime` in every link it sends. So the cursor holds the window and the delta link
//! together, and a run for another window starts a new round ([`Coverage::Window`]).
//!
//! - Pages follow `@odata.nextLink`; the `@odata.deltaLink` comes with the last page only, and
//!   only then does the run give a [`Cursor`]. Any error ends the run without one: a run cut
//!   between pages leaves the caller's old cursor, and the next run starts the round again.
//! - A page over the size limit is asked for again with half the events, down to 10; a page
//!   still over the limit is `Rejected` (the same request gives the same page, so a retry
//!   cannot help).
//! - Graph sends instances (single events, occurrences, exceptions), never series masters. The
//!   run GETs the master of a series once per run when an instance of it comes or goes (a
//!   removed occurrence changes the master's `cancelledOccurrences`). A master is reported
//!   removed only when Graph answers 404 for it, never because its instances left the window
//!   (a series with occurrences outside the window, an edit that replaces the occurrences
//!   across pages). A master Graph refuses (403: a private item in a shared calendar) is left
//!   out, and its instances stay server instances.
//! - `@removed` carries only an id, and Graph also sends it for events *outside* the window
//!   (added, changed or deleted there). The run reports a removal only for an id the caller
//!   holds inside the window, or one this run gave as live: never a blind delete.
//! - An expired delta link (`syncStateNotFound`, or 410 with `Location`) is `CursorExpired`.
//! - A link that leaves Graph's root is never followed (Evolution's M365 backend checks the
//!   same: the token would go with it).

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};

use jiff::Timestamp;
use reqwest::{StatusCode, Url};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::Graph;
use crate::api::{self, PAGE_SIZE, Request};
use crate::error::{self, Asked, Result};
use crate::event::{Event, MAX_CURSOR_BYTES, MAX_LINK_BYTES, MAX_SLICES, Span, presplit_rest};
use hyperbox_core::contract;

/// Pages of one run before Graph is called broken.
const MAX_PAGES: usize = 10_000;
/// The fields of a series master. `cancelledOccurrences` and `exceptionOccurrences` come only
/// when asked for by name.
const MASTER_SELECT: &str = "id,changeKey,iCalUId,type,subject,body,start,end,isAllDay,\
isCancelled,isOrganizer,location,organizer,attendees,responseStatus,showAs,sensitivity,webLink,\
isOnlineMeeting,onlineMeetingProvider,onlineMeeting,recurrence,originalStartTimeZone,\
originalEndTimeZone,seriesMasterId,originalStart,cancelledOccurrences,transactionId";
const MASTER_EXPAND: &str = "exceptionOccurrences($select=id)";
const CURSOR_TAG: &str = "graph1";
const MULTI_CURSOR_TAG: &str = "graph2";

/// Where the next run starts: the window and Graph's delta link(s). Opaque to the caller, who
/// saves it with the last page only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cursor(pub String);

#[derive(Serialize, Deserialize)]
struct StoredCursor {
    window: (String, String),
    slices: Vec<(String, String, String)>,
}

impl Cursor {
    fn from_slices(window: &Span, slices: &[(Span, Url)]) -> Self {
        if slices.len() == 1 && slices[0].0 == *window {
            return Self(format!(
                "{CURSOR_TAG} {} {} {}",
                window.start, window.end, slices[0].1
            ));
        }
        let stored = StoredCursor {
            window: (window.start.to_string(), window.end.to_string()),
            slices: slices
                .iter()
                .map(|(span, link)| {
                    (
                        span.start.to_string(),
                        span.end.to_string(),
                        link.to_string(),
                    )
                })
                .collect(),
        };
        let json = serde_json::to_string(&stored).expect("multi cursor serializes");
        Self(format!("{MULTI_CURSOR_TAG} {json}"))
    }

    /// The window and the delta link(s). `None` for a cursor this crate did not make, or whose
    /// link left Graph's root (a stored value is not trusted with the token).
    fn read(&self) -> Option<(Span, Vec<(Span, Url)>)> {
        if let Some(json) = self.0.strip_prefix(&format!("{MULTI_CURSOR_TAG} ")) {
            if self.0.len() > MAX_CURSOR_BYTES {
                return None;
            }
            let stored: StoredCursor = serde_json::from_str(json).ok()?;
            let start: Timestamp = stored.window.0.parse().ok()?;
            let end: Timestamp = stored.window.1.parse().ok()?;
            if start >= end || stored.slices.len() < 2 || stored.slices.len() > MAX_SLICES {
                return None;
            }
            let window = Span { start, end };
            let mut seen_links = HashSet::with_capacity(stored.slices.len());
            let slices: Vec<(Span, Url)> = stored
                .slices
                .iter()
                .map(|(s, e, l)| {
                    if l.len() > MAX_LINK_BYTES {
                        return None;
                    }
                    let s: Timestamp = s.parse().ok()?;
                    let e: Timestamp = e.parse().ok()?;
                    (s < e).then_some(())?;
                    let span = Span { start: s, end: e };
                    let url = api::delta_link(l)?;
                    if !span.matches_url(&url) || !seen_links.insert(url.as_str().to_owned()) {
                        return None;
                    }
                    Some((span, url))
                })
                .collect::<Option<_>>()?;
            if slices[0].0.start != window.start
                || slices[slices.len() - 1].0.end != window.end
                || !slices.windows(2).all(|p| p[0].0.end == p[1].0.start)
            {
                return None;
            }
            return Some((window, slices));
        }
        let mut parts = self.0.split(' ');
        if parts.next()? != CURSOR_TAG {
            return None;
        }
        let start: Timestamp = parts.next()?.parse().ok()?;
        let end: Timestamp = parts.next()?.parse().ok()?;
        let link = api::delta_link(parts.next()?)?;
        let window = Span { start, end };
        parts
            .next()
            .is_none()
            .then_some((window, vec![(window, link)]))
    }
}

fn has_skip_token(url: &Url) -> bool {
    url.query_pairs()
        .any(|(k, _)| k.eq_ignore_ascii_case("$skiptoken"))
}

/// What a run covers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Coverage {
    /// A new round: every live instance in the window is in the run's pages; the caller sweeps
    /// what the run did not give, after the last page only.
    Window,
    /// The changes since the cursor: apply only.
    Delta,
}

/// One page. An id is in one list only: the last thing Graph said of it in the page.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Page {
    /// Instances: single events, occurrences, exceptions.
    pub events: Vec<Event>,
    /// The masters of series whose instances came or went in this page.
    pub masters: Vec<Event>,
    /// Ids the server removed: instances inside the window, and masters Graph answered 404
    /// for.
    pub removed: Vec<String>,
    /// On the last page only: save it in the same transaction as this page.
    pub cursor: Option<Cursor>,
}

/// What the caller holds of one instance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Known {
    /// Its UTC span.
    pub span: Span,
    /// Its series master, for an occurrence or an exception.
    pub series: Option<String>,
}

/// One run of the read sync, page by page.
pub struct Run<'a> {
    graph: &'a Graph,
    calendar: String,
    window: Span,
    coverage: Coverage,
    known: &'a HashMap<String, Known>,
    /// `None` after the last page and after an error.
    next: Option<(Span, Url)>,
    /// Remaining slices of a split `Window` run.
    pending_windows: VecDeque<Span>,
    /// Remaining slices of a split `Delta` run.
    pending_deltas: VecDeque<(Span, Url)>,
    /// Completed `(slice, deltaLink)` pairs in this run.
    done_deltas: Vec<(Span, Url)>,
    links: HashSet<String>,
    pages: usize,
    /// Events per page; halved after a page over the limit.
    page_size: u32,
    /// Instances this run gave as live across all slices so far.
    live: HashMap<String, Option<String>>,
    /// Instances this run gave as live inside the current slice only.
    slice_live: HashMap<String, Option<String>>,
    /// Series whose master this run asked for.
    masters: HashSet<String>,
}

/// What a GET of a master gave.
enum Master {
    Found(Box<Event>),
    /// 404: the series is gone.
    Gone,
    /// 403: Graph does not give this item to the person.
    Hidden,
}

impl Graph {
    /// The run that syncs `calendar` for `window`. `cursor`: the last run's, when it finished;
    /// a cursor for another window starts a new round. `known`: the caller's instances of this
    /// calendar by id; a removal is reported only for one inside the window, and a removed
    /// occurrence makes the run read its series' master again.
    pub fn changes<'a>(
        &'a self,
        calendar: &str,
        window: Span,
        cursor: Option<&Cursor>,
        known: &'a HashMap<String, Known>,
    ) -> Result<Run<'a>> {
        if window.start >= window.end {
            return Err(contract::Error::Invalid("the sync window is empty".into()));
        }
        let (coverage, next, pending_deltas) = match cursor.and_then(Cursor::read) {
            Some((was, slices)) if was == window => {
                let mut queue: VecDeque<(Span, Url)> = slices.into();
                let first = queue.pop_front().expect("cursor has at least one slice");
                (Coverage::Delta, first, queue)
            }
            _ => (
                Coverage::Window,
                (window, self.calendar_delta_url(calendar, window)),
                VecDeque::new(),
            ),
        };
        Ok(Run {
            graph: self,
            calendar: calendar.into(),
            window,
            coverage,
            known,
            next: Some(next),
            pending_windows: VecDeque::new(),
            pending_deltas,
            done_deltas: Vec::new(),
            links: HashSet::new(),
            pages: 0,
            page_size: PAGE_SIZE,
            live: HashMap::new(),
            slice_live: HashMap::new(),
            masters: HashSet::new(),
        })
    }

    fn calendar_delta_url(&self, calendar: &str, span: Span) -> Url {
        let mut url = self
            .api
            .url(&["me", "calendars", calendar, "calendarView", "delta"]);
        url.query_pairs_mut()
            .append_pair("startDateTime", &span.start.to_string())
            .append_pair("endDateTime", &span.end.to_string());
        url
    }

    /// One event of `calendar` by id, with a master's recurrence, cancelled occurrences and
    /// exceptions; `None` when it is gone. The path names the calendar, so an event of a
    /// calendar another person shared is found too.
    pub async fn event(&self, calendar: &str, id: &str) -> Result<Option<Event>> {
        let request = self.event_request(calendar, id);
        match self.api.json(&request).await {
            Ok(value) => serde_json::from_value(value)
                .map(Some)
                .map_err(|_| error::unreadable()),
            Err(contract::Error::NotFound(_)) => Ok(None),
            Err(err) => Err(err),
        }
    }

    pub(crate) fn event_request(&self, calendar: &str, id: &str) -> Request {
        let mut url = self.api.url(&["me", "calendars", calendar, "events", id]);
        url.query_pairs_mut()
            .append_pair("$select", MASTER_SELECT)
            .append_pair("$expand", MASTER_EXPAND);
        Request::get(url, Asked::Item)
    }

    async fn master(&self, calendar: &str, id: &str) -> Result<Master> {
        let request = self.event_request(calendar, id);
        let answer = self.api.send(&request).await?;
        if answer.is_success() {
            let event = serde_json::from_slice(&answer.body).map_err(|_| error::unreadable())?;
            return Ok(Master::Found(Box::new(event)));
        }
        match answer.status {
            StatusCode::NOT_FOUND if answer.busy.is_none() => Ok(Master::Gone),
            StatusCode::FORBIDDEN => Ok(Master::Hidden),
            _ => Err(self.api.failure(&answer, Asked::Item).await),
        }
    }
}

/// What Graph said last of one id in a page.
enum Said {
    Live(Box<Event>),
    Removed,
}

impl Run<'_> {
    pub fn coverage(&self) -> Coverage {
        self.coverage
    }

    /// The next page; `None` after the last one.
    pub async fn next(&mut self) -> Result<Option<Page>> {
        let Some((slice, url)) = self.next.take() else {
            return Ok(None);
        };
        // An error leaves `next` empty: the run ends without a cursor.
        self.page(slice, url).await.map(Some)
    }

    async fn page(&mut self, mut slice: Span, mut url: Url) -> Result<Page> {
        let body = loop {
            self.pages += 1;
            if self.pages > MAX_PAGES {
                return Err(error::link_loop());
            }
            match self.graph.api.delta_page(&url, &mut self.page_size).await? {
                Ok(body) => break body,
                Err(answer) if error::is_find_count_limit(answer.status, &answer.body) => {
                    if self.coverage == Coverage::Delta || has_skip_token(&url) {
                        return Err(error::find_count_expired());
                    }
                    if self.done_deltas.len() + 2 + self.pending_windows.len() <= MAX_SLICES
                        && let Some((left, right)) = slice.split()
                    {
                        let target_ms = left.duration_ms().max(right.duration_ms());
                        presplit_rest(self.done_deltas.len(), target_ms, &mut self.pending_windows);
                        self.pending_windows.push_front(right);
                        slice = left;
                        url = self.graph.calendar_delta_url(&self.calendar, left);
                        continue;
                    }
                    return Err(error::find_count_limit());
                }
                Err(answer) => return Err(self.graph.api.failure(&answer, Asked::Delta).await),
            }
        };
        let next = body.get("@odata.nextLink").and_then(Value::as_str);
        let delta = body.get("@odata.deltaLink").and_then(Value::as_str);
        let (next, cursor) = match (next, delta) {
            (Some(next), None) => {
                let url = api::delta_link(next).ok_or_else(error::foreign_link)?;
                if !self.links.insert(url.to_string()) {
                    return Err(error::link_loop());
                }
                (Some((slice, url)), None)
            }
            (None, Some(delta)) => {
                let url = api::delta_link(delta).ok_or_else(error::foreign_link)?;
                let multi = !self.done_deltas.is_empty()
                    || !self.pending_windows.is_empty()
                    || !self.pending_deltas.is_empty();
                if multi
                    && (url.as_str().len() > MAX_LINK_BYTES
                        || !slice.matches_url(&url)
                        || self.done_deltas.iter().any(|(_, seen)| seen == &url))
                {
                    return Err(error::find_count_limit());
                }
                self.done_deltas.push((slice, url));
                let next_slice = match self.coverage {
                    Coverage::Window => self
                        .pending_windows
                        .pop_front()
                        .map(|span| (span, self.graph.calendar_delta_url(&self.calendar, span))),
                    Coverage::Delta => self.pending_deltas.pop_front(),
                };
                if let Some(next_slice) = next_slice {
                    (Some(next_slice), None)
                } else {
                    let cursor = Cursor::from_slices(&self.window, &self.done_deltas);
                    if self.done_deltas.len() > 1 && cursor.read().is_none() {
                        return Err(error::find_count_limit());
                    }
                    (None, Some(cursor))
                }
            }
            _ => return Err(error::unreadable()),
        };
        let mut said: Vec<(String, Said)> = Vec::new();
        let items = body.get("value").and_then(Value::as_array);
        for item in items.ok_or_else(error::unreadable)? {
            let entry = if item.get("@removed").is_some() {
                let id = item.get("id").and_then(Value::as_str);
                (id.ok_or_else(error::unreadable)?.to_owned(), Said::Removed)
            } else {
                let event: Event =
                    serde_json::from_value(item.clone()).map_err(|_| error::unreadable())?;
                (event.id.clone(), Said::Live(Box::new(event)))
            };
            said.retain(|(id, _)| *id != entry.0);
            said.push(entry);
        }
        let mut page = Page {
            cursor,
            ..Page::default()
        };
        // Series whose instances came or went in this page, in a stable order.
        let mut touched = BTreeSet::new();
        for (id, what) in said {
            match what {
                Said::Live(event) => {
                    touched.extend(event.series_master_id.clone());
                    self.live.insert(id.clone(), event.series_master_id.clone());
                    self.slice_live.insert(id, event.series_master_id.clone());
                    page.events.push(*event);
                }
                Said::Removed => {
                    // An event already seen live in an earlier slice of this run is not removed
                    // just because a later slice reports it as outside its narrower range.
                    if self.live.contains_key(&id) && !self.slice_live.contains_key(&id) {
                        continue;
                    }
                    let known = self.known.get(&id);
                    let ours = self.slice_live.remove(&id);
                    if ours.is_some() {
                        self.live.remove(&id);
                    }
                    touched.extend(ours.clone().flatten());
                    touched.extend(known.and_then(|k| k.series.clone()));
                    let inside = ours.is_some() || known.is_some_and(|k| k.span.overlaps(&slice));
                    if inside {
                        page.removed.push(id);
                    }
                }
            }
        }
        for series in touched {
            if !self.masters.insert(series.clone()) {
                continue;
            }
            match self.graph.master(&self.calendar, &series).await? {
                Master::Found(master) => page.masters.push(*master),
                Master::Gone => page.removed.push(series),
                Master::Hidden => {}
            }
        }
        if next
            .as_ref()
            .is_none_or(|(next_slice, _)| *next_slice != slice)
        {
            self.slice_live.clear();
        }
        self.next = next;
        Ok(page)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn window() -> Span {
        Span {
            start: "2025-11-18T00:00:00Z".parse().unwrap(),
            end: "2028-11-18T00:00:00Z".parse().unwrap(),
        }
    }

    #[test]
    fn a_cursor_keeps_its_window_and_refuses_a_link_off_graph() {
        let link =
            Url::parse("https://graph.microsoft.com/v1.0/me/calendarView/delta?$deltatoken=x")
                .unwrap();
        let link2 =
            Url::parse("https://graph.microsoft.com/v1.0/me/calendarView/delta?$deltatoken=y")
                .unwrap();
        let whole = window();
        let cursor = Cursor::from_slices(&whole, &[(whole, link.clone())]);
        assert_eq!(cursor.read(), Some((whole, vec![(whole, link.clone())])));
        let moved = Cursor(cursor.0.replace("graph.microsoft.com", "graph.example.com"));
        assert_eq!(moved.read(), None);
        assert_eq!(Cursor("graph1 nonsense".into()).read(), None);
        assert_eq!(Cursor(format!("{} extra", cursor.0)).read(), None);

        let (left, right) = whole.split().unwrap();
        let multi = Cursor::from_slices(&whole, &[(left, link.clone()), (right, link2.clone())]);
        assert_eq!(
            multi.read(),
            Some((whole, vec![(left, link.clone()), (right, link2.clone())]))
        );
        let foreign = Cursor(multi.0.replace("graph.microsoft.com", "graph.example.com"));
        assert_eq!(foreign.read(), None);

        // Duplicate links across distinct slices are rejected.
        let dup = Cursor::from_slices(&whole, &[(left, link.clone()), (right, link)]);
        assert_eq!(dup.read(), None);

        // Un-tokenized links with mismatched bounds and oversized cursors are rejected.
        let bad_bounds = Url::parse(&format!(
            "https://graph.microsoft.com/v1.0/me/calendarView/delta?startDateTime={}&endDateTime={}",
            right.start, right.end
        ))
        .unwrap();
        let bad_right = Url::parse(&format!(
            "https://graph.microsoft.com/v1.0/me/calendarView/delta?startDateTime={}&endDateTime={}",
            left.start, left.end
        ))
        .unwrap();
        assert_eq!(
            Cursor::from_slices(&whole, &[(left, bad_bounds), (right, bad_right)]).read(),
            None
        );
        // Single-window `graph1` decode stays unchanged (accepts links over MAX_LINK_BYTES).
        let long_prefix = "https://graph.microsoft.com/v1.0/me/calendarView/delta?$deltatoken=";
        let long_link =
            Url::parse(&format!("{long_prefix}{}", "x".repeat(MAX_LINK_BYTES + 10))).unwrap();
        let long_single = Cursor::from_slices(&whole, &[(whole, long_link.clone())]);
        assert_eq!(long_single.read(), Some((whole, vec![(whole, long_link)])));

        // Valid JSON cursor padded with whitespace passes at MAX_CURSOR_BYTES and fails at +1.
        let base_json = multi.0.strip_prefix("graph2 ").unwrap();
        let pad_exact = MAX_CURSOR_BYTES - multi.0.len();
        let at_limit = Cursor(format!("graph2 {}{base_json}", " ".repeat(pad_exact)));
        assert_eq!(at_limit.0.len(), MAX_CURSOR_BYTES);
        assert!(at_limit.read().is_some());
        let over_limit = Cursor(format!("graph2 {}{base_json}", " ".repeat(pad_exact + 1)));
        assert_eq!(over_limit.0.len(), MAX_CURSOR_BYTES + 1);
        assert_eq!(over_limit.read(), None);

        // Multi-slice link passes at MAX_LINK_BYTES and fails at +1.
        let exact_link = Url::parse(&format!(
            "{long_prefix}{}",
            "y".repeat(MAX_LINK_BYTES - long_prefix.len())
        ))
        .unwrap();
        assert_eq!(exact_link.as_str().len(), MAX_LINK_BYTES);
        let at_link_limit =
            Cursor::from_slices(&whole, &[(left, exact_link), (right, link2.clone())]);
        assert!(at_link_limit.read().is_some());
        let over_link = Url::parse(&format!(
            "{long_prefix}{}",
            "y".repeat(MAX_LINK_BYTES - long_prefix.len() + 1)
        ))
        .unwrap();
        assert_eq!(over_link.as_str().len(), MAX_LINK_BYTES + 1);
        assert_eq!(
            Cursor::from_slices(&whole, &[(left, over_link), (right, link2)]).read(),
            None
        );
    }
}
