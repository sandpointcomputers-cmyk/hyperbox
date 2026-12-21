//! [`Graph`] as the engine's calendar source (contract v15, docs/adr/0016 D5): the
//! read of the primary calendar through `calendarView/delta`, one engine page per Graph page.
//! The writes are in `put.rs`.
//!
//! - Keys: an event is keyed by its own immutable id, except an event that Hyperbox made: its
//!   `transactionId` (`hb1.<request>.<uid>`, `put.rs`) holds the client id the engine stored the
//!   create under, and the event is keyed by that id, so the next read names the same item. The
//!   source keeps, in memory, the Graph id of each such key it read or made (a removal names
//!   the Graph id only), and the cursor marks a calendar that has them, as for series below.
//!
//! - Primary calendar only: Microsoft documents `calendarView/delta` on v1.0 only for
//!   `/me/calendarView` (event: delta, page updated 2026-05-14). So `calendars` lists the
//!   primary calendar alone, read from `GET /me/calendar`: the `isDefaultCalendar` flags of the
//!   list can be missing (an empty list would delete the stored calendar) or be on a shared
//!   calendar too (its rows would be the primary's again). `changes` refuses any other id.
//! - The cursor holds the window, the step and Graph's link (`graph3`): a `nextLink` of a
//!   `Window` or a `Delta` page set, or the `deltaLink` of a finished one. When Exchange Online
//!   refuses the whole window with `500 ErrorExceededFindCountLimit`, the source splits the
//!   window into contiguous slices and stores their links in a bounded `graph4` cursor. A cursor
//!   for another window, or one whose link left Graph's root, starts a `Window` snapshot of the
//!   engine's window.
//! - A single event is a `Single` item keyed by its own immutable id, with that id as
//!   `instance`: `@removed` carries only the id, so a removal names the same key and the store
//!   deletes only a SYNCED row of it.
//! - Series: Graph sends occurrences and exceptions, never masters. For each series an
//!   occurrence or an exception names, the source GETs the master once per page set and
//!   converts its pattern (`recurrence.rs`). A converted series is a `Master` item keyed by the
//!   master's id (the store expands it); its exceptions, and occurrences Outlook marks
//!   cancelled, are `Exception` items keyed by the series and their RECURRENCE-ID (the original
//!   start), with their own id as `instance`; its plain occurrences are not sent. A series that
//!   does not convert keeps the server's instances: `ServerInstance` items keyed by their own
//!   id, and a removal of the series key, so a stored master of an older pattern leaves.
//! - A removed occurrence or exception of a converted series comes as `@removed` with its id
//!   only. The source keeps, in memory, the series and RECURRENCE-ID of each one it read, and
//!   removes that key (the store keeps it as a removed occurrence) and reads the master again
//!   (a 404 removes the series with its rows). After a restart this memory is empty: a delta
//!   with an id it does not know, of a calendar with converted series (a mark in the cursor),
//!   becomes a `Window` snapshot, which removes what the server no longer has.
//! - A master that Graph answers with 404 while its occurrences are live, or refuses with
//!   another 4xx, makes its instances skipped (the sweep waits); a 403 or a master
//!   that does not read keeps the server's instances; a transient failure (5xx, 429, offline)
//!   fails the page, so the engine reads it again with the same cursor. None of them removes
//!   the series.
//! - Graph also sends `@removed` for events outside the window that changed there; the key then
//!   deletes the row only when the store holds it, and a later read of that week brings it back.
//! - An event this crate cannot read is left out and counted in `skipped`, never taken as a
//!   removal; the store does not sweep a snapshot with skips.
//! - A page Graph does not answer is an error (`Server`, `Offline`, …), never an empty page:
//!   an outage never looks like an empty calendar.

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::sync::{Arc, MutexGuard};
use std::time::Duration;

use hyperbox_core::contract::calendar::{
    CalendarCapabilities, CalendarCursor, CalendarInfo, CalendarItem, CalendarObject, CalendarPage,
    CalendarRange, CalendarSource, ConferenceKind, ConferenceState, Coverage, Details,
    Event as Values, Guest, GuestStatus, ItemKey, ItemKind, ObjectInfo, Occurrence, Role,
    RoomState, Rsvp, Scheduling, When, WriteResult,
};
use hyperbox_core::contract::{self, BoxFuture};
use jiff::Timestamp;
use jiff::civil::Date;
use reqwest::{StatusCode, Url};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::api::{self, PAGE_SIZE};
use crate::error::{self, Asked, Blocked, Error, Result};
use crate::event::{
    Event, EventType, MAX_CURSOR_BYTES, MAX_LINK_BYTES, MAX_SLICES, Span, presplit_rest,
};
use crate::{Calendar, Graph};
use crate::{put, recurrence};

/// How often the engine reads the window when nothing wakes it (as Google).
const POLL: Duration = Duration::from_secs(120);
/// `graph3`: an older cursor keyed series by their instances, so its first read is a
/// `Window` snapshot whose sweep removes them.
const CURSOR_TAG: &str = "graph3";
/// `graph4`: a multi-slice cursor written only when Exchange Online returned
/// `ErrorExceededFindCountLimit` and the window was split into narrower slices.
const MULTI_CURSOR_TAG: &str = "graph4";
/// At most this many occurrences are kept in memory; past it the memory starts again empty.
const MAX_MEMBERS: usize = 100_000;
/// Hosts of Outlook's own pages for an event (`webLink`).
const WEB_HOSTS: [&str; 3] = [
    "outlook.office365.com",
    "outlook.office.com",
    "outlook.live.com",
];

impl CalendarSource for Graph {
    fn capabilities(&self) -> CalendarCapabilities {
        CalendarCapabilities {
            scheduling: Scheduling::Provider,
            conferences: vec![ConferenceKind::Teams],
            poll: POLL,
            writes: true,
        }
    }

    fn calendars(&self) -> BoxFuture<'_, contract::Result<Vec<CalendarInfo>>> {
        Box::pin(async move {
            let primary = self.primary().await.map_err(|e| self.contract(e))?;
            let _ = self.primary_id.set(primary.id.clone());
            Ok(vec![info(primary)])
        })
    }

    fn changes<'a>(
        &'a self,
        calendar: &'a str,
        window: &'a CalendarRange,
        cursor: Option<&'a CalendarCursor>,
    ) -> BoxFuture<'a, contract::Result<CalendarPage>> {
        Box::pin(async move {
            if calendar != self.primary_id().await.map_err(|e| self.contract(e))? {
                return Err(contract::Error::Rejected(
                    "Hyperbox reads only the primary Outlook calendar".into(),
                ));
            }
            self.read(window, cursor)
                .await
                .map_err(|e| self.contract(e))
        })
    }

    fn put<'a>(
        &'a self,
        calendar: &'a str,
        object: &'a CalendarObject,
        previous: Option<&'a CalendarObject>,
        request: &'a str,
    ) -> BoxFuture<'a, contract::Result<WriteResult>> {
        Box::pin(async move {
            let calendar = self.writable(calendar).await?;
            self.put_object(&calendar, object, previous, request)
                .await
                .map_err(|e| self.contract(e))
        })
    }

    fn delete<'a>(
        &'a self,
        calendar: &'a str,
        uid: &'a str,
        revision: &'a str,
    ) -> BoxFuture<'a, contract::Result<WriteResult>> {
        Box::pin(async move {
            let calendar = self.writable(calendar).await?;
            self.delete_object(&calendar, uid, revision)
                .await
                .map_err(|e| self.contract(e))
        })
    }

    fn respond<'a>(
        &'a self,
        calendar: &'a str,
        key: &'a ItemKey,
        answer: Rsvp,
        notify: bool,
    ) -> BoxFuture<'a, contract::Result<WriteResult>> {
        Box::pin(async move {
            let calendar = self.writable(calendar).await?;
            self.respond_to(&calendar, key, answer, notify)
                .await
                .map_err(|e| self.contract(e))
        })
    }
}

/// `err`, with `page` (the admin-consent page of the client) as the `help` of a
/// refused consent that names none.
pub(crate) fn with_page(err: Error, page: Option<&crate::ConsentPage>) -> Error {
    match err {
        Error::Blocked {
            reason: Blocked::AdminConsent,
            help: None,
        } => Error::Blocked {
            reason: Blocked::AdminConsent,
            help: page.and_then(|page| page()),
        },
        err => err,
    }
}

fn info(calendar: Calendar) -> CalendarInfo {
    CalendarInfo {
        remote_id: calendar.id,
        name: calendar.name,
        primary: true,
        writable: calendar.can_edit,
        color: calendar.color,
        timezone: None,
    }
}

/// Where a page set is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    /// The next page of a `Window` snapshot.
    Window,
    /// The next page of a `Delta`.
    Delta,
    /// The set is finished: the link is the `deltaLink`.
    Done,
}

impl Step {
    fn name(self) -> &'static str {
        match self {
            Self::Window => "window",
            Self::Delta => "delta",
            Self::Done => "done",
        }
    }

    fn named(name: &str) -> Option<Self> {
        [Self::Window, Self::Delta, Self::Done]
            .into_iter()
            .find(|s| s.name() == name)
    }
}

/// Remaining slices in a multi-slice page set.
#[derive(Debug, Clone, PartialEq, Eq)]
enum RestSlices {
    None,
    Window(Vec<Span>),
    Delta(Vec<(Span, Url)>),
}

/// One whole-window link (`graph3`), or several contiguous slices (`graph4`) when Exchange Online
/// refused the whole window with `ErrorExceededFindCountLimit`.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Slices {
    Single {
        step: Step,
        link: Url,
    },
    Multi {
        step: Step,
        done: Vec<(Span, Url)>,
        current: Option<(Span, Url)>,
        rest: RestSlices,
    },
}

/// The engine's cursor of the primary calendar.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Position {
    window: Span,
    /// A converted series was read since the last fresh `Window` snapshot.
    series: bool,
    slices: Slices,
}

#[derive(Serialize, Deserialize)]
struct StoredMulti {
    window: (String, String),
    step: String,
    series: bool,
    done: Vec<(String, String, String)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    current: Option<(String, String, String)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    rest_window: Vec<(String, String)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    rest_delta: Vec<(String, String, String)>,
}

fn parse_span(start: &str, end: &str) -> Option<Span> {
    let start: Timestamp = start.parse().ok()?;
    let end: Timestamp = end.parse().ok()?;
    (start < end).then_some(Span { start, end })
}

fn parse_slice_link(start: &str, end: &str, link: &str) -> Option<(Span, Url)> {
    if link.len() > MAX_LINK_BYTES {
        return None;
    }
    let span = parse_span(start, end)?;
    let url = api::delta_link(link)?;
    span.matches_url(&url).then_some((span, url))
}

fn encode_span(span: Span) -> (String, String) {
    (span.start.to_string(), span.end.to_string())
}

fn encode_slice_link(span: Span, link: &Url) -> (String, String, String) {
    (
        span.start.to_string(),
        span.end.to_string(),
        link.to_string(),
    )
}

/// Checks that `spans` partition `window` contiguously with at least two and at most `MAX_SLICES`
/// slices.
fn contiguous_slices(window: Span, spans: &[Span]) -> bool {
    if spans.len() < 2 || spans.len() > MAX_SLICES {
        return false;
    }
    if spans[0].start != window.start || spans[spans.len() - 1].end != window.end {
        return false;
    }
    spans.windows(2).all(|pair| pair[0].end == pair[1].start)
}

impl Position {
    fn encode(&self) -> CalendarCursor {
        match &self.slices {
            Slices::Single { step, link } => {
                let Span { start, end } = self.window;
                CalendarCursor(format!(
                    "{CURSOR_TAG} {start} {end} {} {} {link}",
                    step.name(),
                    u8::from(self.series),
                ))
            }
            Slices::Multi {
                step,
                done,
                current,
                rest,
            } => {
                let (rest_window, rest_delta) = match rest {
                    RestSlices::None => (Vec::new(), Vec::new()),
                    RestSlices::Window(spans) => {
                        (spans.iter().copied().map(encode_span).collect(), Vec::new())
                    }
                    RestSlices::Delta(items) => (
                        Vec::new(),
                        items
                            .iter()
                            .map(|(span, link)| encode_slice_link(*span, link))
                            .collect(),
                    ),
                };
                let stored = StoredMulti {
                    window: encode_span(self.window),
                    step: step.name().to_owned(),
                    series: self.series,
                    done: done
                        .iter()
                        .map(|(span, link)| encode_slice_link(*span, link))
                        .collect(),
                    current: current
                        .as_ref()
                        .map(|(span, link)| encode_slice_link(*span, link)),
                    rest_window,
                    rest_delta,
                };
                let json = serde_json::to_string(&stored).expect("multi cursor serializes");
                CalendarCursor(format!("{MULTI_CURSOR_TAG} {json}"))
            }
        }
    }

    /// `None` for a cursor of another build or backend, and for a link off Graph's root: a
    /// stored value is not trusted with the token.
    fn decode(cursor: &CalendarCursor) -> Option<Self> {
        if let Some(json) = cursor.0.strip_prefix(&format!("{MULTI_CURSOR_TAG} ")) {
            if cursor.0.len() > MAX_CURSOR_BYTES {
                return None;
            }
            return Self::decode_multi(json);
        }
        let mut parts = cursor.0.split(' ');
        if parts.next()? != CURSOR_TAG {
            return None;
        }
        let start = parts.next()?.parse().ok()?;
        let end = parts.next()?.parse().ok()?;
        let step = Step::named(parts.next()?)?;
        let series = match parts.next()? {
            "0" => false,
            "1" => true,
            _ => return None,
        };
        let link = api::delta_link(parts.next()?)?;
        parts.next().is_none().then_some(Self {
            window: Span { start, end },
            series,
            slices: Slices::Single { step, link },
        })
    }

    fn decode_multi(json: &str) -> Option<Self> {
        let stored: StoredMulti = serde_json::from_str(json).ok()?;
        let window = parse_span(&stored.window.0, &stored.window.1)?;
        let step = Step::named(&stored.step)?;
        if stored.done.len() > MAX_SLICES
            || stored.rest_window.len() > MAX_SLICES
            || stored.rest_delta.len() > MAX_SLICES
        {
            return None;
        }
        let done: Vec<(Span, Url)> = stored
            .done
            .iter()
            .map(|(s, e, l)| parse_slice_link(s, e, l))
            .collect::<Option<_>>()?;
        let current = match &stored.current {
            Some((s, e, l)) => Some(parse_slice_link(s, e, l)?),
            None => None,
        };
        let rest = match step {
            Step::Done => {
                if current.is_some()
                    || !stored.rest_window.is_empty()
                    || !stored.rest_delta.is_empty()
                {
                    return None;
                }
                RestSlices::None
            }
            Step::Window => {
                if current.is_none() || !stored.rest_delta.is_empty() {
                    return None;
                }
                let spans: Vec<Span> = stored
                    .rest_window
                    .iter()
                    .map(|(s, e)| parse_span(s, e))
                    .collect::<Option<_>>()?;
                RestSlices::Window(spans)
            }
            Step::Delta => {
                if current.is_none() || !stored.rest_window.is_empty() {
                    return None;
                }
                let deltas: Vec<(Span, Url)> = stored
                    .rest_delta
                    .iter()
                    .map(|(s, e, l)| parse_slice_link(s, e, l))
                    .collect::<Option<_>>()?;
                RestSlices::Delta(deltas)
            }
        };
        let mut seen_links = HashSet::new();
        for (_, url) in done.iter().chain(current.iter()).chain(match &rest {
            RestSlices::Delta(deltas) => deltas.as_slice(),
            _ => &[],
        }) {
            if !seen_links.insert(url.as_str()) {
                return None;
            }
        }
        let mut all_spans: Vec<Span> = done.iter().map(|(s, _)| *s).collect();
        if let Some((span, _)) = &current {
            all_spans.push(*span);
        }
        match &rest {
            RestSlices::None => {}
            RestSlices::Window(spans) => all_spans.extend(spans.iter().copied()),
            RestSlices::Delta(deltas) => all_spans.extend(deltas.iter().map(|(s, _)| *s)),
        }
        if !contiguous_slices(window, &all_spans) {
            return None;
        }
        Some(Self {
            window,
            series: stored.series,
            slices: Slices::Multi {
                step,
                done,
                current,
                rest,
            },
        })
    }
}

fn has_skip_token(url: &Url) -> bool {
    url.query_pairs()
        .any(|(k, _)| k.eq_ignore_ascii_case("$skiptoken"))
}

/// The engine's window as UTC instants.
fn span(window: &CalendarRange) -> Result<Span> {
    let at = |ms| Timestamp::from_millisecond(ms).ok();
    match (at(window.start_ms), at(window.end_ms)) {
        (Some(start), Some(end)) if start < end => Ok(Span { start, end }),
        _ => Err(Error::Invalid("the sync window is empty".into())),
    }
}

impl Graph {
    /// The primary calendar's id: read once, then kept.
    async fn primary_id(&self) -> Result<&str> {
        if let Some(id) = self.primary_id.get() {
            return Ok(id);
        }
        let id = self.primary().await?.id;
        Ok(self.primary_id.get_or_init(|| id))
    }

    /// Marks the account's own attendee entry in `items`.
    pub(crate) fn mark_self(&self, items: &mut [CalendarItem]) {
        if self.address.is_empty() {
            return;
        }
        for guest in items.iter_mut().flat_map(|i| &mut i.event.details.guests) {
            guest.is_self = guest.email.eq_ignore_ascii_case(&self.address);
        }
    }

    /// The primary calendar, when it is `calendar` and the mailbox may change it.
    async fn writable(&self, calendar: &str) -> Result<Calendar> {
        let primary = self.primary().await.map_err(|e| self.contract(e))?;
        let _ = self.primary_id.set(primary.id.clone());
        if primary.id != calendar {
            return Err(Error::Rejected(
                "Hyperbox changes only the primary Outlook calendar".into(),
            ));
        }
        if !primary.can_edit {
            return Err(Error::Rejected("This Outlook calendar is read only".into()));
        }
        Ok(primary)
    }

    pub(crate) fn memo(&self) -> MutexGuard<'_, Memo> {
        self.series
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn delta_url(&self, span: Span) -> Url {
        let mut url = self.api.url(&["me", "calendarView", "delta"]);
        url.query_pairs_mut()
            .append_pair("startDateTime", &span.start.to_string())
            .append_pair("endDateTime", &span.end.to_string());
        url
    }

    async fn read(
        &self,
        window: &CalendarRange,
        cursor: Option<&CalendarCursor>,
    ) -> Result<CalendarPage> {
        enum Mode {
            Window {
                done: Vec<(Span, Url)>,
                current: Span,
                url: Url,
                rest: VecDeque<Span>,
                series: bool,
            },
            Delta {
                starting: bool,
                done: Vec<(Span, Url)>,
                current: Span,
                url: Url,
                rest: VecDeque<(Span, Url)>,
                series: bool,
            },
        }

        let window = span(window)?;
        let decoded = cursor
            .and_then(Position::decode)
            .filter(|at| at.window == window);
        let mut mode = match decoded {
            None => {
                let reuse = self
                    .memo()
                    .last_slices
                    .take()
                    .filter(|(was, spans)| *was == window && contiguous_slices(window, spans));
                *self.memo() = Memo {
                    filling: Some(window),
                    ..Memo::default()
                };
                match reuse {
                    Some((_, spans)) => {
                        let mut rest: VecDeque<Span> = spans.into();
                        let first = rest.pop_front().expect("contiguous_slices has >= 2");
                        Mode::Window {
                            done: Vec::new(),
                            current: first,
                            url: self.delta_url(first),
                            rest,
                            series: false,
                        }
                    }
                    None => Mode::Window {
                        done: Vec::new(),
                        current: window,
                        url: self.delta_url(window),
                        rest: VecDeque::new(),
                        series: false,
                    },
                }
            }
            Some(Position {
                series,
                slices: Slices::Single { step, link },
                ..
            }) => match step {
                Step::Window => Mode::Window {
                    done: Vec::new(),
                    current: window,
                    url: link,
                    rest: VecDeque::new(),
                    series,
                },
                Step::Delta => Mode::Delta {
                    starting: false,
                    done: Vec::new(),
                    current: window,
                    url: link,
                    rest: VecDeque::new(),
                    series,
                },
                Step::Done => {
                    self.memo().clear_round();
                    Mode::Delta {
                        starting: true,
                        done: Vec::new(),
                        current: window,
                        url: link,
                        rest: VecDeque::new(),
                        series,
                    }
                }
            },
            Some(Position {
                series,
                slices:
                    Slices::Multi {
                        step,
                        done,
                        current,
                        rest,
                    },
                ..
            }) => match (step, current, rest) {
                (Step::Window, Some((cur, link)), RestSlices::Window(rest)) => Mode::Window {
                    done,
                    current: cur,
                    url: link,
                    rest: rest.into(),
                    series,
                },
                (Step::Delta, Some((cur, link)), RestSlices::Delta(rest)) => {
                    // Multi-slice delta conflict protection relies on in-memory `Memo` sets
                    // (live/removed members, removed masters, spans). After a process restart
                    // `delta_slice` is empty: expire the cursor so the engine drops partial
                    // staged updates and runs a clean `Window` snapshot.
                    if self.memo().delta_slice.is_none() {
                        return Err(Error::CursorExpired(
                            "the calendar sync needs a fresh window snapshot".into(),
                        ));
                    }
                    Mode::Delta {
                        starting: false,
                        done,
                        current: cur,
                        url: link,
                        rest: rest.into(),
                        series,
                    }
                }
                (Step::Done, None, RestSlices::None) => {
                    self.memo().clear_round();
                    let mut queue: VecDeque<(Span, Url)> = done.into();
                    let (cur, link) = queue.pop_front().expect("multi cursor has >= 2 slices");
                    Mode::Delta {
                        starting: true,
                        done: Vec::new(),
                        current: cur,
                        url: link,
                        rest: queue,
                        series,
                    }
                }
                _ => unreachable!("Position::decode_multi validates step invariants"),
            },
        };

        loop {
            let url = match &mode {
                Mode::Window { url, .. } | Mode::Delta { url, .. } => url.clone(),
            };
            let mut page_size = PAGE_SIZE;
            let body = match self.api.delta_page(&url, &mut page_size).await? {
                Ok(body) => body,
                Err(answer) if error::is_find_count_limit(answer.status, &answer.body) => {
                    match &mut mode {
                        Mode::Window { url, .. } if has_skip_token(url) => {
                            self.memo().clear_round();
                            return Err(error::find_count_expired());
                        }
                        Mode::Window {
                            done,
                            current,
                            url,
                            rest,
                            ..
                        } if done.len() + 2 + rest.len() <= MAX_SLICES => {
                            let Some((left, right)) = current.split() else {
                                self.memo().clear_round();
                                return Err(error::find_count_limit());
                            };
                            let target_ms = left.duration_ms().max(right.duration_ms());
                            presplit_rest(done.len(), target_ms, rest);
                            rest.push_front(right);
                            *current = left;
                            *url = self.delta_url(left);
                            continue;
                        }
                        Mode::Window { .. } => {
                            self.memo().clear_round();
                            return Err(error::find_count_limit());
                        }
                        Mode::Delta {
                            starting: true,
                            current,
                            url,
                            rest,
                            ..
                        } if !has_skip_token(url) && 2 + rest.len() <= MAX_SLICES => {
                            let Some((left, right)) = current.split() else {
                                self.memo().clear_round();
                                return Err(error::find_count_expired());
                            };
                            *self.memo() = Memo {
                                filling: Some(window),
                                ..Memo::default()
                            };
                            let mut pending: VecDeque<Span> =
                                rest.iter().map(|(span, _)| *span).collect();
                            let target_ms = left.duration_ms().max(right.duration_ms());
                            presplit_rest(0, target_ms, &mut pending);
                            pending.push_front(right);
                            mode = Mode::Window {
                                done: Vec::new(),
                                current: left,
                                url: self.delta_url(left),
                                rest: pending,
                                series: false,
                            };
                            continue;
                        }
                        Mode::Delta { .. } => {
                            self.memo().clear_round();
                            return Err(error::find_count_expired());
                        }
                    }
                }
                Err(answer) => {
                    let err = self.api.failure(&answer, Asked::Delta).await;
                    if matches!(
                        err,
                        Error::Rejected(_) | Error::CursorExpired(_) | Error::NotFound(_)
                    ) {
                        self.memo().clear_round();
                    }
                    return Err(err);
                }
            };
            let mut raw = parse_page(&body)?;
            let (coverage, current_slice, multi, series) = match &mode {
                Mode::Window {
                    done,
                    current,
                    rest,
                    series,
                    ..
                } => (
                    Coverage::Window,
                    *current,
                    !done.is_empty() || !rest.is_empty(),
                    *series,
                ),
                Mode::Delta {
                    starting,
                    done,
                    current,
                    rest,
                    series,
                    ..
                } => {
                    let multi = !done.is_empty() || !rest.is_empty();
                    let unknown_removal = if multi {
                        raw.has_removed() && self.memo().complete != Some(window)
                    } else {
                        *series && !self.memo().knows_removals(&window, &raw)
                    };
                    if unknown_removal {
                        if *starting {
                            *self.memo() = Memo {
                                filling: Some(window),
                                ..Memo::default()
                            };
                            let pending: VecDeque<Span> =
                                rest.iter().map(|(span, _)| *span).collect();
                            mode = Mode::Window {
                                done: Vec::new(),
                                current: *current,
                                url: self.delta_url(*current),
                                rest: pending,
                                series: false,
                            };
                            continue;
                        }
                        self.memo().clear_round();
                        return Err(Error::CursorExpired(
                            "the calendar sync needs a fresh window snapshot".into(),
                        ));
                    }
                    (Coverage::Delta, *current, multi, *series)
                }
            };
            enum PageUpdate {
                Live(Option<Span>),
                Removed,
            }
            // Read-only filtering and master lookup before fallible HTTP calls: Memo is mutated
            // only once the page is ready to commit.
            let (wanted, page_updates) = {
                let memo = self.memo();
                let same_slice = memo.delta_slice == Some(current_slice);
                let in_prev_live = |id: &str| {
                    memo.delta_prev_live.contains(id)
                        || (!same_slice && memo.delta_slice_live.contains(id))
                };
                let in_curr_slice_live =
                    |id: &str| same_slice && memo.delta_slice_live.contains(id);
                if multi && coverage == Coverage::Delta {
                    raw.said.retain(|(id, said)| match said {
                        Said::Live(_) => true,
                        Said::Removed => {
                            if in_prev_live(id) && !in_curr_slice_live(id) {
                                return false;
                            }
                            if !in_curr_slice_live(id)
                                && let Some(span) = memo.spans.get(id)
                                && !span.overlaps(&current_slice)
                            {
                                return false;
                            }
                            true
                        }
                    });
                }
                let page_updates: Vec<(String, PageUpdate)> = raw
                    .said
                    .iter()
                    .map(|(id, said)| match said {
                        Said::Live(event) => (id.clone(), PageUpdate::Live(event.span())),
                        Said::Removed => (id.clone(), PageUpdate::Removed),
                    })
                    .collect();
                let wanted: BTreeSet<String> = raw
                    .said
                    .iter()
                    .filter_map(|(id, said)| match said {
                        Said::Live(event) => member_of(event).map(str::to_owned),
                        Said::Removed => memo.members.get(id).map(|(series, _)| {
                            memo.id_of(series).unwrap_or_else(|| series.clone())
                        }),
                    })
                    .filter(|series| !memo.masters.contains_key(series))
                    .collect();
                (wanted, page_updates)
            };
            let mut fetched = Vec::with_capacity(wanted.len());
            if !wanted.is_empty() {
                let calendar = self.primary_id().await?.to_owned();
                for series in wanted {
                    let master = self.series_master(&calendar, &series).await?;
                    fetched.push((series, master));
                }
            }
            let mut memo = self.memo();
            if let Err(err) = check_page_conflicts(&raw, &memo, &fetched, coverage, current_slice) {
                memo.clear_round();
                return Err(err);
            }
            let has_own_single = raw.said.iter().any(|(_, said)| match said {
                Said::Live(event) => {
                    event.kind == EventType::SingleInstance
                        && own_uid(event.transaction_id.as_deref())
                            .is_some_and(|uid| uid != event.id && !memo.taken(uid, &event.id))
                        && when(event).is_some()
                }
                Said::Removed => false,
            });
            let series = series
                || !memo.keys.is_empty()
                || has_own_single
                || memo
                    .masters
                    .values()
                    .any(|master| matches!(master, Master::Mapped(_)))
                || fetched
                    .iter()
                    .any(|(_, master)| matches!(master, Master::Mapped(_)));
            let link = raw.link.clone();
            let raw_more = raw.more;
            let (more, slices) = match mode {
                Mode::Window {
                    mut done,
                    current,
                    mut rest,
                    ..
                } => {
                    if raw_more {
                        let slices = if !done.is_empty() || !rest.is_empty() {
                            Slices::Multi {
                                step: Step::Window,
                                done,
                                current: Some((current, link)),
                                rest: RestSlices::Window(rest.into()),
                            }
                        } else {
                            Slices::Single {
                                step: Step::Window,
                                link,
                            }
                        };
                        (true, slices)
                    } else {
                        done.push((current, link));
                        if let Some(next) = rest.pop_front() {
                            let next_url = self.delta_url(next);
                            (
                                true,
                                Slices::Multi {
                                    step: Step::Window,
                                    done,
                                    current: Some((next, next_url)),
                                    rest: RestSlices::Window(rest.into()),
                                },
                            )
                        } else if done.len() == 1 {
                            (
                                false,
                                Slices::Single {
                                    step: Step::Done,
                                    link: done.pop().unwrap().1,
                                },
                            )
                        } else {
                            (
                                false,
                                Slices::Multi {
                                    step: Step::Done,
                                    done,
                                    current: None,
                                    rest: RestSlices::None,
                                },
                            )
                        }
                    }
                }
                Mode::Delta {
                    mut done,
                    current,
                    mut rest,
                    ..
                } => {
                    if raw_more {
                        let slices = if !done.is_empty() || !rest.is_empty() {
                            Slices::Multi {
                                step: Step::Delta,
                                done,
                                current: Some((current, link)),
                                rest: RestSlices::Delta(rest.into()),
                            }
                        } else {
                            Slices::Single {
                                step: Step::Delta,
                                link,
                            }
                        };
                        (true, slices)
                    } else {
                        done.push((current, link));
                        if let Some(next) = rest.pop_front() {
                            (
                                true,
                                Slices::Multi {
                                    step: Step::Delta,
                                    done,
                                    current: Some(next),
                                    rest: RestSlices::Delta(rest.into()),
                                },
                            )
                        } else if done.len() == 1 {
                            (
                                false,
                                Slices::Single {
                                    step: Step::Done,
                                    link: done.pop().unwrap().1,
                                },
                            )
                        } else {
                            (
                                false,
                                Slices::Multi {
                                    step: Step::Done,
                                    done,
                                    current: None,
                                    rest: RestSlices::None,
                                },
                            )
                        }
                    }
                }
            };
            let is_multi_cursor = matches!(slices, Slices::Multi { .. });
            let finished_slices = if !more {
                match &slices {
                    Slices::Multi {
                        step: Step::Done,
                        done,
                        ..
                    } => Some(done.iter().map(|(s, _)| *s).collect::<Vec<Span>>()),
                    _ => None,
                }
            } else {
                None
            };
            let cursor = Position {
                window,
                series,
                slices: slices.clone(),
            }
            .encode();
            // Validate multi-slice cursor symmetry (byte cap, per-link cap, bounds, unique links)
            // before mutating `Memo` via `assemble_page`.
            if is_multi_cursor && Position::decode(&cursor).is_none() {
                memo.clear_round();
                return Err(error::find_count_limit());
            }
            // Coalesce empty finished slices inside a multi-slice `Delta` round so idle polls
            // advance directly to the next slice without returning empty `CalendarPage`s that
            // trigger intermediate SQLite checkpoint writes.
            if coverage == Coverage::Delta
                && !raw_more
                && raw.said.is_empty()
                && raw.skipped == 0
                && let Slices::Multi {
                    step: Step::Delta,
                    done,
                    current: Some((next_slice, next_url)),
                    rest: RestSlices::Delta(next_rest),
                } = slices
            {
                if memo.delta_slice != Some(current_slice) {
                    let prev: Vec<String> = memo.delta_slice_live.drain().collect();
                    memo.delta_prev_live.extend(prev);
                    memo.delta_slice = Some(current_slice);
                }
                drop(memo);
                mode = Mode::Delta {
                    starting: false,
                    done,
                    current: next_slice,
                    url: next_url,
                    rest: next_rest.into(),
                    series,
                };
                continue;
            }
            let mut page = assemble_page(raw, &mut memo, &fetched, coverage);
            if coverage == Coverage::Delta {
                if memo.delta_slice != Some(current_slice) {
                    let prev: Vec<String> = memo.delta_slice_live.drain().collect();
                    memo.delta_prev_live.extend(prev);
                    memo.delta_slice = Some(current_slice);
                }
                for (id, update) in page_updates {
                    match update {
                        PageUpdate::Live(span) => {
                            memo.delta_slice_live.insert(id.clone());
                            if multi && let Some(span) = span {
                                memo.remember_span(&id, span);
                            }
                        }
                        PageUpdate::Removed => {
                            memo.delta_slice_live.remove(&id);
                            memo.delta_prev_live.remove(&id);
                            if multi && memo.spans.remove(&id).is_some() {
                                memo.round_removed_any = true;
                            }
                        }
                    }
                }
            } else if multi {
                for (id, update) in page_updates {
                    match update {
                        PageUpdate::Live(Some(span)) => memo.remember_span(&id, span),
                        PageUpdate::Live(None) => {}
                        PageUpdate::Removed => {
                            memo.spans.remove(&id);
                        }
                    }
                }
            }
            if !more {
                if coverage == Coverage::Window && memo.filling == Some(window) {
                    memo.complete = Some(window);
                    memo.filling = None;
                }
                memo.last_slices = finished_slices.map(|spans| (window, spans));
                memo.round_removed_any = false;
                memo.clear_round();
            }
            drop(memo);
            self.mark_self(&mut page.items);
            return Ok(CalendarPage {
                objects: page.objects,
                items: page.items,
                removed: page.removed,
                cursor,
                more,
                coverage,
                skipped: page.skipped,
            });
        }
    }

    /// The master of `series`, read once per page set.
    async fn series_master(&self, calendar: &str, series: &str) -> Result<Master> {
        let request = self.event_request(calendar, series);
        let answer = self.api.send(&request).await?;
        if answer.is_success() {
            return Ok(serde_json::from_slice::<Event>(&answer.body)
                .ok()
                .map_or(Master::Hidden, master));
        }
        match answer.status {
            StatusCode::NOT_FOUND if answer.busy.is_none() => Ok(Master::Gone),
            StatusCode::FORBIDDEN => Ok(Master::Hidden),
            _ => match self.api.failure(&answer, Asked::Item).await {
                Error::Rejected(_) => Ok(Master::Refused),
                err => Err(err),
            },
        }
    }
}

/// What the source keeps in memory of series. Never stored: after a restart it is empty.
#[derive(Debug, Default)]
pub(crate) struct Memo {
    /// The masters read in the page set in progress: each is read once per set.
    masters: HashMap<String, Master>,
    /// The occurrences and exceptions of converted series that this process read: by id,
    /// their series and RECURRENCE-ID, for an `@removed` that names only the id.
    members: HashMap<String, (String, String)>,
    /// Current Graph id of each converted `(series_uid, rid)` member read in this process:
    /// persists across `clear_round()` and clears in `forget()`. Used to detect cross-round
    /// `@removed(old_id)` notifications after an occurrence moved across a slice boundary under a
    /// replacement Graph id.
    member_ids: HashMap<(String, String), String>,
    /// `members` holds every one in this window: a `Window` snapshot that began in this
    /// process ended.
    complete: Option<Span>,
    /// The window of the `Window` snapshot that began in this process and goes on.
    filling: Option<Span>,
    /// The series whose instances this process read as the server's (their master did not
    /// convert): `members` does not hold them, so when one converts the memory is not complete.
    unconverted: HashSet<String>,
    /// The key of each event that Hyperbox made (its client id), by Graph id.
    keys: HashMap<String, String>,
    /// The Graph id of each such key.
    ids: HashMap<String, String>,
    /// Last known UTC span of each live instance read in a multi-slice calendar: used to ignore
    /// `@removed` notifications from slices that never owned the event.
    spans: HashMap<String, Span>,
    /// The slice currently being read in the `Delta` round in progress.
    delta_slice: Option<Span>,
    /// Instance ids seen live in earlier slices of the `Delta` round in progress.
    delta_prev_live: HashSet<String>,
    /// Instance ids seen live in `delta_slice` so far.
    delta_slice_live: HashSet<String>,
    /// `(series_uid, rid)` pairs whose occurrence removal was emitted in a `Delta` round:
    /// persists across `clear_round()` and clears in `forget()`, on fresh `Window` snapshot, on
    /// live `Exception`, and when a whole series leaves. Prevents a later-round plain
    /// `Occurrence` (which emits no `CalendarItem`) from leaving a synced tombstone behind.
    removed_member_keys: HashSet<(String, String)>,
    /// `(series_uid, rid) -> graph_id` for live converted series members (both plain
    /// `Occurrence` items and live `Exception` items) seen earlier in this `Delta` round.
    delta_live_members: HashMap<(String, String), String>,
    /// Graph series ids whose whole-series removal was already emitted in this page set.
    series_removed: HashSet<String>,
    /// Graph series ids removed via `Master::Gone` (404) in this page set: a later page or slice
    /// seeing a live occurrence of one returns `CursorExpired`.
    removed_masters: HashSet<String>,
    /// Whether this `Delta` round popped entries from `members` or `spans` before finishing: if
    /// the round is aborted or abandoned before `!more`, `clear_round` invalidates `complete` so
    /// replaying the old cursor resnapshots safely.
    round_removed_any: bool,
    /// Proven multi-slice partition from the last completed round for this window: reused on
    /// same-window re-snapshots (`cursor == None`) until restart or window shift to avoid
    /// repeating `ErrorExceededFindCountLimit` 500s.
    last_slices: Option<(Span, Vec<Span>)>,
}

impl Memo {
    /// Whether each id that `raw` removes can be keyed: the memory is complete for `window`,
    /// or knows every one.
    fn knows_removals(&self, window: &Span, raw: &Raw) -> bool {
        self.complete == Some(*window)
            || raw.said.iter().all(|(id, said)| {
                matches!(said, Said::Live(_))
                    || self.members.contains_key(id)
                    || self.keys.contains_key(id)
            })
    }

    /// The key of the event `id`: the client id Hyperbox made it with, else `id`.
    pub(crate) fn key_of(&self, id: &str) -> String {
        self.keys.get(id).cloned().unwrap_or_else(|| id.to_owned())
    }

    /// The Graph id of the key `uid`, when it is the client id of an event this process read
    /// or made.
    pub(crate) fn id_of(&self, uid: &str) -> Option<String> {
        self.ids.get(uid).cloned()
    }

    /// Whether the key `uid` names another event than `id`.
    fn taken(&self, uid: &str, id: &str) -> bool {
        uid != id && self.ids.get(uid).is_some_and(|other| other != id)
    }

    /// The event `id` is keyed by `uid`.
    pub(crate) fn alias(&mut self, id: &str, uid: &str) {
        if id == uid {
            return;
        }
        if self.keys.len() >= MAX_MEMBERS {
            self.forget();
        }
        self.keys.insert(id.to_owned(), uid.to_owned());
        self.ids.insert(uid.to_owned(), id.to_owned());
    }

    fn remember(&mut self, id: String, series: String, rid: String) {
        let key = (series.clone(), rid.clone());
        if (self.members.len() >= MAX_MEMBERS && !self.members.contains_key(&id))
            || (self.member_ids.len() >= MAX_MEMBERS && !self.member_ids.contains_key(&key))
        {
            self.forget();
        }
        self.member_ids.insert(key, id.clone());
        self.members.insert(id, (series, rid));
    }

    fn remember_span(&mut self, id: &str, span: Span) {
        if self.spans.len() >= MAX_MEMBERS && !self.spans.contains_key(id) {
            self.forget();
        }
        self.spans.insert(id.to_owned(), span);
    }

    fn remember_removed_member(&mut self, key: (String, String)) {
        if self.removed_member_keys.len() >= MAX_MEMBERS && !self.removed_member_keys.contains(&key)
        {
            self.forget();
        }
        self.removed_member_keys.insert(key);
    }

    fn not_converted(&mut self, series: String) {
        if self.unconverted.len() >= MAX_MEMBERS {
            self.forget();
        }
        self.unconverted.insert(series);
    }

    /// A series that converts after its instances were read as the server's.
    fn converted(&mut self, series: &str) {
        if self.unconverted.remove(series) {
            self.complete = None;
        }
    }

    /// Clears per-round state between page sets (`members`, `member_ids`, and
    /// `removed_member_keys` persist across rounds). If the previous round removed entries from
    /// `members` or `spans` without completing (`!more`), invalidates `complete` so replaying the
    /// old cursor triggers a clean `Window` snapshot.
    fn clear_round(&mut self) {
        self.masters.clear();
        self.delta_slice = None;
        self.delta_prev_live.clear();
        self.delta_slice_live.clear();
        self.delta_live_members.clear();
        self.series_removed.clear();
        self.removed_masters.clear();
        if self.round_removed_any {
            self.complete = None;
            self.round_removed_any = false;
        }
    }

    /// Drops what the memory holds: it is not complete, and the snapshot in progress cannot
    /// make it so.
    fn forget(&mut self) {
        self.members.clear();
        self.member_ids.clear();
        self.removed_member_keys.clear();
        self.unconverted.clear();
        self.keys.clear();
        self.ids.clear();
        self.spans.clear();
        self.delta_slice = None;
        self.delta_prev_live.clear();
        self.delta_slice_live.clear();
        self.delta_live_members.clear();
        self.series_removed.clear();
        self.removed_masters.clear();
        self.round_removed_any = false;
        self.last_slices = None;
        self.complete = None;
        self.filling = None;
    }
}

/// What the GET of a series master gave.
#[derive(Debug, Clone)]
pub(crate) enum Master {
    /// Converted to RRULE: the master's item and object, and how its occurrences are keyed.
    Mapped(Arc<Mapped>),
    /// Read, with a pattern that does not map: the instances stay the server's, and a stored
    /// master leaves.
    Unknown,
    /// Not given (403), or not a master that reads: the instances stay the server's; a stored
    /// master stays.
    Hidden,
    /// 404: the series is gone.
    Gone,
    /// Another 4xx: its instances are skipped, so the sweep waits.
    Refused,
}

#[derive(Debug, Clone)]
pub(crate) struct Mapped {
    pub(crate) item: CalendarItem,
    object: ObjectInfo,
    all_day: bool,
    /// The IANA zone of a timed series.
    zone: Option<String>,
}

/// A series master as Graph gives it by id.
pub(crate) fn master(event: Event) -> Master {
    if event.kind != EventType::SeriesMaster || event.id.is_empty() {
        return Master::Hidden;
    }
    let zone = event
        .original_start_time_zone
        .as_deref()
        .and_then(|name| hyperbox_ical::tz::to_iana(name, None));
    let (Some(when), Some(pattern)) = (when(&event), event.recurrence.as_ref()) else {
        return Master::Hidden;
    };
    // A timed series repeats in its zone: without one, daylight saving would move it.
    if !event.is_all_day && zone.is_none() {
        return Master::Unknown;
    }
    let Some(recurrence) = recurrence::rules(pattern, &when, &event.cancelled_occurrences) else {
        return Master::Unknown;
    };
    let all_day = event.is_all_day;
    match keyed(build(
        event,
        ItemKind::Master { recurrence },
        Occurrence::Single,
    )) {
        Some((item, object)) => Master::Mapped(Arc::new(Mapped {
            item,
            object,
            all_day,
            zone,
        })),
        None => Master::Hidden,
    }
}

/// The series of an occurrence or an exception.
fn member_of(event: &Event) -> Option<&str> {
    matches!(event.kind, EventType::Occurrence | EventType::Exception)
        .then_some(event.series_master_id.as_deref()?)
        .filter(|series| !series.is_empty())
}

/// An occurrence or an exception of the converted series `mapped`: its RECURRENCE-ID, and its
/// `Exception` item when it is not a plain occurrence (an exception, or one Outlook marks
/// cancelled).
pub(crate) fn member(event: Event, mapped: &Mapped) -> Option<(String, Option<CalendarItem>)> {
    let rid = recurrence::recurrence_id(
        event.original_start.as_deref()?,
        mapped.all_day,
        mapped.zone.as_deref(),
    )?;
    if event.kind == EventType::Occurrence && !event.is_cancelled {
        return Some((rid, None));
    }
    let (mut item, _) = item(event)?;
    item.key = ItemKey {
        uid: mapped.item.key.uid.clone(),
        recurrence_id: Some(rid.clone()),
    };
    item.kind = ItemKind::Exception;
    item.event.details.series_id = mapped.item.key.uid.clone();
    Some((rid, Some(item)))
}

/// One delta page as items.
#[derive(Debug)]
struct Read {
    objects: Vec<ObjectInfo>,
    items: Vec<CalendarItem>,
    removed: Vec<ItemKey>,
    skipped: usize,
    #[cfg(test)]
    more: bool,
}

/// One delta page as Graph sent it: what it said last of each id, in order.
#[derive(Debug)]
struct Raw {
    said: Vec<(String, Said)>,
    skipped: usize,
    link: Url,
    more: bool,
}

impl Raw {
    fn has_removed(&self) -> bool {
        self.said
            .iter()
            .any(|(_, said)| matches!(said, Said::Removed))
    }
}

/// What a page said last of one id.
#[derive(Debug)]
enum Said {
    Live(Box<Event>),
    Removed,
}

/// A page without series: its items as they read.
#[cfg(test)]
fn read_page(body: &Value) -> Result<Read> {
    Ok(assemble(parse_page(body)?, &mut Memo::default(), &[]))
}

/// A page body as Graph sent it: untrusted, so nothing in it panics. A page with no link or two,
/// a link off Graph's root, or no `value` list is an error; one event that does not read is
/// skipped.
fn parse_page(body: &Value) -> Result<Raw> {
    let next = body.get("@odata.nextLink").and_then(Value::as_str);
    let delta = body.get("@odata.deltaLink").and_then(Value::as_str);
    let (link, more) = match (next, delta) {
        (Some(link), None) => (link, true),
        (None, Some(link)) => (link, false),
        _ => return Err(error::unreadable()),
    };
    let link = api::delta_link(link).ok_or_else(error::foreign_link)?;
    let entries = body
        .get("value")
        .and_then(Value::as_array)
        .ok_or_else(error::unreadable)?;
    let mut said: Vec<(String, Said)> = Vec::new();
    let mut skipped = 0;
    for entry in entries {
        let id = entry
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty());
        let what = match (id, entry.get("@removed")) {
            (Some(id), Some(_)) => Some((id.to_owned(), Said::Removed)),
            (_, Some(_)) => None,
            (_, None) => serde_json::from_value::<Event>(entry.clone())
                .ok()
                .filter(|event| !event.id.is_empty())
                .map(|event| (event.id.clone(), Said::Live(Box::new(event)))),
        };
        let Some((id, what)) = what else {
            skipped += 1;
            continue;
        };
        said.retain(|(seen, _)| *seen != id);
        said.push((id, what));
    }
    Ok(Raw {
        said,
        skipped,
        link,
        more,
    })
}

/// Resolves `fetched` masters against `memo` without mutating `memo`: a second event with the
/// key of another (a create Graph made twice, including within the same `fetched` batch) keeps its
/// own id.
fn resolve_fetched(memo: &Memo, fetched: &[(String, Master)]) -> Vec<(String, Master)> {
    let mut own = Vec::with_capacity(fetched.len());
    let mut claimed: HashMap<String, String> = HashMap::new();
    for (series, master) in fetched {
        let master = match master {
            Master::Mapped(mapped) => {
                let uid = &mapped.item.key.uid;
                let taken = memo.taken(uid, series)
                    || (uid != series && claimed.get(uid).is_some_and(|other| other != series));
                if taken {
                    let mut copy = Mapped::clone(mapped);
                    copy.item.key.uid.clone_from(series);
                    copy.object.uid.clone_from(series);
                    Master::Mapped(Arc::new(copy))
                } else {
                    if uid != series {
                        claimed.insert(uid.clone(), series.clone());
                    }
                    Master::Mapped(Arc::clone(mapped))
                }
            }
            _ => master.clone(),
        };
        own.push((series.clone(), master));
    }
    own
}

/// Checks for cross-page/cross-slice conflicts that cannot be repaired inside a staged page set
/// (without mutating `memo`):
/// - A live occurrence for a series already removed via `Master::Gone` earlier in this page set.
/// - In a `Delta` round, a live plain `Occurrence` (which emits no `CalendarItem` to cancel a
///   staged removal) conflicting with an earlier member removal for the same `(series_uid, rid)`,
///   or a `@removed` member conflicting with any live member (plain `Occurrence` or `Exception`)
///   from an earlier slice, earlier on the same page, or under a different Graph id.
fn check_page_conflicts(
    raw: &Raw,
    memo: &Memo,
    fetched: &[(String, Master)],
    coverage: Coverage,
    current_slice: Span,
) -> Result<()> {
    let own = resolve_fetched(memo, fetched);
    let master_for = |series: &str| {
        own.iter()
            .find(|(s, _)| s == series)
            .map(|(_, m)| m)
            .or_else(|| memo.masters.get(series))
    };
    let mut page_live_series = HashSet::new();
    for (_, said) in &raw.said {
        if let Said::Live(event) = said
            && let Some(series) = member_of(event)
        {
            if memo.removed_masters.contains(series) {
                return Err(Error::CursorExpired(
                    "the calendar sync needs a fresh window snapshot".into(),
                ));
            }
            page_live_series.insert(series);
        }
    }
    if coverage != Coverage::Delta {
        return Ok(());
    }
    let will_remove_series = |graph_series: &str| {
        memo.series_removed.contains(graph_series)
            || own.iter().any(|(s, m)| {
                s == graph_series
                    && match m {
                        Master::Unknown => true,
                        Master::Gone => !page_live_series.contains(graph_series),
                        _ => false,
                    }
            })
    };
    let same_slice = memo.delta_slice == Some(current_slice);
    let in_curr_slice_live = |id: &str| same_slice && memo.delta_slice_live.contains(id);
    let mut page_removed: HashSet<(String, String)> = HashSet::new();
    let mut page_cancelled_removals: HashSet<(String, String)> = HashSet::new();
    let mut page_live_members: HashMap<(String, String), String> = HashMap::new();
    for (id, said) in &raw.said {
        match said {
            Said::Removed => {
                if let Some((series, rid)) = memo.members.get(id) {
                    let graph_series = memo.id_of(series).unwrap_or_else(|| series.clone());
                    if !will_remove_series(&graph_series) {
                        let key = (series.clone(), rid.clone());
                        if page_live_members.contains_key(&key) {
                            return Err(Error::CursorExpired(
                                "the calendar sync needs a fresh window snapshot".into(),
                            ));
                        }
                        if memo.member_ids.get(&key).is_some_and(|cur| cur != id) {
                            return Err(Error::CursorExpired(
                                "the calendar sync needs a fresh window snapshot".into(),
                            ));
                        }
                        if let Some(live_id) = memo.delta_live_members.get(&key)
                            && (live_id != id || !in_curr_slice_live(id))
                        {
                            return Err(Error::CursorExpired(
                                "the calendar sync needs a fresh window snapshot".into(),
                            ));
                        }
                        page_cancelled_removals.remove(&key);
                        page_removed.insert(key);
                    }
                }
            }
            Said::Live(event) => {
                if let Some(series) = member_of(event)
                    && let Some(Master::Mapped(mapped)) = master_for(series)
                    && let Some((rid, opt_item)) = member((**event).clone(), mapped)
                {
                    let key = (mapped.item.key.uid.clone(), rid);
                    if opt_item.is_none() {
                        if page_removed.contains(&key)
                            || (memo.removed_member_keys.contains(&key)
                                && !page_cancelled_removals.contains(&key))
                        {
                            return Err(Error::CursorExpired(
                                "the calendar sync needs a fresh window snapshot".into(),
                            ));
                        }
                        page_live_members.insert(key, id.clone());
                    } else {
                        page_removed.remove(&key);
                        page_cancelled_removals.insert(key.clone());
                        page_live_members.insert(key, id.clone());
                    }
                }
            }
        }
    }
    Ok(())
}

/// The items of a page, with the masters read for it (`fetched`, kept in the memo for the
/// rest of the page set): a converted series as its master and its exceptions, any other event
/// as the delta read gives it.
#[cfg(test)]
fn assemble(raw: Raw, memo: &mut Memo, fetched: &[(String, Master)]) -> Read {
    assemble_page(raw, memo, fetched, Coverage::Delta)
}

fn assemble_page(
    raw: Raw,
    memo: &mut Memo,
    fetched: &[(String, Master)],
    coverage: Coverage,
) -> Read {
    let own = resolve_fetched(memo, fetched);
    for (series, master) in &own {
        if let Master::Mapped(mapped) = master {
            memo.alias(series, &mapped.item.key.uid);
        }
    }
    let fetched = own.as_slice();
    for (series, master) in fetched {
        memo.masters.insert(series.clone(), master.clone());
    }
    let mut page = Read {
        objects: Vec::new(),
        items: Vec::new(),
        removed: Vec::new(),
        skipped: raw.skipped,
        #[cfg(test)]
        more: raw.more,
    };
    let series_key = |uid: &str| ItemKey {
        uid: uid.into(),
        recurrence_id: None,
    };
    for (series, master) in fetched {
        if let Master::Mapped(mapped) = master {
            memo.converted(series);
            page.items.push(mapped.item.clone());
            page.objects.push(mapped.object.clone());
        }
    }
    // Series with a live instance in this page.
    let mut live = HashSet::new();
    for (id, said) in raw.said {
        let event = match said {
            Said::Removed => {
                if let Some((series, rid)) = memo.members.remove(&id) {
                    if coverage == Coverage::Delta {
                        memo.round_removed_any = true;
                    }
                    let member_key = (series.clone(), rid.clone());
                    if memo
                        .member_ids
                        .get(&member_key)
                        .is_some_and(|cur| cur == &id)
                    {
                        memo.member_ids.remove(&member_key);
                    }
                    let graph_series = memo.id_of(&series).unwrap_or_else(|| series.clone());
                    if !memo.series_removed.contains(&graph_series) {
                        if coverage == Coverage::Delta {
                            memo.delta_live_members.remove(&member_key);
                            memo.remember_removed_member(member_key);
                        }
                        page.removed.push(ItemKey {
                            uid: series,
                            recurrence_id: Some(rid),
                        });
                    }
                }
                let key = memo.key_of(&id);
                if key != id {
                    page.removed.push(series_key(&key));
                }
                page.removed.push(series_key(&id));
                continue;
            }
            Said::Live(event) => *event,
        };
        let series = member_of(&event).map(str::to_owned);
        let master = series.as_ref().and_then(|s| memo.masters.get(s)).cloned();
        match (series, master) {
            (Some(series), Some(Master::Mapped(mapped))) => {
                live.insert(series.clone());
                match member(event, &mapped) {
                    Some((rid, item)) => {
                        let member_key = (mapped.item.key.uid.clone(), rid.clone());
                        if item.is_some() {
                            memo.removed_member_keys.remove(&member_key);
                        }
                        if coverage == Coverage::Delta {
                            memo.delta_live_members.insert(member_key, id.clone());
                        }
                        memo.remember(id, mapped.item.key.uid.clone(), rid);
                        if let Some(item) = item {
                            // A live exception supersedes any earlier removal of the same
                            // `(series, rid)` on this page (the store applies `removed` after
                            // `items`).
                            page.removed.retain(|removed| *removed != item.key);
                            page.items.push(item);
                        }
                    }
                    None => page.skipped += 1,
                }
            }
            (Some(series), Some(Master::Gone | Master::Refused)) => {
                memo.not_converted(series.clone());
                live.insert(series);
                page.skipped += 1;
            }
            (series, _) => match item(event) {
                Some((mut item, mut object)) => {
                    if memo.taken(&item.key.uid, &object.handle) {
                        item.key.uid.clone_from(&object.handle);
                        object.uid.clone_from(&object.handle);
                    }
                    if let Some(series) = series {
                        memo.not_converted(series);
                    }
                    memo.alias(&object.handle, &item.key.uid);
                    page.items.push(item);
                    page.objects.push(object);
                }
                None => page.skipped += 1,
            },
        }
    }
    for (series, master) in fetched {
        let leaves = match master {
            Master::Unknown => true,
            Master::Gone => !live.contains(series),
            _ => false,
        };
        if leaves {
            memo.series_removed.insert(series.clone());
            if matches!(master, Master::Gone) {
                memo.removed_masters.insert(series.clone());
            }
            // The series key takes its rows; a removed occurrence would stay as a marker.
            let key = memo.key_of(series);
            memo.removed_member_keys.retain(|(uid, _)| uid != &key);
            memo.delta_live_members.retain(|(uid, _), _| uid != &key);
            memo.member_ids.retain(|(uid, _), _| uid != &key);
            page.removed
                .retain(|k| k.uid != key || k.recurrence_id.is_none());
            page.removed.push(series_key(&key));
        }
    }
    page
}

/// The item and object of one Graph instance; `None` when it does not read (no id, no times,
/// an end before its start, a series master, an unknown type).
pub(crate) fn item(event: Event) -> Option<(CalendarItem, ObjectInfo)> {
    match event.kind {
        EventType::SingleInstance => keyed(build(event, ItemKind::Single, Occurrence::Single)),
        EventType::Occurrence | EventType::Exception => {
            build(event, ItemKind::ServerInstance, Occurrence::Instance)
                .map(|(item, object, _)| (item, object))
        }
        EventType::SeriesMaster | EventType::Unknown => None,
    }
}

/// The prefix of the `transactionId` of an event Hyperbox made: `hb1.<request>.<uid>`.
pub(crate) const TRANSACTION: &str = "hb1.";

/// The client id an event that Hyperbox made carries in its `transactionId`. Any other app can
/// set a `transactionId`: only Hyperbox's exact form, with two client ids, names a key, so a
/// forged one can never take the key of another event.
pub(crate) fn own_uid(transaction: Option<&str>) -> Option<&str> {
    let (request, uid) = transaction?.strip_prefix(TRANSACTION)?.split_once('.')?;
    (put::client_id(request) && put::client_id(uid)).then_some(uid)
}

/// A single event or a series master that Hyperbox made, keyed by its client id.
fn keyed(
    built: Option<(CalendarItem, ObjectInfo, Option<String>)>,
) -> Option<(CalendarItem, ObjectInfo)> {
    let (mut item, mut object, own) = built?;
    if let Some(uid) = own {
        item.key.uid.clone_from(&uid);
        object.uid = uid;
    }
    Some((item, object))
}

/// The item of `event` as `kind`, keyed by its own id, its object, and the client id it
/// carries when Hyperbox made it.
fn build(
    event: Event,
    kind: ItemKind,
    occurrence: Occurrence,
) -> Option<(CalendarItem, ObjectInfo, Option<String>)> {
    if event.id.is_empty() {
        return None;
    }
    let own = own_uid(event.transaction_id.as_deref()).map(str::to_owned);
    let when = when(&event)?;
    let revision = event.etag.clone().or_else(|| event.change_key.clone());
    let (role, response) = if event.is_organizer {
        (Role::Organizer, None)
    } else {
        let answer = event
            .response_status
            .as_ref()
            .and_then(|s| s.response.as_deref());
        (Role::Guest, Some(rsvp(answer)))
    };
    let title = match event.subject.as_deref().map(str::trim) {
        Some(subject) if !subject.is_empty() => subject.to_owned(),
        _ if event.sensitivity.as_deref() == Some("private") => "Busy".into(),
        _ => "(No title)".into(),
    };
    let details = Details {
        occurrence,
        series_id: event.series_master_id.clone().unwrap_or_default(),
        original_start_ms: event
            .original_start
            .as_deref()
            .and_then(|at| at.parse::<Timestamp>().ok())
            .map(Timestamp::as_millisecond),
        own_guest_copy: false,
        web_url: event
            .web_link
            .as_deref()
            .and_then(|link| https(link, Some(&WEB_HOSTS)))
            .unwrap_or_default(),
        etag: revision.clone().unwrap_or_default(),
        conference: event
            .online_meeting
            .as_ref()
            .and_then(|m| m.join_url.as_deref())
            .and_then(|url| https(url, None))
            .map(|url| ConferenceState {
                kind: if event
                    .online_meeting_provider
                    .as_deref()
                    .is_some_and(|p| p.eq_ignore_ascii_case("teamsForBusiness"))
                {
                    ConferenceKind::Teams
                } else {
                    ConferenceKind::Other
                },
                state: RoomState::Ready(url),
            }),
        location: event
            .location
            .as_ref()
            .map(|l| l.display_name.clone())
            .unwrap_or_default(),
        notes: event
            .body
            .as_ref()
            .filter(|b| b.content_type.eq_ignore_ascii_case("text"))
            .map(|b| b.content.trim().to_owned())
            .unwrap_or_default(),
        role,
        response,
        cancelled: event.is_cancelled,
        pending: false,
        guests: guests(&event),
    };
    let object = ObjectInfo {
        uid: event.id.clone(),
        revision,
        handle: event.id.clone(),
        raw: None,
    };
    let item = CalendarItem {
        key: ItemKey {
            uid: event.id.clone(),
            recurrence_id: None,
        },
        kind,
        instance: Some(event.id),
        event: Values {
            title,
            when,
            details,
        },
    };
    Some((item, object, own))
}

/// The event's time. Graph sends UTC (`outlook.timezone="UTC"`); an all-day event keeps its
/// dates. The zone is the organizer's (`originalStartTimeZone`, a Windows name) as IANA, else
/// UTC.
fn when(event: &Event) -> Option<When> {
    let (start, end) = (event.start.as_ref()?, event.end.as_ref()?);
    if event.is_all_day {
        let date = |at: &str| at.get(..10)?.parse::<Date>().ok();
        let (start, end) = (date(&start.date_time)?, date(&end.date_time)?);
        return (start < end).then(|| When::AllDay {
            start: start.to_string(),
            end: end.to_string(),
        });
    }
    let (start, end) = (start.utc()?, end.utc()?);
    if end < start {
        return None;
    }
    let start = start.as_millisecond();
    let timezone = event
        .original_start_time_zone
        .as_deref()
        .and_then(|name| hyperbox_ical::tz::to_iana(name, None))
        .unwrap_or_else(|| "UTC".into());
    Some(When::Timed {
        start,
        // An event of no length needs a nonempty interval in the overlap index.
        end: end.as_millisecond().max(start + 1),
        timezone,
    })
}

/// Graph's `responseType`.
fn rsvp(response: Option<&str>) -> Rsvp {
    match response {
        Some("accepted") => Rsvp::Yes,
        Some("tentativelyAccepted") => Rsvp::Maybe,
        Some("declined") => Rsvp::No,
        _ => Rsvp::Unanswered,
    }
}

/// The organizer first, then the attendees, when the event has attendees. The account's own
/// entry is marked later (`Graph::mark_self`).
fn guests(event: &Event) -> Vec<Guest> {
    if event.attendees.is_empty() {
        return Vec::new();
    }
    let guest = |name: &str, email: &str, status| Guest {
        email: email.into(),
        name: if name.trim().is_empty() { email } else { name }.into(),
        status,
        is_self: false,
    };
    let organizer = event
        .organizer
        .as_ref()
        .map(|o| &o.email_address)
        .filter(|o| !o.address.is_empty())
        .filter(|o| {
            !event
                .attendees
                .iter()
                .any(|a| a.email_address.address.eq_ignore_ascii_case(&o.address))
        })
        .map(|o| guest(&o.name, &o.address, GuestStatus::Organizer));
    let attendees = event.attendees.iter().map(|a| {
        let response = a.status.as_ref().and_then(|s| s.response.as_deref());
        let status = if response == Some("organizer") {
            GuestStatus::Organizer
        } else {
            rsvp(response).into()
        };
        guest(&a.email_address.name, &a.email_address.address, status)
    });
    organizer.into_iter().chain(attendees).collect()
}

/// `link` when it is HTTPS without a user or a port, on one of `hosts` when given: a link the
/// person opens from an event.
fn https(link: &str, hosts: Option<&[&str]>) -> Option<String> {
    let url = Url::parse(link).ok()?;
    let host = url.host_str()?;
    let ok = url.scheme() == "https"
        && url.username().is_empty()
        && url.password().is_none()
        && url.port().is_none()
        && hosts.is_none_or(|hosts| hosts.iter().any(|h| host.eq_ignore_ascii_case(h)));
    ok.then(|| url.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const NEXT: &str = "https://graph.microsoft.com/v1.0/me/calendarView/delta?$skiptoken=s1";
    const DELTA: &str = "https://graph.microsoft.com/v1.0/me/calendarView/delta?$deltatoken=d1";

    fn event(id: &str) -> Value {
        json!({
            "id": id, "@odata.etag": "W/\"ck1\"", "type": "singleInstance", "subject": "Planning",
            "start": { "dateTime": "2026-11-20T09:00:00.0000000", "timeZone": "UTC" },
            "end": { "dateTime": "2026-11-20T10:00:00.0000000", "timeZone": "UTC" },
            "originalStartTimeZone": "W. Europe Standard Time", "isOrganizer": true,
            "body": { "contentType": "text", "content": "Agenda" },
            "webLink": "https://outlook.office365.com/owa/?itemid=x"
        })
    }

    fn window() -> Span {
        Span {
            start: "2025-11-18T00:00:00Z".parse().unwrap(),
            end: "2028-11-18T00:00:00Z".parse().unwrap(),
        }
    }

    #[test]
    fn a_cursor_keeps_its_window_and_step_and_refuses_a_link_off_graph() {
        let at = Position {
            window: window(),
            series: true,
            slices: Slices::Single {
                step: Step::Window,
                link: Url::parse(NEXT).unwrap(),
            },
        };
        let cursor = at.encode();
        assert_eq!(Position::decode(&cursor), Some(at));
        let moved = CalendarCursor(cursor.0.replace("graph.microsoft.com", "graph.example.com"));
        assert_eq!(Position::decode(&moved), None);
        let mail = CalendarCursor(cursor.0.replace("/me/calendarView/delta", "/me/messages"));
        assert_eq!(Position::decode(&mail), None);
        assert!(cursor.0.starts_with("graph3 ") && cursor.0.contains(" window 1 "));
        // A `graph2` cursor (no series mark) starts a snapshot.
        let old = CalendarCursor(cursor.0.replace("graph3", "graph2").replace(" 1 ", " "));
        assert_eq!(Position::decode(&old), None);
        let bad_mark = CalendarCursor(cursor.0.replace(" window 1 ", " window 2 "));
        assert_eq!(Position::decode(&bad_mark), None);
        let bad_step = CalendarCursor(cursor.0.replace(" window ", " later "));
        assert_eq!(Position::decode(&bad_step), None);
        assert_eq!(
            Position::decode(&CalendarCursor(format!("{} x", cursor.0))),
            None
        );
    }

    const DELTA2: &str = "https://graph.microsoft.com/v1.0/me/calendarView/delta?$deltatoken=d2";

    #[test]
    fn a_multi_slice_cursor_round_trips_and_rejects_foreign_or_gapped_slices() {
        let whole = window();
        let (left, right) = whole.split().unwrap();
        let at = Position {
            window: whole,
            series: true,
            slices: Slices::Multi {
                step: Step::Done,
                done: vec![
                    (left, Url::parse(DELTA).unwrap()),
                    (right, Url::parse(DELTA2).unwrap()),
                ],
                current: None,
                rest: RestSlices::None,
            },
        };
        let cursor = at.encode();
        assert!(cursor.0.starts_with("graph4 "), "{}", cursor.0);
        assert_eq!(Position::decode(&cursor), Some(at.clone()));

        let foreign = CalendarCursor(cursor.0.replace("graph.microsoft.com", "graph.example.com"));
        assert_eq!(Position::decode(&foreign), None);

        // Duplicate slice links are rejected.
        let duplicate = Position {
            window: whole,
            series: true,
            slices: Slices::Multi {
                step: Step::Done,
                done: vec![
                    (left, Url::parse(DELTA).unwrap()),
                    (right, Url::parse(DELTA).unwrap()),
                ],
                current: None,
                rest: RestSlices::None,
            },
        }
        .encode();
        assert_eq!(Position::decode(&duplicate), None);

        // Un-tokenized slice links must match their declared bounds.
        let ok_untokenized = Url::parse(&format!(
            "https://graph.microsoft.com/v1.0/me/calendarView/delta?startDateTime={}&endDateTime={}",
            right.start, right.end
        ))
        .unwrap();
        let step_window = Position {
            window: whole,
            series: false,
            slices: Slices::Multi {
                step: Step::Window,
                done: vec![(left, Url::parse(DELTA).unwrap())],
                current: Some((right, ok_untokenized)),
                rest: RestSlices::Window(Vec::new()),
            },
        };
        assert_eq!(Position::decode(&step_window.encode()), Some(step_window));
        let wrong_bounds = Url::parse(&format!(
            "https://graph.microsoft.com/v1.0/me/calendarView/delta?startDateTime={}&endDateTime={}",
            left.start, left.end
        ))
        .unwrap();
        let bad_window = Position {
            window: whole,
            series: false,
            slices: Slices::Multi {
                step: Step::Window,
                done: vec![(left, Url::parse(DELTA).unwrap())],
                current: Some((right, wrong_bounds)),
                rest: RestSlices::Window(Vec::new()),
            },
        }
        .encode();
        assert_eq!(Position::decode(&bad_window), None);

        // Single-window `graph3` decode stays unchanged (accepts links over MAX_LINK_BYTES).
        let long_prefix = "https://graph.microsoft.com/v1.0/me/calendarView/delta?$deltatoken=";
        let long_link =
            Url::parse(&format!("{long_prefix}{}", "x".repeat(MAX_LINK_BYTES + 10))).unwrap();
        let single_long = Position {
            window: whole,
            series: true,
            slices: Slices::Single {
                step: Step::Done,
                link: long_link,
            },
        };
        assert_eq!(Position::decode(&single_long.encode()), Some(single_long));

        // Valid JSON cursor padded with whitespace passes at MAX_CURSOR_BYTES and fails at +1.
        let base_json = cursor.0.strip_prefix("graph4 ").unwrap();
        let pad_exact = MAX_CURSOR_BYTES - cursor.0.len();
        let at_limit = CalendarCursor(format!("graph4 {}{base_json}", " ".repeat(pad_exact)));
        assert_eq!(at_limit.0.len(), MAX_CURSOR_BYTES);
        assert_eq!(Position::decode(&at_limit), Some(at.clone()));
        let over_limit = CalendarCursor(format!("graph4 {}{base_json}", " ".repeat(pad_exact + 1)));
        assert_eq!(over_limit.0.len(), MAX_CURSOR_BYTES + 1);
        assert_eq!(Position::decode(&over_limit), None);

        // Multi-slice link passes at MAX_LINK_BYTES and fails at +1.
        let exact_link = Url::parse(&format!(
            "{long_prefix}{}",
            "y".repeat(MAX_LINK_BYTES - long_prefix.len())
        ))
        .unwrap();
        assert_eq!(exact_link.as_str().len(), MAX_LINK_BYTES);
        let at_link_limit = Position {
            window: whole,
            series: true,
            slices: Slices::Multi {
                step: Step::Done,
                done: vec![(left, exact_link), (right, Url::parse(DELTA2).unwrap())],
                current: None,
                rest: RestSlices::None,
            },
        };
        assert_eq!(
            Position::decode(&at_link_limit.encode()),
            Some(at_link_limit)
        );
        let over_link = Url::parse(&format!(
            "{long_prefix}{}",
            "y".repeat(MAX_LINK_BYTES - long_prefix.len() + 1)
        ))
        .unwrap();
        assert_eq!(over_link.as_str().len(), MAX_LINK_BYTES + 1);
        let over_link_pos = Position {
            window: whole,
            series: true,
            slices: Slices::Multi {
                step: Step::Done,
                done: vec![(left, over_link), (right, Url::parse(DELTA2).unwrap())],
                current: None,
                rest: RestSlices::None,
            },
        };
        assert_eq!(Position::decode(&over_link_pos.encode()), None);

        let gap = Position {
            window: whole,
            series: false,
            slices: Slices::Multi {
                step: Step::Done,
                done: vec![
                    (left, Url::parse(DELTA).unwrap()),
                    (
                        Span {
                            start: Timestamp::from_second(right.start.as_second() + 60).unwrap(),
                            end: right.end,
                        },
                        Url::parse(DELTA2).unwrap(),
                    ),
                ],
                current: None,
                rest: RestSlices::None,
            },
        }
        .encode();
        assert_eq!(Position::decode(&gap), None);

        let single = Position {
            window: whole,
            series: false,
            slices: Slices::Multi {
                step: Step::Done,
                done: vec![(whole, Url::parse(DELTA).unwrap())],
                current: None,
                rest: RestSlices::None,
            },
        }
        .encode();
        assert_eq!(Position::decode(&single), None);

        // A 1-hour span cannot split below MIN_SLICE_SECS.
        let tiny = Span {
            start: "2026-11-20T09:00:00Z".parse().unwrap(),
            end: "2026-11-20T10:00:00Z".parse().unwrap(),
        };
        assert_eq!(tiny.split(), None);
    }

    #[test]
    fn an_event_is_a_single_item_keyed_by_its_id_with_its_zone_as_iana() {
        let page =
            read_page(&json!({ "value": [event("e1")], "@odata.deltaLink": DELTA })).unwrap();
        assert!(!page.more);
        assert_eq!(page.skipped, 0);
        let item = &page.items[0];
        assert_eq!(item.key.uid, "e1");
        assert_eq!(item.key.recurrence_id, None);
        assert_eq!(item.kind, ItemKind::Single);
        assert_eq!(item.instance.as_deref(), Some("e1"));
        let start: Timestamp = "2026-11-20T09:00:00Z".parse().unwrap();
        assert_eq!(
            item.event.when,
            When::Timed {
                start: start.as_millisecond(),
                end: start.as_millisecond() + 3_600_000,
                timezone: "Europe/Berlin".into(),
            }
        );
        assert_eq!(item.event.details.etag, "W/\"ck1\"");
        assert_eq!(item.event.details.notes, "Agenda");
        assert_eq!(item.event.details.role, Role::Organizer);
        assert_eq!(page.objects[0].revision.as_deref(), Some("W/\"ck1\""));
    }

    /// An event that Hyperbox made is keyed by the client id in its `transactionId`, and a
    /// removal of its Graph id names that key too; any other event keeps its own id.
    #[test]
    fn an_event_hyperbox_made_is_keyed_by_its_client_id() {
        const UID: &str = "6f1c2b9a-5d1e-4c3b-9a7f-2e8d4c1b0a9e";
        let mut made = event("AAMk1");
        made["transactionId"] = format!("hb1.00000000-0000-4000-8000-0000000000e1.{UID}").into();
        let mut other = event("AAMk2");
        other["transactionId"] = "someone-elses-id".into();
        let mut memo = Memo::default();
        let page = assemble(
            parse_page(&json!({ "value": [made, other], "@odata.deltaLink": DELTA })).unwrap(),
            &mut memo,
            &[],
        );
        let keys: Vec<(&str, Option<&str>)> = page
            .items
            .iter()
            .map(|i| (i.key.uid.as_str(), i.instance.as_deref()))
            .collect();
        assert_eq!(keys, [(UID, Some("AAMk1")), ("AAMk2", Some("AAMk2"))]);
        assert_eq!(page.objects[0].uid, UID);
        assert_eq!(page.objects[0].handle, "AAMk1");
        assert_eq!(memo.id_of(UID).as_deref(), Some("AAMk1"));
        let removed = assemble(
            parse_page(&json!({
                "value": [{ "id": "AAMk1", "@removed": { "reason": "deleted" } }],
                "@odata.deltaLink": DELTA
            }))
            .unwrap(),
            &mut memo,
            &[],
        );
        assert!(removed.removed.contains(&ItemKey {
            uid: UID.into(),
            recurrence_id: None
        }));
    }

    /// Any app can set a `transactionId`: one in Hyperbox's form that does not hold two client
    /// ids (here another event's Graph id) keys nothing, and its removal removes only itself.
    #[test]
    fn a_forged_transaction_id_never_takes_another_events_key() {
        let mut forged = event("AAMkOther");
        forged["transactionId"] = "hb1.x.AAMkReal".into();
        let mut odd_request = event("AAMkThird");
        odd_request["transactionId"] = "hb1.req.6f1c2b9a-5d1e-4c3b-9a7f-2e8d4c1b0a9e".into();
        let mut memo = Memo::default();
        let page = assembled(
            json!({ "value": [event("AAMkReal"), forged, odd_request], "@odata.deltaLink": DELTA }),
            &mut memo,
            &[],
        );
        let keys: Vec<&str> = page.items.iter().map(|i| i.key.uid.as_str()).collect();
        assert_eq!(keys, ["AAMkReal", "AAMkOther", "AAMkThird"]);
        let removed = assembled(
            json!({
                "value": [{ "id": "AAMkOther", "@removed": { "reason": "deleted" } }],
                "@odata.deltaLink": DELTA
            }),
            &mut memo,
            &[],
        );
        assert_eq!(
            removed.removed,
            [ItemKey {
                uid: "AAMkOther".into(),
                recurrence_id: None
            }]
        );
    }

    /// Two events with one Hyperbox `transactionId` (a create Graph made twice): the first
    /// keeps the client id, the other is keyed by its Graph id, so both show; also when the
    /// other comes in a later page.
    #[test]
    fn two_events_with_one_transaction_id_both_show() {
        const UID: &str = "6f1c2b9a-5d1e-4c3b-9a7f-2e8d4c1b0a9e";
        let made = |id: &str| {
            let mut made = event(id);
            made["transactionId"] =
                format!("hb1.00000000-0000-4000-8000-0000000000e1.{UID}").into();
            made
        };
        let mut memo = Memo::default();
        let page = assembled(
            json!({ "value": [made("AAMk1"), made("AAMk2")], "@odata.deltaLink": DELTA }),
            &mut memo,
            &[],
        );
        let keys: Vec<(&str, &str)> = (page.items.iter().zip(&page.objects))
            .map(|(i, o)| (i.key.uid.as_str(), o.uid.as_str()))
            .collect();
        assert_eq!(keys, [(UID, UID), ("AAMk2", "AAMk2")]);
        assert_eq!(memo.id_of(UID).as_deref(), Some("AAMk1"));
        let later = assembled(
            json!({ "value": [made("AAMk3"), made("AAMk1")], "@odata.deltaLink": DELTA }),
            &mut memo,
            &[],
        );
        let keys: Vec<&str> = later.items.iter().map(|i| i.key.uid.as_str()).collect();
        assert_eq!(keys, ["AAMk3", UID]);
        assert_eq!(memo.id_of(UID).as_deref(), Some("AAMk1"));
    }

    /// R2-3: two `Master::Mapped` series carrying the same Hyperbox `transactionId` in one
    /// `fetched` batch must not overwrite each other — the first claims the client UID, the second
    /// keeps its own Graph series id.
    #[test]
    fn two_fetched_masters_with_one_transaction_id_both_keep_distinct_keys() {
        const UID: &str = "6f1c2b9a-5d1e-4c3b-9a7f-2e8d4c1b0a9e";
        let tx = format!("hb1.00000000-0000-4000-8000-0000000000e1.{UID}");
        let mut m1 = weekly_master("s1");
        m1["transactionId"] = tx.clone().into();
        let mut m2 = weekly_master("s2");
        m2["transactionId"] = tx.into();
        let batch = vec![
            ("s1".to_owned(), master(serde_json::from_value(m1).unwrap())),
            ("s2".to_owned(), master(serde_json::from_value(m2).unwrap())),
        ];
        let mut occ2 = member("s2-o0", "occurrence", "2026-11-20T09:00:00Z");
        occ2["seriesMasterId"] = "s2".into();
        let body = json!({
            "value": [
                member("s1-o0", "occurrence", "2026-11-20T09:00:00Z"),
                occ2,
            ],
            "@odata.deltaLink": DELTA
        });
        let mut memo = Memo::default();
        let page = assembled(body, &mut memo, &batch);
        let keys: Vec<(&str, &str)> = page
            .items
            .iter()
            .zip(&page.objects)
            .map(|(i, o)| (i.key.uid.as_str(), o.uid.as_str()))
            .collect();
        assert_eq!(keys, [(UID, UID), ("s2", "s2")]);
        assert_eq!(memo.id_of(UID).as_deref(), Some("s1"));
        assert_eq!(memo.key_of("s1"), UID);
        assert_eq!(memo.key_of("s2"), "s2");
        assert_eq!(
            memo.members.get("s1-o0").map(|(s, _)| s.as_str()),
            Some(UID)
        );
        assert_eq!(
            memo.members.get("s2-o0").map(|(s, _)| s.as_str()),
            Some("s2")
        );
    }

    #[test]
    fn an_occurrence_is_a_server_instance_with_its_series_and_original_start() {
        let mut occurrence = event("e1-o1");
        occurrence["type"] = "occurrence".into();
        occurrence["seriesMasterId"] = "e1".into();
        occurrence["originalStart"] = "2026-11-20T09:00:00Z".into();
        occurrence["originalStartTimeZone"] = "tzone://Microsoft/Custom".into();
        let page = read_page(&json!({ "value": [occurrence], "@odata.nextLink": NEXT })).unwrap();
        assert!(page.more);
        let item = &page.items[0];
        assert_eq!(item.kind, ItemKind::ServerInstance);
        assert_eq!(item.key.uid, "e1-o1");
        assert_eq!(item.event.details.occurrence, Occurrence::Instance);
        assert_eq!(item.event.details.series_id, "e1");
        let start: Timestamp = "2026-11-20T09:00:00Z".parse().unwrap();
        assert_eq!(
            item.event.details.original_start_ms,
            Some(start.as_millisecond())
        );
        assert!(matches!(&item.event.when, When::Timed { timezone, .. } if timezone == "UTC"));
    }

    #[test]
    fn an_all_day_event_keeps_its_dates() {
        let mut day = event("d1");
        day["isAllDay"] = true.into();
        day["start"]["dateTime"] = "2026-11-20T00:00:00.0000000".into();
        day["end"]["dateTime"] = "2026-11-21T00:00:00.0000000".into();
        let page = read_page(&json!({ "value": [day], "@odata.deltaLink": DELTA })).unwrap();
        assert_eq!(
            page.items[0].event.when,
            When::AllDay {
                start: "2026-11-20".into(),
                end: "2026-11-21".into()
            }
        );
    }

    #[test]
    fn an_event_that_does_not_read_is_skipped_and_never_removed() {
        let mut no_end = event("e2");
        no_end["end"] = Value::Null;
        let mut backwards = event("e3");
        backwards["end"]["dateTime"] = "2026-11-19T00:00:00.0000000".into();
        let mut local = event("e4");
        local["start"]["timeZone"] = "Pacific Standard Time".into();
        let mut master = event("e5");
        master["type"] = "seriesMaster".into();
        let page = read_page(&json!({
            "value": [no_end, backwards, local, master, { "@removed": {} }, 7, event("e1")],
            "@odata.deltaLink": DELTA
        }))
        .unwrap();
        assert_eq!(page.skipped, 6);
        assert!(page.removed.is_empty());
        assert_eq!(page.items.len(), 1);
    }

    #[test]
    fn removed_names_the_key_and_the_last_word_on_an_id_wins() {
        let page = read_page(&json!({
            "value": [
                event("e1"), { "id": "e1", "@removed": { "reason": "deleted" } },
                { "id": "e2", "@removed": { "reason": "deleted" } }, event("e2")
            ],
            "@odata.deltaLink": DELTA
        }))
        .unwrap();
        assert_eq!(
            page.removed,
            [ItemKey {
                uid: "e1".into(),
                recurrence_id: None
            }]
        );
        assert_eq!(page.items.len(), 1);
        assert_eq!(page.items[0].key.uid, "e2");
        assert_eq!(page.objects.len(), 1);
    }

    #[test]
    fn a_page_without_one_graph_link_is_an_error_without_a_url_in_its_text() {
        let foreign = "https://graph.microsoft.com.example.com/v1.0/me/calendarView/delta?x=1";
        for body in [
            json!({ "value": [] }),
            json!({ "value": [], "@odata.nextLink": NEXT, "@odata.deltaLink": DELTA }),
            json!({ "value": [], "@odata.nextLink": foreign }),
            json!({ "value": [], "@odata.deltaLink": "http://graph.microsoft.com/v1.0/x" }),
            json!({ "@odata.deltaLink": DELTA }),
            json!({ "value": {}, "@odata.deltaLink": DELTA }),
        ] {
            let err = read_page(&body).unwrap_err();
            assert!(matches!(err, Error::Server { .. }), "{body}: {err:?}");
            let text = err.to_string();
            assert!(
                !text.contains("http") && !text.contains("graph.microsoft"),
                "{text}"
            );
        }
    }

    #[test]
    fn only_https_outlook_pages_are_web_links() {
        let hosts = Some(&WEB_HOSTS[..]);
        assert!(https("https://outlook.office.com/calendar/item/x", hosts).is_some());
        for bad in [
            "http://outlook.office.com/x",
            "https://outlook.office.com.example.com/x",
            "https://user@outlook.office.com/x",
            "https://outlook.office.com:8443/x",
            "javascript:alert(1)",
        ] {
            assert!(https(bad, hosts).is_none(), "{bad}");
        }
    }

    /// Fuzz-style: mutated pages (any node replaced by an odd value) never panic, and whatever
    /// reads keeps the page's rules.
    #[test]
    fn untrusted_pages_never_panic() {
        let odd = [
            Value::Null,
            json!(true),
            json!(-1),
            json!(1e308),
            json!(""),
            json!("9999-99-99T99:99:99"),
            json!("-009999-01-01T00:00:00.0000000"),
            json!("\u{0}\u{202e}"),
            json!([]),
            json!({}),
            json!({ "@removed": null }),
            json!({ "dateTime": "2026-11-20", "timeZone": "UTC" }),
        ];
        let mut occurrence = event("o1");
        occurrence["type"] = "exception".into();
        occurrence["attendees"] = json!([{
            "emailAddress": { "name": "Sam", "address": "sam@example.com" },
            "status": { "response": "accepted" }
        }]);
        occurrence["onlineMeeting"] = json!({ "joinUrl": "https://teams.example.com/l/1" });
        occurrence["organizer"] = json!({ "emailAddress": { "address": "lina@example.com" } });
        let seed = json!({
            "value": [event("e1"), occurrence, { "id": "e2", "@removed": { "reason": "deleted" } }],
            "@odata.deltaLink": DELTA
        });
        let mut state: u64 = 0x9e37_79b9_7f4a_7c15;
        let mut next = move || {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (state >> 33) as usize
        };
        for _ in 0..20_000 {
            let mut page = seed.clone();
            for _ in 0..1 + next() % 4 {
                let value = odd[next() % odd.len()].clone();
                mutate(&mut page, &mut next, value);
            }
            if let Ok(read) = read_page(&page) {
                assert_eq!(read.items.len(), read.objects.len());
                assert!(read.items.len() + read.removed.len() + read.skipped <= 3);
            }
        }
    }

    fn weekly_master(id: &str) -> Value {
        let mut master = event(id);
        master["type"] = "seriesMaster".into();
        // Friday 2026-11-20 09:00 UTC is 10:00 in Berlin.
        master["recurrence"] = json!({
            "pattern": { "type": "weekly", "interval": 1, "daysOfWeek": ["friday"], "firstDayOfWeek": "monday" },
            "range": { "type": "numbered", "startDate": "2026-11-20", "numberOfOccurrences": 10, "recurrenceTimeZone": "W. Europe Standard Time" }
        });
        master["cancelledOccurrences"] = json!(["OID.s1.2026-12-04"]);
        master
    }

    fn member(id: &str, kind: &str, original: &str) -> Value {
        let mut occurrence = event(id);
        occurrence["type"] = kind.into();
        occurrence["seriesMasterId"] = "s1".into();
        occurrence["originalStart"] = original.into();
        occurrence
    }

    fn fetched(master_json: Value) -> Vec<(String, Master)> {
        let found = master(serde_json::from_value(master_json).unwrap());
        vec![("s1".to_owned(), found)]
    }

    fn assembled(body: Value, memo: &mut Memo, fetched: &[(String, Master)]) -> Read {
        assemble(parse_page(&body).unwrap(), memo, fetched)
    }

    #[test]
    fn a_converted_series_is_its_master_and_its_exceptions() {
        let mut cancelled = member("s1-o3", "occurrence", "2026-12-11T09:00:00Z");
        cancelled["isCancelled"] = true.into();
        let body = json!({
            "value": [
                member("s1-o0", "occurrence", "2026-11-20T09:00:00Z"),
                member("s1-o1", "exception", "2026-11-27T09:00:00Z"),
                cancelled,
                event("e1"),
            ],
            "@odata.deltaLink": DELTA
        });
        let mut memo = Memo::default();
        let page = assembled(body, &mut memo, &fetched(weekly_master("s1")));
        assert_eq!(page.skipped, 0);
        let keys: Vec<_> = page
            .items
            .iter()
            .map(|i| {
                (
                    i.key.uid.as_str(),
                    i.key.recurrence_id.as_deref(),
                    i.instance.as_deref(),
                )
            })
            .collect();
        assert_eq!(
            keys,
            [
                ("s1", None, Some("s1")),
                ("s1", Some("20261127T090000Z"), Some("s1-o1")),
                ("s1", Some("20261211T090000Z"), Some("s1-o3")),
                ("e1", None, Some("e1")),
            ]
        );
        let ItemKind::Master { recurrence } = &page.items[0].kind else {
            panic!("{:?}", page.items[0].kind);
        };
        assert_eq!(
            recurrence,
            &hyperbox_core::contract::calendar::Recurrence::Rule {
                rrule: vec!["FREQ=WEEKLY;BYDAY=FR;WKST=MO;COUNT=10".into()],
                rdate: vec![],
                exdate: vec!["20261204T090000Z".into()],
            }
        );
        assert_eq!(page.items[1].kind, ItemKind::Exception);
        assert!(page.items[2].event.details.cancelled);
        assert_eq!(page.items[1].event.details.series_id, "s1");
        assert_eq!(
            page.objects
                .iter()
                .map(|o| o.uid.as_str())
                .collect::<Vec<_>>(),
            ["s1", "e1"]
        );
        assert_eq!(memo.members.len(), 3);
    }

    #[test]
    fn a_removed_member_names_its_series_key_and_its_own() {
        let mut memo = Memo::default();
        memo.remember("s1-o1".into(), "s1".into(), "20261127T090000Z".into());
        let body = json!({
            "value": [{ "id": "s1-o1", "@removed": { "reason": "deleted" } }],
            "@odata.deltaLink": DELTA
        });
        let page = assembled(body, &mut memo, &[]);
        assert_eq!(
            page.removed,
            [
                ItemKey {
                    uid: "s1".into(),
                    recurrence_id: Some("20261127T090000Z".into())
                },
                ItemKey {
                    uid: "s1-o1".into(),
                    recurrence_id: None
                },
            ]
        );
        assert!(memo.members.is_empty());
    }

    #[test]
    fn a_series_that_does_not_convert_keeps_the_server_instances() {
        let mut odd = weekly_master("s1");
        odd["recurrence"]["pattern"] = json!({ "type": "absoluteMonthly", "dayOfMonth": 31 });
        let body = json!({
            "value": [member("s1-o0", "occurrence", "2026-11-20T09:00:00Z")],
            "@odata.deltaLink": DELTA
        });
        let mut memo = Memo::default();
        let page = assembled(body.clone(), &mut memo, &fetched(odd));
        assert_eq!(page.items.len(), 1);
        assert_eq!(page.items[0].kind, ItemKind::ServerInstance);
        assert_eq!(page.items[0].key.uid, "s1-o0");
        // A stored master of an older pattern leaves.
        assert_eq!(
            page.removed,
            [ItemKey {
                uid: "s1".into(),
                recurrence_id: None
            }]
        );
        assert!(memo.members.is_empty());

        // Hidden (403, or no master): the server's instances, and a stored master stays.
        let mut memo = Memo::default();
        let page = assembled(body, &mut memo, &[("s1".into(), Master::Hidden)]);
        assert_eq!(page.items[0].kind, ItemKind::ServerInstance);
        assert!(page.removed.is_empty());
    }

    #[test]
    fn a_gone_or_refused_master_never_removes_a_live_series() {
        let live = json!({
            "value": [member("s1-o0", "occurrence", "2026-11-20T09:00:00Z")],
            "@odata.deltaLink": DELTA
        });
        for failed in [Master::Gone, Master::Refused] {
            let page = assembled(live.clone(), &mut Memo::default(), &[("s1".into(), failed)]);
            assert!(page.items.is_empty() && page.removed.is_empty());
            assert_eq!(page.skipped, 1);
        }
        // Only removals of it: a 404 removes the series.
        let mut memo = Memo::default();
        memo.remember("s1-o0".into(), "s1".into(), "20261120T090000Z".into());
        let gone = json!({
            "value": [{ "id": "s1-o0", "@removed": { "reason": "deleted" } }],
            "@odata.deltaLink": DELTA
        });
        let page = assembled(gone, &mut memo, &[("s1".into(), Master::Gone)]);
        assert!(page.removed.contains(&ItemKey {
            uid: "s1".into(),
            recurrence_id: None
        }));
    }

    /// M6 regression: in a single-window delta, if page 1 gets `Master::Gone` alongside a live
    /// occurrence (`leaves == false`, series NOT removed), a later page's `@removed` occurrence
    /// must still emit its `(series, rid)` removal marker.
    #[test]
    fn gone_master_with_live_instance_keeps_later_page_occurrence_removal() {
        let mut memo = Memo::default();
        memo.remember("s1-o1".into(), "s1".into(), "20261127T090000Z".into());
        let page1 = assembled(
            json!({
                "value": [member("s1-o0", "occurrence", "2026-11-20T09:00:00Z")],
                "@odata.nextLink": NEXT
            }),
            &mut memo,
            &[("s1".into(), Master::Gone)],
        );
        assert!(page1.removed.is_empty());
        assert_eq!(page1.skipped, 1);
        assert!(!memo.series_removed.contains("s1"));

        let page2 = assembled(
            json!({
                "value": [{ "id": "s1-o1", "@removed": { "reason": "deleted" } }],
                "@odata.deltaLink": DELTA
            }),
            &mut memo,
            &[],
        );
        assert!(page2.removed.contains(&ItemKey {
            uid: "s1".into(),
            recurrence_id: Some("20261127T090000Z".into()),
        }));
    }

    /// M5: if page 1 removes a series via `Master::Gone`, a later page/slice seeing a live
    /// occurrence for that series returns `CursorExpired` so staged removals are discarded.
    #[test]
    fn live_occurrence_after_master_gone_removal_expires_cursor() {
        let whole = window();
        let (left, right) = whole.split().unwrap();
        let mut memo = Memo::default();
        memo.remember("s1-o0".into(), "s1".into(), "20261120T090000Z".into());
        let page1 = assembled(
            json!({
                "value": [{ "id": "s1-o0", "@removed": { "reason": "deleted" } }],
                "@odata.deltaLink": DELTA
            }),
            &mut memo,
            &[("s1".into(), Master::Gone)],
        );
        assert!(page1.removed.contains(&ItemKey {
            uid: "s1".into(),
            recurrence_id: None
        }));
        assert!(memo.removed_masters.contains("s1"));

        let raw2 = parse_page(&json!({
            "value": [member("s1-o1", "occurrence", "2026-11-27T09:00:00Z")],
            "@odata.deltaLink": DELTA2
        }))
        .unwrap();
        let err = check_page_conflicts(&raw2, &memo, &[], Coverage::Delta, right).unwrap_err();
        assert!(matches!(err, Error::CursorExpired(_)), "{err:?}");
        // Same check holds during a Window snapshot too.
        let err = check_page_conflicts(&raw2, &memo, &[], Coverage::Window, left).unwrap_err();
        assert!(matches!(err, Error::CursorExpired(_)), "{err:?}");
    }

    /// M2: cross-slice `@removed` followed by a live plain `Occurrence` (or a live plain
    /// `Occurrence` followed by a `@removed` under a different id) returns `CursorExpired`
    /// without mutating `Memo`, whereas same-slice same-id cancellation is allowed.
    #[test]
    fn cross_slice_removed_and_live_plain_occurrence_expires_cursor() {
        let whole = window();
        let (left, right) = whole.split().unwrap();
        let mapped = fetched(weekly_master("s1"));

        // Direction 1: Slice A emits `@removed` for (s1, rid), Slice B sees live plain Occurrence.
        let mut memo = Memo::default();
        memo.remember("s1-o1".into(), "s1".into(), "20261127T090000Z".into());
        let p1 = assembled(
            json!({
                "value": [{ "id": "s1-o1", "@removed": { "reason": "deleted" } }],
                "@odata.deltaLink": DELTA
            }),
            &mut memo,
            &mapped,
        );
        assert!(p1.removed.contains(&ItemKey {
            uid: "s1".into(),
            recurrence_id: Some("20261127T090000Z".into()),
        }));
        let raw_live = parse_page(&json!({
            "value": [member("s1-o1", "occurrence", "2026-11-27T09:00:00Z")],
            "@odata.deltaLink": DELTA2
        }))
        .unwrap();
        let err = check_page_conflicts(&raw_live, &memo, &[], Coverage::Delta, right).unwrap_err();
        assert!(matches!(err, Error::CursorExpired(_)), "{err:?}");

        // Direction 2: Slice A sees live plain Occurrence (id `s1-o1`), Slice B removes `s1-o1-old`
        // for the same (s1, rid).
        let mut memo = Memo::default();
        memo.remember("s1-o1-old".into(), "s1".into(), "20261127T090000Z".into());
        memo.delta_slice = Some(left);
        assembled(
            json!({
                "value": [member("s1-o1", "occurrence", "2026-11-27T09:00:00Z")],
                "@odata.deltaLink": DELTA
            }),
            &mut memo,
            &mapped,
        );
        memo.delta_slice_live.insert("s1-o1".into());
        let raw_rem_other = parse_page(&json!({
            "value": [{ "id": "s1-o1-old", "@removed": { "reason": "deleted" } }],
            "@odata.deltaLink": DELTA2
        }))
        .unwrap();
        let err =
            check_page_conflicts(&raw_rem_other, &memo, &[], Coverage::Delta, right).unwrap_err();
        assert!(matches!(err, Error::CursorExpired(_)), "{err:?}");

        // Same-slice, same-id: page 1 sees live plain `s1-o1`, page 2 removes `s1-o1` -> allowed.
        let raw_rem_same = parse_page(&json!({
            "value": [{ "id": "s1-o1", "@removed": { "reason": "deleted" } }],
            "@odata.deltaLink": DELTA2
        }))
        .unwrap();
        assert!(check_page_conflicts(&raw_rem_same, &memo, &[], Coverage::Delta, left).is_ok());
    }

    /// R2-2: replaced-ID live exceptions in Slice A are protected from `@removed(old_id)` in Slice
    /// B, and same-page `@removed(old_id)` + live exception ordering either retains out the stale
    /// member removal (`@removed` first) or expires the cursor (live exception first).
    #[test]
    fn cross_slice_replaced_id_live_exception_and_same_page_ordering() {
        let whole = window();
        let (left, right) = whole.split().unwrap();
        let mapped = fetched(weekly_master("s1"));

        // Slice A sees live Exception (`s1-o1-new`), Slice B removes `s1-o1-old` for same (s1, rid).
        let mut memo = Memo::default();
        memo.remember("s1-o1-old".into(), "s1".into(), "20261127T090000Z".into());
        memo.delta_slice = Some(left);
        assembled(
            json!({
                "value": [member("s1-o1-new", "exception", "2026-11-27T09:00:00Z")],
                "@odata.deltaLink": DELTA
            }),
            &mut memo,
            &mapped,
        );
        memo.delta_slice_live.insert("s1-o1-new".into());
        let raw_rem_old = parse_page(&json!({
            "value": [{ "id": "s1-o1-old", "@removed": { "reason": "deleted" } }],
            "@odata.deltaLink": DELTA2
        }))
        .unwrap();
        let err =
            check_page_conflicts(&raw_rem_old, &memo, &[], Coverage::Delta, right).unwrap_err();
        assert!(matches!(err, Error::CursorExpired(_)), "{err:?}");

        // Same-slice, same-id: live Exception `s1-o1-new` on page 1, `@removed(s1-o1-new)` on page
        // 2 -> allowed.
        let raw_rem_same = parse_page(&json!({
            "value": [{ "id": "s1-o1-new", "@removed": { "reason": "deleted" } }],
            "@odata.deltaLink": DELTA2
        }))
        .unwrap();
        assert!(check_page_conflicts(&raw_rem_same, &memo, &[], Coverage::Delta, left).is_ok());

        // Same page, `@removed(old)` BEFORE live Exception `new`: allowed, and `assemble_page`
        // strips `(s1, Some(rid))` from `page.removed` so the store keeps the live exception.
        let mut memo = Memo::default();
        memo.remember("s1-o1-old".into(), "s1".into(), "20261127T090000Z".into());
        let raw_rem_then_exc = parse_page(&json!({
            "value": [
                { "id": "s1-o1-old", "@removed": { "reason": "deleted" } },
                member("s1-o1-new", "exception", "2026-11-27T09:00:00Z"),
            ],
            "@odata.deltaLink": DELTA
        }))
        .unwrap();
        assert!(
            check_page_conflicts(&raw_rem_then_exc, &memo, &mapped, Coverage::Delta, left).is_ok()
        );
        let page = assemble(raw_rem_then_exc, &mut memo, &mapped);
        let exc_key = ItemKey {
            uid: "s1".into(),
            recurrence_id: Some("20261127T090000Z".into()),
        };
        assert!(page.items.iter().any(|i| i.key == exc_key));
        assert!(
            !page.removed.contains(&exc_key),
            "same-page live exception must strip earlier member removal"
        );

        // Same page, live Exception `new` BEFORE `@removed(old)`: returns CursorExpired.
        let mut memo = Memo::default();
        memo.remember("s1-o1-old".into(), "s1".into(), "20261127T090000Z".into());
        let raw_exc_then_rem = parse_page(&json!({
            "value": [
                member("s1-o1-new", "exception", "2026-11-27T09:00:00Z"),
                { "id": "s1-o1-old", "@removed": { "reason": "deleted" } },
            ],
            "@odata.deltaLink": DELTA
        }))
        .unwrap();
        let err = check_page_conflicts(&raw_exc_then_rem, &memo, &mapped, Coverage::Delta, left)
            .unwrap_err();
        assert!(matches!(err, Error::CursorExpired(_)), "{err:?}");
    }

    /// Persistent `Memo::member_ids` survives `clear_round()` so a delayed `@removed(old_id)`
    /// arriving in a later delta round after `new_id` already replaced `(series, rid)` still
    /// expires the cursor instead of tombstoning the live member, while cancelling `new_id`
    /// itself is allowed and clears `member_ids`.
    #[test]
    fn cross_round_replaced_id_removal_expires_cursor_and_current_id_cancels() {
        let whole = window();
        let (left, _right) = whole.split().unwrap();
        let mapped = fetched(weekly_master("s1"));
        let key = ("s1".to_owned(), "20261127T090000Z".to_owned());

        // Round 0: `s1-o1-old` lived in Slice A.
        let mut memo = Memo::default();
        memo.remember("s1-o1-old".into(), "s1".into(), "20261127T090000Z".into());
        assert_eq!(
            memo.member_ids.get(&key).map(String::as_str),
            Some("s1-o1-old")
        );

        // Round 1: Slice B receives live Exception under replacement id `s1-o1-new`, then Round 1
        // finishes and clears round-scoped conflict sets.
        assembled(
            json!({
                "value": [member("s1-o1-new", "exception", "2026-11-27T09:00:00Z")],
                "@odata.deltaLink": DELTA2
            }),
            &mut memo,
            &mapped,
        );
        memo.clear_round();
        assert!(memo.delta_live_members.is_empty());
        assert_eq!(
            memo.member_ids.get(&key).map(String::as_str),
            Some("s1-o1-new")
        );

        // Round 2: Slice A delivers delayed `@removed(s1-o1-old)` -> must expire cursor.
        let raw_old = parse_page(&json!({
            "value": [{ "id": "s1-o1-old", "@removed": { "reason": "deleted" } }],
            "@odata.deltaLink": DELTA
        }))
        .unwrap();
        let err = check_page_conflicts(&raw_old, &memo, &[], Coverage::Delta, left).unwrap_err();
        assert!(matches!(err, Error::CursorExpired(_)), "{err:?}");

        // Cancelling the current id `s1-o1-new` is allowed and removes it from `member_ids`.
        let raw_cur = parse_page(&json!({
            "value": [{ "id": "s1-o1-new", "@removed": { "reason": "deleted" } }],
            "@odata.deltaLink": DELTA
        }))
        .unwrap();
        assert!(check_page_conflicts(&raw_cur, &memo, &[], Coverage::Delta, left).is_ok());
        let removed = assemble(raw_cur, &mut memo, &[]);
        assert!(removed.removed.contains(&ItemKey {
            uid: "s1".into(),
            recurrence_id: Some("20261127T090000Z".into()),
        }));
        assert!(!memo.member_ids.contains_key(&key));

        // Whole-series `Master::Gone` leaves and `forget()` both clear `member_ids`.
        memo.remember("s1-o2".into(), "s1".into(), "20261204T090000Z".into());
        memo.remember("s1-o3".into(), "s1".into(), "20261211T090000Z".into());
        assembled(
            json!({
                "value": [{ "id": "s1-o2", "@removed": { "reason": "deleted" } }],
                "@odata.deltaLink": DELTA
            }),
            &mut memo,
            &[("s1".into(), Master::Gone)],
        );
        assert!(memo.member_ids.is_empty());

        memo.remember("s2-o1".into(), "s2".into(), "20261127T090000Z".into());
        memo.forget();
        assert!(memo.member_ids.is_empty());
    }

    /// Persistent `Memo::removed_member_keys` survives `clear_round()` so a later-round plain
    /// `Occurrence` (under either unchanged or replacement Graph id) expires the cursor instead of
    /// leaving a synced tombstone behind; clears on live `Exception`, whole-series `leaves`, and
    /// `forget()`, and enforces `MAX_MEMBERS`.
    #[test]
    fn cross_round_removed_member_expires_later_plain_occurrence_and_bounds_memory() {
        let whole = window();
        let (left, _right) = whole.split().unwrap();
        let mapped = fetched(weekly_master("s1"));
        let key = ("s1".to_owned(), "20261127T090000Z".to_owned());

        // Round 1: Slice B removes `s1-o1` and finishes (`clear_round()`).
        let mut memo = Memo::default();
        memo.remember("s1-o1".into(), "s1".into(), "20261127T090000Z".into());
        let p1 = assembled(
            json!({
                "value": [{ "id": "s1-o1", "@removed": { "reason": "deleted" } }],
                "@odata.deltaLink": DELTA2
            }),
            &mut memo,
            &[],
        );
        assert!(p1.removed.contains(&ItemKey {
            uid: "s1".into(),
            recurrence_id: Some("20261127T090000Z".into()),
        }));
        memo.clear_round();
        assert!(memo.removed_member_keys.contains(&key));

        // Round 2: live plain `Occurrence` (unchanged id OR replacement id) must expire cursor.
        for live_id in ["s1-o1", "s1-o1-new"] {
            let raw_plain = parse_page(&json!({
                "value": [member(live_id, "occurrence", "2026-11-27T09:00:00Z")],
                "@odata.deltaLink": DELTA
            }))
            .unwrap();
            let err = check_page_conflicts(&raw_plain, &memo, &mapped, Coverage::Delta, left)
                .unwrap_err();
            assert!(matches!(err, Error::CursorExpired(_)), "{live_id}: {err:?}");
        }

        // A live `Exception` is allowed and clears `removed_member_keys` for `(s1, rid)`.
        let raw_exc = parse_page(&json!({
            "value": [member("s1-o1-exc", "exception", "2026-11-27T09:00:00Z")],
            "@odata.deltaLink": DELTA
        }))
        .unwrap();
        assert!(check_page_conflicts(&raw_exc, &memo, &mapped, Coverage::Delta, left).is_ok());
        assemble(raw_exc, &mut memo, &mapped);
        assert!(!memo.removed_member_keys.contains(&key));

        // Whole-series `Master::Gone` `leaves` clears `removed_member_keys` for that series.
        memo.remember_removed_member(("s1".into(), "20261204T090000Z".into()));
        memo.remember("s1-o2".into(), "s1".into(), "20261211T090000Z".into());
        assembled(
            json!({
                "value": [{ "id": "s1-o2", "@removed": { "reason": "deleted" } }],
                "@odata.deltaLink": DELTA
            }),
            &mut memo,
            &[("s1".into(), Master::Gone)],
        );
        assert!(memo.removed_member_keys.is_empty());

        // `forget()` clears `removed_member_keys`, and `MAX_MEMBERS` bounds growth.
        memo.remember_removed_member(key.clone());
        memo.forget();
        assert!(memo.removed_member_keys.is_empty());

        memo.complete = Some(whole);
        for n in 0..=MAX_MEMBERS {
            memo.remember_removed_member(("s1".into(), format!("r{n}")));
        }
        assert_eq!(memo.complete, None);
        assert_eq!(memo.removed_member_keys.len(), 1);
    }

    /// R2-5: `Memo::forget()` clears `series_removed` and `removed_masters`, and `clear_round()`
    /// invalidates `complete` when a delta round removed from `members` without finishing.
    #[test]
    fn memo_forget_and_abandoned_round_invalidate_state() {
        let mut memo = Memo {
            complete: Some(window()),
            ..Memo::default()
        };
        memo.series_removed.insert("s1".into());
        memo.removed_masters.insert("s1".into());
        memo.forget();
        assert!(memo.series_removed.is_empty());
        assert!(memo.removed_masters.is_empty());
        assert_eq!(memo.complete, None);

        // Abandoned delta round after popping from `members`: `clear_round` invalidates `complete`.
        let mut memo = Memo {
            complete: Some(window()),
            ..Memo::default()
        };
        memo.remember("s1-o1".into(), "s1".into(), "20261127T090000Z".into());
        assembled(
            json!({
                "value": [{ "id": "s1-o1", "@removed": { "reason": "deleted" } }],
                "@odata.nextLink": NEXT
            }),
            &mut memo,
            &[],
        );
        assert!(memo.round_removed_any);
        memo.clear_round();
        assert_eq!(memo.complete, None);
        assert!(!memo.round_removed_any);
    }

    #[test]
    fn a_removal_the_memory_cannot_key_is_known_only_when_it_is_complete() {
        let window = window();
        let raw = parse_page(&json!({
            "value": [{ "id": "x", "@removed": {} }, event("e1")],
            "@odata.deltaLink": DELTA
        }))
        .unwrap();
        let mut memo = Memo::default();
        assert!(!memo.knows_removals(&window, &raw));
        memo.remember("x".into(), "s1".into(), "20261120T090000Z".into());
        assert!(memo.knows_removals(&window, &raw));
        let mut memo = Memo {
            complete: Some(window),
            ..Memo::default()
        };
        assert!(memo.knows_removals(&window, &raw));
        for n in 0..=MAX_MEMBERS {
            memo.remember(format!("o{n}"), "s1".into(), String::new());
        }
        assert_eq!(memo.complete, None);
        assert!(!memo.knows_removals(&window, &raw));
    }

    /// A snapshot whose memory passed the limit does not make it complete: what it forgot
    /// cannot be keyed.
    #[test]
    fn a_snapshot_past_the_member_limit_is_not_complete() {
        let mut memo = Memo {
            filling: Some(window()),
            ..Memo::default()
        };
        for n in 0..=MAX_MEMBERS {
            memo.remember(format!("o{n}"), "s1".into(), String::new());
        }
        assert_eq!(memo.filling, None);
    }

    /// A series read as the server's instances that converts later: the memory holds none of
    /// its occurrences, so it is no longer complete.
    #[test]
    fn a_series_that_converts_later_makes_the_memory_incomplete() {
        let live = json!({
            "value": [member("s1-o0", "occurrence", "2026-11-20T09:00:00Z")],
            "@odata.deltaLink": DELTA
        });
        let mut memo = Memo {
            complete: Some(window()),
            ..Memo::default()
        };
        assembled(live.clone(), &mut memo, &[("s1".into(), Master::Hidden)]);
        assert_eq!(memo.complete, Some(window()));
        memo.masters.clear();
        let mapped = serde_json::from_value::<Event>(weekly_master("s1"))
            .map(master)
            .unwrap();
        assert!(matches!(mapped, Master::Mapped(_)));
        assembled(live, &mut memo, &[("s1".into(), mapped)]);
        assert_eq!(memo.complete, None);
    }

    /// Fuzz-style: mutated pages of a converted series and mutated masters never panic.
    #[test]
    fn untrusted_series_pages_never_panic() {
        let odd = [
            Value::Null,
            json!(-1),
            json!(""),
            json!("seriesMaster"),
            json!("exception"),
            json!("2026-11-20T09:00:00Z"),
            json!("9999-99-99"),
            json!([]),
            json!({}),
            json!(true),
        ];
        let seed = json!({
            "value": [
                member("s1-o0", "occurrence", "2026-11-20T09:00:00Z"),
                member("s1-o1", "exception", "2026-11-27T09:00:00Z"),
                { "id": "s1-o2", "@removed": { "reason": "deleted" } }
            ],
            "@odata.deltaLink": DELTA
        });
        let mut state: u64 = 0x51_7cc1_b727_220a;
        let mut next = move || {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (state >> 33) as usize
        };
        for _ in 0..10_000 {
            let mut page = seed.clone();
            let mut master_json = weekly_master("s1");
            for _ in 0..1 + next() % 3 {
                let value = odd[next() % odd.len()].clone();
                if next() % 2 == 0 {
                    mutate(&mut page, &mut next, value);
                } else {
                    mutate(&mut master_json, &mut next, value);
                }
            }
            let Ok(raw) = parse_page(&page) else { continue };
            let found = serde_json::from_value::<Event>(master_json).map_or(Master::Hidden, master);
            let mut memo = Memo::default();
            memo.remember("s1-o2".into(), "s1".into(), "20261204T090000Z".into());
            let read = assemble(raw, &mut memo, &[("s1".into(), found)]);
            assert!(read.items.len() <= 4, "{:?}", read.items);
            assert!(read.objects.len() <= read.items.len());
        }
    }

    /// Replaces one node of `value`, picked at random, with `with`, or removes a field.
    fn mutate(value: &mut Value, next: &mut impl FnMut() -> usize, with: Value) {
        let children: usize = match value {
            Value::Object(map) => map.len(),
            Value::Array(list) => list.len(),
            _ => 0,
        };
        if children == 0 || next().is_multiple_of(5) {
            *value = with;
            return;
        }
        let pick = next() % children;
        match value {
            Value::Object(map) if next().is_multiple_of(5) => {
                let key = map.keys().nth(pick).unwrap().clone();
                map.remove(&key);
            }
            Value::Object(map) => {
                let child = map.values_mut().nth(pick).unwrap();
                mutate(child, next, with);
            }
            Value::Array(list) => mutate(&mut list[pick], next, with),
            _ => unreachable!(),
        }
    }
}
