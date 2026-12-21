//! A fake Microsoft Graph calendar and `sendMail` service for `hyperbox-graph`
//! (docs/providers/microsoft.md): one local wiremock server with a
//! small state machine.
//!
//! - `GET /me/calendars`, in pages of [`GraphState::calendar_page`], with the
//!   `isDefaultCalendar` flags of [`GraphState::default_flags`]; `GET /me/calendar`, the
//!   default calendar.
//! - `calendarView/delta`, per calendar and as `/me/calendarView/delta` (the default calendar,
//!   the only form v1.0 documents): a round is fixed to the window of its first request; pages
//!   follow `Prefer: odata.maxpagesize` (at most [`GraphState::max_page`]); the last page has the
//!   delta link. A delta gives each event
//!   that changed since the link: live inside the window, `@removed` when deleted *or* when it
//!   is outside the window (Graph does both). Series masters are never in a delta; occurrences
//!   carry `seriesMasterId`. [`FakeGraph::expire_delta_links`] makes every delta link fail as
//!   [`Expiry`] says. For the calendar suite, the fake records each delta read ([`Read`]) and
//!   fails ([`GraphState::fail`]) or holds ([`GraphState::cut`]) reads by count;
//!   [`GraphState::foreign_links`] writes every page link on another host.
//! - Without `Prefer: IdType="ImmutableId"` ids come back in another (mutable) form.
//! - Events are reached under their calendar (`/me/calendars/{calendar}/events/{id}`); a GET
//!   of a [hidden](GraphState::hidden) item answers 403. [`FakeGraph::put_series`] holds a
//!   master with the occurrences the fake expands from its pattern (`graph_series.rs`);
//!   [`GraphState::item_faults`] and [`GraphState::item_cut`] fail or hold the GET of one
//!   event (a series master).
//! - Writes: a POST with a known `transactionId` gives the same event again (an ASSUMPTION,
//!   [`GraphState::reused_transaction`] switches it to a refusal); PATCH and DELETE check
//!   `If-Match` (412, or 409 by [`GraphState::conflict_status`]); a PATCH `null` is taken only
//!   for `recurrence` (another ASSUMPTION: Graph documents `null` only there); `accept`,
//!   `tentativelyAccept`, `decline`, `cancel` (organizer only); an online meeting only for a
//!   provider the calendar allows. A PATCH of a text body on an online meeting turns the
//!   meeting off, as Microsoft documents for a body without the meeting's HTML.
//! - `POST /me/sendMail` with MIME: `Content-Type: text/plain` and the message in base64 (line
//!   breaks allowed). It keeps each decoded message in [`GraphState::sent`] and answers 202
//!   without a body; bad base64 is a 400 `ErrorMimeContentInvalidBase64String`; a body over
//!   [`MAX_SEND_REQUEST`] is a 413; [`CALENDAR_ONLY_TOKEN`] (no `Mail.Send`) gets a 403
//!   `ErrorAccessDenied`. Two one-request servers next to it cut a send:
//!   [`FakeGraph::cut_after_status`] answers a status line and headers and closes (a 2xx keeps
//!   the message); [`FakeGraph::close_before_status`] keeps the message and closes at once.
//! - Faults: queued answers (a 429 with `Retry-After`, a 503), a create whose answer is lost
//!   (a 504 after the event was made), every request 403 when the tenant did not consent, and a
//!   delay on every answer. Each request's arrival time is kept to measure requests in flight;
//!   a request over [`MAX_IN_FLIGHT`] in flight gets a 429 with `Retry-After`, as Outlook does.
//!
//! Links are written on `graph.microsoft.com`, as Graph writes them; the client sends them to
//! this server. Every address is example.com and the token is a test value.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde_json::{Map, Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::Notify;
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

use crate::calendar_suite::Read;

/// The API root Graph writes its links on.
pub const ROOT: &str = "https://graph.microsoft.com/v1.0";
/// The access token the fake takes.
pub const TOKEN: &str = "fake-graph-token";
/// A token the fake takes for the calendar, but without `Mail.Send`.
pub const CALENDAR_ONLY_TOKEN: &str = "fake-graph-token-calendars";
/// Graph's request limit for `sendMail`: "4 MB" (ASSUMPTION: 4,000,000 bytes of base64; the
/// 413's error code is not documented, the fake's is made up).
pub const MAX_SEND_REQUEST: usize = 4_000_000;
pub const ORGANIZER: &str = "lina@example.com";
/// Outlook's limit of concurrent requests per app and mailbox (Graph throttling limits,
/// Outlook service).
pub const MAX_IN_FLIGHT: usize = 4;

/// How an expired delta link fails.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Expiry {
    /// `410 Gone` with `Location`: start again.
    #[default]
    Gone,
    /// A 400 with the code `syncStateNotFound`.
    SyncStateNotFound,
}

#[derive(Debug, Clone)]
pub struct FakeCalendar {
    pub id: String,
    pub name: String,
    pub hex_color: String,
    pub can_edit: bool,
    pub is_default: bool,
    pub providers: Vec<&'static str>,
}

impl FakeCalendar {
    pub fn new(id: &str, name: &str) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            hex_color: String::new(),
            can_edit: true,
            is_default: false,
            providers: vec!["teamsForBusiness"],
        }
    }
}

/// One event the fake holds, with the version that last changed it.
#[derive(Debug, Clone)]
pub struct FakeEvent {
    pub calendar: String,
    pub json: Value,
    pub version: u64,
    pub deleted: bool,
}

impl FakeEvent {
    fn kind(&self) -> &str {
        self.json["type"].as_str().unwrap_or("singleInstance")
    }

    /// `(start, end)` as `YYYY-MM-DDTHH:MM:SS` in UTC.
    fn span(&self) -> (String, String) {
        let at = |key: &str| short(self.json[key]["dateTime"].as_str().unwrap_or_default());
        (at("start"), at("end"))
    }
}

/// A queued answer for the next request, whatever it is.
#[derive(Debug, Clone)]
pub struct Fault {
    pub status: u16,
    pub retry_after: Option<&'static str>,
    pub code: Option<&'static str>,
}

/// What the fake saw of one request.
#[derive(Debug, Clone)]
pub struct Seen {
    pub method: String,
    pub path: String,
    pub query: String,
    pub prefer: String,
    pub if_match: Option<String>,
    pub body: Value,
    pub arrived: Instant,
}

/// A delta round: what is left of it, and the link its last page gives.
#[derive(Debug, Clone)]
struct Round {
    calendar: String,
    window: (String, String),
    version: u64,
    entries: Vec<Value>,
}

#[derive(Debug, Clone)]
struct DeltaLink {
    calendar: String,
    window: (String, String),
    version: u64,
}

#[derive(Debug, Default)]
pub struct GraphState {
    pub calendars: Vec<FakeCalendar>,
    /// Calendars per page of the list.
    pub calendar_page: usize,
    /// Events by immutable id.
    pub events: BTreeMap<String, FakeEvent>,
    pub version: u64,
    pub expiry: Expiry,
    pub faults: VecDeque<Fault>,
    /// The next create makes the event and answers 504, as if the answer were lost.
    pub lose_next_create: bool,
    /// The next this many writes (a create, PATCH, DELETE or action) that succeed are answered
    /// 504, as if their answers were lost after Graph stored them.
    pub lose_answers: usize,
    /// The messages `sendMail` took, decoded, in order.
    pub sent: Vec<Vec<u8>>,
    /// Every request answers 403 `ErrorAccessDenied`: the tenant has not approved the app.
    pub consent_missing: bool,
    /// Every answer comes this much later.
    pub delay: Duration,
    /// ASSUMPTION (not verified on a real account): Graph dedupes a create by `transactionId`
    /// for good and answers the first event again. `Some(status)`: a create with a used
    /// transaction id is refused with this status instead (one forum report says so).
    pub reused_transaction: Option<u16>,
    /// Events whose GET answers 403 (a private item in a shared calendar).
    pub hidden: std::collections::HashSet<String>,
    /// The status of a stale `If-Match`: 412, or 409 as some Outlook paths send.
    pub conflict_status: u16,
    pub seen: Vec<Seen>,
    /// Events per delta page at most, whatever the client asks for.
    pub max_page: Option<usize>,
    /// Events per page of `GET /me/calendars/{id}/events`; `None`: one page.
    pub list_page: Option<usize>,
    /// Every delta read, in order: the first request of a page.
    pub reads: Vec<Read>,
    /// After this many more reads, the next `times` reads answer 503 without `Retry-After`.
    pub fail: Option<(usize, usize)>,
    /// After this many more reads, the next read is answered an hour later; the notify fires
    /// when it comes.
    pub cut: Option<(usize, Arc<Notify>)>,
    /// Page links go to `graph.microsoft.com.example.com`: a client must not follow them.
    pub foreign_links: bool,
    /// When the live expanded instances inside a `calendarView/delta` slice's window exceed this
    /// count (on either an initial window read or a `$deltatoken` read), the fake answers
    /// `500 ErrorExceededFindCountLimit`, as Exchange Online does past 1,000 items.
    pub find_count_limit: Option<usize>,
    /// When `true`, the next `$skiptoken` delta read answers `500 ErrorExceededFindCountLimit`
    /// once (then clears).
    pub fail_next_skiptoken_find_count_limit: bool,
    /// Extra entries appended to the next `$deltatoken` round (then cleared), e.g. to simulate a
    /// mid-slice deletion arriving on a later `$skiptoken` page.
    pub next_delta_extra: Vec<Value>,
    /// After this many more delta reads, pad the next `@odata.deltaLink` token with `pad` bytes
    /// (then clear), to test multi-slice cursor link limits and abandoned-round recovery.
    pub delta_link_pad: Option<(usize, usize)>,
    /// The calendars `/me/calendars` flags `isDefaultCalendar`; `None`: the default one. A
    /// shared calendar can carry the flag too, or the flag can be missing.
    pub default_flags: Option<Vec<String>>,
    /// The next GETs of one event answer these statuses.
    pub item_faults: VecDeque<u16>,
    /// The next GET of one event is answered an hour later; the notify fires when it comes.
    pub item_cut: Option<Arc<Notify>>,
    /// When each request in flight is answered.
    in_flight: Vec<Instant>,
    rounds: HashMap<String, Round>,
    deltas: HashMap<String, DeltaLink>,
    transactions: HashMap<String, String>,
    next: u64,
}

pub struct FakeGraph {
    server: MockServer,
    state: Arc<Mutex<GraphState>>,
}

impl FakeGraph {
    /// A mailbox with a default calendar `cal-main` and a read-only `cal-shared`.
    pub async fn start() -> Self {
        let mut main = FakeCalendar::new("cal-main", "Calendar");
        main.is_default = true;
        main.hex_color = "#3A87AD".into();
        let mut shared = FakeCalendar::new("cal-shared", "Team");
        shared.can_edit = false;
        shared.providers = Vec::new();
        let state = GraphState {
            calendars: vec![main, shared],
            calendar_page: 10,
            conflict_status: 412,
            ..GraphState::default()
        };
        let server = MockServer::start().await;
        let state = Arc::new(Mutex::new(state));
        Mock::given(wiremock::matchers::any())
            .respond_with(Responder(Arc::clone(&state)))
            .mount(&server)
            .await;
        Self { server, state }
    }

    /// Where the client sends its requests.
    pub fn uri(&self) -> String {
        self.server.uri()
    }

    pub fn state(&self) -> MutexGuard<'_, GraphState> {
        self.state.lock().unwrap()
    }

    /// Adds or replaces an event; it shows in the next delta.
    pub fn put(&self, calendar: &str, mut json: Value) {
        let mut state = self.state();
        state.version += 1;
        let version = state.version;
        let id = json["id"].as_str().expect("an event id").to_owned();
        stamp(&mut json, version);
        created(&mut json, version);
        state.events.insert(
            id,
            FakeEvent {
                calendar: calendar.into(),
                json,
                version,
                deleted: false,
            },
        );
    }

    /// Changes an event on the server (another device); it shows in the next delta.
    pub fn edit(&self, id: &str, f: impl FnOnce(&mut Map<String, Value>)) {
        let mut state = self.state();
        state.version += 1;
        let version = state.version;
        let event = state.events.get_mut(id).expect("a fake event");
        f(event.json.as_object_mut().unwrap());
        stamp(&mut event.json, version);
        event.version = version;
    }

    /// Adds a series: its master, and the occurrences the fake expands from its pattern up to
    /// the day before `horizon` (`graph_series.rs`). Occurrence ids are `{master}-{YYYYMMDD}`.
    pub fn put_series(&self, calendar: &str, master: Value, horizon: jiff::civil::Date) {
        for occurrence in crate::graph_series::occurrences(&master, horizon) {
            self.put(calendar, occurrence);
        }
        self.put(calendar, master);
    }

    /// Cancels the occurrence of `master` on its local date `day` (`YYYY-MM-DD`): it leaves the
    /// delta, and the master names it in `cancelledOccurrences`.
    pub fn cancel_occurrence(&self, master: &str, day: &str) {
        self.delete(&format!("{master}-{}", day.replace('-', "")));
        self.edit(master, |m| {
            let list = m
                .entry("cancelledOccurrences")
                .or_insert_with(|| Value::Array(Vec::new()));
            if let Value::Array(list) = list {
                list.push(format!("OID.{master}.{day}").into());
            }
        });
    }

    /// Makes the occurrence `id` an exception, changed by `f`.
    pub fn make_exception(&self, id: &str, f: impl FnOnce(&mut Map<String, Value>)) {
        self.edit(id, |e| {
            e.insert("type".into(), "exception".into());
            f(e);
        });
    }

    /// Deletes a series: its master, occurrences and exceptions.
    pub fn delete_series(&self, master: &str) {
        let ids: Vec<String> = self
            .state()
            .events
            .iter()
            .filter(|(id, e)| *id == master || e.json["seriesMasterId"] == master)
            .map(|(id, _)| id.clone())
            .collect();
        for id in ids {
            self.delete(&id);
        }
    }

    /// The GETs of one event (series masters) so far.
    pub fn item_reads(&self) -> usize {
        self.state()
            .seen
            .iter()
            .filter(|s| s.method == "GET" && s.path.contains("/events/"))
            .count()
    }

    pub fn delete(&self, id: &str) {
        let mut state = self.state();
        state.version += 1;
        let version = state.version;
        let event = state.events.get_mut(id).expect("a fake event");
        event.deleted = true;
        event.version = version;
    }

    /// The live event, as the server holds it.
    pub fn event(&self, id: &str) -> Option<Value> {
        let state = self.state();
        state
            .events
            .get(id)
            .filter(|e| !e.deleted)
            .map(|e| e.json.clone())
    }

    /// Live events of `calendar` whose subject is `subject`.
    pub fn count(&self, calendar: &str, subject: &str) -> usize {
        self.state()
            .events
            .values()
            .filter(|e| !e.deleted && e.calendar == calendar)
            .filter(|e| e.json["subject"] == subject)
            .count()
    }

    /// The server drops its delta tokens: every delta link fails.
    pub fn expire_delta_links(&self) {
        self.state().deltas.clear();
    }

    pub fn fault(
        &self,
        status: u16,
        retry_after: Option<&'static str>,
        code: Option<&'static str>,
    ) {
        self.state().faults.push_back(Fault {
            status,
            retry_after,
            code,
        });
    }

    /// The origin of a one-request server for `sendMail` whose answer stops after the status
    /// line `status` and `headers`: its `Content-Length` promises a body that never comes. A
    /// 2xx keeps the message in [`GraphState::sent`]. wiremock cannot do this: hyper refuses a
    /// short body before it writes the status line, which closes the connection instead.
    pub async fn cut_after_status(&self, status: u16, headers: &[(&str, &str)]) -> String {
        let mut head = format!("HTTP/1.1 {status} Fault\r\n");
        for (name, value) in headers {
            head.push_str(&format!("{name}: {value}\r\n"));
        }
        head.push_str("Content-Length: 64\r\n\r\ncut");
        self.answer_once(Some(head), (200..300).contains(&status))
            .await
    }

    /// The origin of a one-request server for `sendMail` that keeps the message and closes the
    /// connection before any status line.
    pub async fn close_before_status(&self) -> String {
        self.answer_once(None, true).await
    }

    /// A one-request server that reads the request, keeps its message when `keeps`, writes
    /// `head` (nothing when `None`) and closes.
    async fn answer_once(&self, head: Option<String>, keeps: bool) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("a local port");
        let origin = format!("http://{}", listener.local_addr().expect("a local address"));
        let state = Arc::clone(&self.state);
        tokio::spawn(async move {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            let Some((method, path, body)) = read_request(&mut stream).await else {
                return;
            };
            {
                let mut state = state.lock().unwrap();
                state.seen.push(Seen {
                    method,
                    path,
                    query: String::new(),
                    prefer: String::new(),
                    if_match: None,
                    body: Value::Null,
                    arrived: Instant::now(),
                });
                if keeps && let Ok(raw) = decode_mime(&body) {
                    state.sent.push(raw);
                }
            }
            if let Some(head) = head {
                let _ = stream.write_all(head.as_bytes()).await;
            }
        });
        origin
    }

    /// The requests so far, and forgets them.
    pub fn take_seen(&self) -> Vec<Seen> {
        std::mem::take(&mut self.state().seen)
    }

    /// The most requests that were in flight at once, from the arrival times and the answer
    /// [`delay`](GraphState::delay): a request is in flight from its arrival for that long.
    pub fn peak_in_flight(&self) -> usize {
        let state = self.state();
        let delay = state.delay;
        state
            .seen
            .iter()
            .map(|a| {
                state
                    .seen
                    .iter()
                    .filter(|b| b.arrived <= a.arrived && a.arrived < b.arrived + delay)
                    .count()
            })
            .max()
            .unwrap_or(0)
    }
}

/// A single event in `YYYY-MM-DDTHH:MM:SS` UTC times.
pub fn single(id: &str, subject: &str, start: &str, end: &str) -> Value {
    json!({
        "id": id,
        "iCalUId": format!("uid-{id}"),
        "type": "singleInstance",
        "subject": subject,
        "start": { "dateTime": format!("{start}.0000000"), "timeZone": "UTC" },
        "end": { "dateTime": format!("{end}.0000000"), "timeZone": "UTC" },
        "originalStartTimeZone": "W. Europe Standard Time",
        "originalEndTimeZone": "W. Europe Standard Time",
        "isOrganizer": true,
        "organizer": { "emailAddress": { "name": "Lina", "address": ORGANIZER } },
        "attendees": [],
        "responseStatus": { "response": "organizer" },
        "webLink": format!("https://outlook.office365.com/owa/?itemid={id}")
    })
}

/// A weekly series: its master (`id`) and one occurrence per start, `{id}-o{n}`.
pub fn series(id: &str, subject: &str, starts: &[(&str, &str)]) -> Vec<Value> {
    let (first, first_end) = starts[0];
    let mut master = single(id, subject, first, first_end);
    master["type"] = "seriesMaster".into();
    master["recurrence"] = json!({
        "pattern": { "type": "weekly", "interval": 1, "daysOfWeek": ["friday"] },
        "range": { "type": "noEnd", "startDate": &first[..10], "recurrenceTimeZone": "W. Europe Standard Time" }
    });
    master["cancelledOccurrences"] = json!([]);
    let mut events = vec![master];
    for (n, (start, end)) in starts.iter().enumerate() {
        let mut occurrence = single(&format!("{id}-o{n}"), subject, start, end);
        occurrence["type"] = "occurrence".into();
        occurrence["seriesMasterId"] = id.into();
        occurrence["originalStart"] = format!("{start}Z").into();
        events.push(occurrence);
    }
    events
}

/// An invitation from someone else.
pub fn invitation(id: &str, subject: &str, start: &str, end: &str) -> Value {
    let mut event = single(id, subject, start, end);
    event["isOrganizer"] = false.into();
    event["organizer"] = json!({ "emailAddress": { "name": "Sam", "address": "sam@example.com" } });
    event["responseStatus"] = json!({ "response": "notResponded" });
    event
}

fn stamp(json: &mut Value, version: u64) {
    json["changeKey"] = format!("ck{version}").into();
    json["@odata.etag"] = format!("W/\"ck{version}\"").into();
}

/// A `createdDateTime` in the order the fake got the events, unless the event has one.
fn created(json: &mut Value, version: u64) {
    if json["createdDateTime"].is_null() {
        json["createdDateTime"] = format!("2026-01-01T00:00:00.{version:07}Z").into();
    }
}

/// `2026-11-20T09:00:00.0000000` and `2026-11-20T09:00:00Z` to `2026-11-20T09:00:00`.
fn short(at: &str) -> String {
    at.chars().take(19).collect()
}

struct Responder(Arc<Mutex<GraphState>>);

impl Respond for Responder {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let mut state = self.0.lock().unwrap();
        let header = |name: &str| {
            request
                .headers
                .get(name)
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned)
        };
        let prefer = header("prefer").unwrap_or_default();
        let now = Instant::now();
        state.seen.push(Seen {
            method: request.method.to_string(),
            path: request.url.path().to_owned(),
            query: request.url.query().unwrap_or_default().to_owned(),
            prefer: prefer.clone(),
            if_match: header("if-match"),
            body: serde_json::from_slice(&request.body).unwrap_or(Value::Null),
            arrived: now,
        });
        state.in_flight.retain(|answered| *answered > now);
        if state.in_flight.len() >= MAX_IN_FLIGHT {
            return ResponseTemplate::new(429)
                .insert_header("Retry-After", "1")
                .set_body_json(json!({
                    "error": { "code": "ApplicationThrottled", "message": "The fake is busy." }
                }));
        }
        let delay = state.delay;
        let mut reply = answer(&mut state, request, &prefer, header("authorization"));
        if request.method != wiremock::http::Method::GET
            && (200..300).contains(&reply.status)
            && state.lose_answers > 0
        {
            state.lose_answers -= 1;
            reply = error(504, "GatewayTimeout");
        }
        let answered = now + reply.delay.unwrap_or(delay);
        state.in_flight.push(answered);
        if !prefer.contains(r#"IdType="ImmutableId""#)
            && let Some(body) = &mut reply.body
        {
            mutable_ids(body);
        }
        let mut template =
            ResponseTemplate::new(reply.status).set_delay(reply.delay.unwrap_or(delay));
        for (name, value) in reply.headers {
            template = template.insert_header(name, value.as_str());
        }
        match reply.body {
            Some(body) => template.set_body_json(body),
            None => template,
        }
    }
}

/// An answer before it becomes a template: the fake rewrites its ids.
struct Reply {
    status: u16,
    headers: Vec<(&'static str, String)>,
    body: Option<Value>,
    /// Longer than the fake's delay: a held read.
    delay: Option<Duration>,
}

impl Reply {
    fn new(status: u16) -> Self {
        Self {
            status,
            headers: Vec::new(),
            body: None,
            delay: None,
        }
    }

    fn set_body_json(mut self, body: Value) -> Self {
        self.body = Some(body);
        self
    }

    fn insert_header(mut self, name: &'static str, value: &str) -> Self {
        self.headers.push((name, value.into()));
        self
    }
}

/// Without `Prefer: IdType="ImmutableId"` Graph gives ids that change when an event moves.
fn mutable_ids(value: &mut Value) {
    match value {
        Value::Object(map) => {
            for (key, value) in map.iter_mut() {
                match value {
                    Value::String(id) if key == "id" || key == "seriesMasterId" => {
                        *id = format!("mutable-{id}");
                    }
                    other => mutable_ids(other),
                }
            }
        }
        Value::Array(items) => items.iter_mut().for_each(mutable_ids),
        _ => {}
    }
}

fn error(status: u16, code: &str) -> Reply {
    Reply::new(status).set_body_json(json!({
        "error": { "code": code, "message": "The fake says no." }
    }))
}

fn answer(
    state: &mut GraphState,
    request: &Request,
    prefer: &str,
    authorization: Option<String>,
) -> Reply {
    if let Some(fault) = state.faults.pop_front() {
        let mut answer = match fault.code {
            Some(code) => error(fault.status, code),
            None => Reply::new(fault.status),
        };
        if let Some(seconds) = fault.retry_after {
            answer = answer.insert_header("Retry-After", seconds);
        }
        return answer;
    }
    let token = authorization
        .as_deref()
        .and_then(|a| a.strip_prefix("Bearer "));
    if !matches!(token, Some(TOKEN | CALENDAR_ONLY_TOKEN)) {
        return error(401, "InvalidAuthenticationToken");
    }
    if state.consent_missing {
        return error(403, "ErrorAccessDenied");
    }
    let segments: Vec<&str> = request
        .url
        .path()
        .trim_start_matches('/')
        .split('/')
        .collect();
    let query: HashMap<String, String> = request.url.query_pairs().into_owned().collect();
    let body: Value = serde_json::from_slice(&request.body).unwrap_or(Value::Null);
    let method = request.method.as_str();
    let if_match = request
        .headers
        .get("if-match")
        .and_then(|v| v.to_str().ok());
    match (method, segments.as_slice()) {
        ("POST", ["v1.0", "me", "sendMail"]) => {
            send_mail(state, request, token == Some(CALENDAR_ONLY_TOKEN))
        }
        ("GET", ["v1.0", "me", "calendars"]) => calendars(state, &query),
        ("GET", ["v1.0", "me", "calendar"]) => {
            match state.calendars.iter().find(|c| c.is_default) {
                Some(c) => Reply::new(200).set_body_json(calendar_json(c, true)),
                None => error(404, "ErrorItemNotFound"),
            }
        }
        ("GET", ["v1.0", "me", "calendars", calendar, "calendarView", "delta"]) => {
            let base = format!("me/calendars/{calendar}/calendarView/delta");
            read(state, &query, |state| {
                delta(state, calendar, &base, &query, prefer)
            })
        }
        ("GET", ["v1.0", "me", "calendarView", "delta"]) => {
            let calendar = state
                .calendars
                .iter()
                .find(|c| c.is_default)
                .map(|c| c.id.clone());
            let Some(calendar) = calendar else {
                return error(404, "ErrorItemNotFound");
            };
            read(state, &query, |state| {
                delta(state, &calendar, "me/calendarView/delta", &query, prefer)
            })
        }
        ("POST", ["v1.0", "me", "calendars", calendar, "events"]) => create(state, calendar, body),
        ("GET", ["v1.0", "me", "calendars", _, "events", _]) if !state.item_faults.is_empty() => {
            let status = state.item_faults.pop_front().unwrap();
            error(status, "ErrorServerBusy")
        }
        ("GET", ["v1.0", "me", "calendars", calendar, "events", id])
            if state.item_cut.is_some() && in_calendar(state, calendar, id) =>
        {
            let notify = state.item_cut.take().unwrap();
            notify.notify_one();
            let mut reply = Reply::new(200).set_body_json(state.events[*id].json.clone());
            reply.delay = Some(Duration::from_secs(3600));
            reply
        }
        (
            "GET" | "PATCH" | "DELETE" | "POST",
            ["v1.0", "me", "calendars", calendar, "events", id, ..],
        ) if !in_calendar(state, calendar, id) => error(404, "ErrorItemNotFound"),
        ("GET", ["v1.0", "me", "calendars", _, "events", id, "instances"]) => {
            instances(state, id, &query)
        }
        ("GET", ["v1.0", "me", "calendars", calendar, "events"]) => events(state, calendar, &query),
        ("GET", ["v1.0", "me", "calendars", _, "events", id]) if state.hidden.contains(*id) => {
            error(403, "ErrorAccessDenied")
        }
        ("GET", ["v1.0", "me", "calendars", _, "events", id]) => {
            Reply::new(200).set_body_json(state.events[*id].json.clone())
        }
        ("PATCH", ["v1.0", "me", "calendars", _, "events", id]) => patch(state, id, if_match, body),
        ("DELETE", ["v1.0", "me", "calendars", _, "events", id]) => remove(state, id, if_match),
        ("POST", ["v1.0", "me", "calendars", _, "events", id, action]) => {
            act(state, id, action, &body)
        }
        _ => error(400, "BadRequest"),
    }
}

/// `sendMail` with a MIME body.
fn send_mail(state: &mut GraphState, request: &Request, no_mail_send: bool) -> Reply {
    if request.body.len() > MAX_SEND_REQUEST {
        return error(413, "RequestEntityTooLarge");
    }
    if no_mail_send {
        return error(403, "ErrorAccessDenied");
    }
    let mime = request
        .headers
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.starts_with("text/plain"));
    if !mime {
        return error(400, "ErrorInvalidRequest");
    }
    let Ok(raw) = decode_mime(&request.body) else {
        return error(400, "ErrorMimeContentInvalidBase64String");
    };
    state.sent.push(raw);
    Reply::new(202)
}

/// A `sendMail` body: base64, line breaks allowed.
pub(crate) fn decode_mime(body: &[u8]) -> Result<Vec<u8>, base64::DecodeError> {
    let base64: Vec<u8> = body
        .iter()
        .copied()
        .filter(|b| !b.is_ascii_whitespace())
        .collect();
    STANDARD.decode(base64)
}

/// The method, path and body of one HTTP/1.1 request with a `Content-Length`.
pub(crate) async fn read_request(
    stream: &mut tokio::net::TcpStream,
) -> Option<(String, String, Vec<u8>)> {
    let mut data = Vec::new();
    let mut chunk = [0u8; 8192];
    let end = loop {
        if let Some(end) = data.windows(4).position(|w| w == b"\r\n\r\n") {
            break end + 4;
        }
        let n = stream.read(&mut chunk).await.ok()?;
        if n == 0 {
            return None;
        }
        data.extend_from_slice(&chunk[..n]);
    };
    let head = String::from_utf8_lossy(&data[..end]).into_owned();
    let mut words = head.split_whitespace();
    let (method, path) = (words.next()?.to_owned(), words.next()?.to_owned());
    let length: usize = head
        .lines()
        .find_map(|l| {
            let (name, value) = l.split_once(':')?;
            name.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse().ok())?
        })
        .unwrap_or(0);
    while data.len() < end + length {
        let n = stream.read(&mut chunk).await.ok()?;
        if n == 0 {
            return None;
        }
        data.extend_from_slice(&chunk[..n]);
    }
    Some((method, path, data[end..end + length].to_vec()))
}

fn live<'a>(state: &'a GraphState, id: &str) -> Option<&'a FakeEvent> {
    state.events.get(id).filter(|e| !e.deleted)
}

/// Graph finds an event only under its own calendar.
fn in_calendar(state: &GraphState, calendar: &str, id: &str) -> bool {
    live(state, id).is_some_and(|e| e.calendar == calendar)
}

fn calendars(state: &GraphState, query: &HashMap<String, String>) -> Reply {
    let from: usize = query
        .get("$skiptoken")
        .and_then(|t| t.strip_prefix('c'))
        .and_then(|n| n.parse().ok())
        .unwrap_or(0);
    let to = (from + state.calendar_page).min(state.calendars.len());
    let value: Vec<Value> = state.calendars[from.min(to)..to]
        .iter()
        .map(|c| {
            let flag = match &state.default_flags {
                Some(ids) => ids.contains(&c.id),
                None => c.is_default,
            };
            calendar_json(c, flag)
        })
        .collect();
    let mut page = json!({ "value": value });
    if to < state.calendars.len() {
        page["@odata.nextLink"] = format!("{ROOT}/me/calendars?$skiptoken=c{to}").into();
    }
    Reply::new(200).set_body_json(page)
}

fn calendar_json(c: &FakeCalendar, is_default: bool) -> Value {
    json!({
        "id": c.id, "name": c.name, "hexColor": c.hex_color, "color": "auto",
        "canEdit": c.can_edit, "isDefaultCalendar": is_default,
        "owner": { "name": "Lina", "address": ORGANIZER },
        "allowedOnlineMeetingProviders": c.providers,
        "defaultOnlineMeetingProvider": c.providers.first().copied().unwrap_or("unknown"),
    })
}

/// One delta read: recorded, then failed or held as the suite asked, then answered.
fn read(
    state: &mut GraphState,
    query: &HashMap<String, String>,
    answer: impl FnOnce(&mut GraphState) -> Reply,
) -> Reply {
    state.reads.push(if query.contains_key("$skiptoken") {
        Read::Next
    } else if query.contains_key("$deltatoken") {
        Read::Delta
    } else {
        Read::Snapshot
    });
    match state.fail {
        Some((0, times)) => {
            state.fail = (times > 1).then_some((0, times - 1));
            return Reply::new(503);
        }
        Some((reads, times)) => state.fail = Some((reads - 1, times)),
        None => {}
    }
    let held = match state.cut.take() {
        Some((0, notify)) => Some(notify),
        Some((n, notify)) => {
            state.cut = Some((n - 1, notify));
            None
        }
        None => None,
    };
    let mut reply = answer(state);
    if let Some(notify) = held {
        notify.notify_one();
        reply.delay = Some(Duration::from_secs(3600));
    }
    reply
}

/// A delta page of `calendar`; its links are on `base` under the root.
fn delta(
    state: &mut GraphState,
    calendar: &str,
    base: &str,
    query: &HashMap<String, String>,
    prefer: &str,
) -> Reply {
    let size = prefer
        .split(',')
        .find_map(|p| p.trim().strip_prefix("odata.maxpagesize="))
        .and_then(|n| n.parse().ok())
        .unwrap_or(10usize)
        .min(state.max_page.unwrap_or(usize::MAX))
        .max(1);
    let root = if state.foreign_links {
        "https://graph.microsoft.com.example.com/v1.0"
    } else {
        ROOT
    };
    let round = if let Some(skip) = query.get("$skiptoken") {
        if state.fail_next_skiptoken_find_count_limit {
            state.fail_next_skiptoken_find_count_limit = false;
            return error(500, "ErrorExceededFindCountLimit");
        }
        match state.rounds.get(skip) {
            Some(round) if round.calendar == calendar => round.clone(),
            _ => return error(400, "ErrorInvalidUrlQuery"),
        }
    } else if let Some(token) = query.get("$deltatoken") {
        let Some(link) = state.deltas.get(token).cloned() else {
            return match state.expiry {
                Expiry::Gone => Reply::new(410)
                    .insert_header("Location", format!("{ROOT}/{base}?$deltatoken=").as_str()),
                Expiry::SyncStateNotFound => error(400, "syncStateNotFound"),
            };
        };
        if link.calendar != calendar {
            return error(400, "ErrorInvalidUrlQuery");
        }
        let expanded = first(state, calendar, link.window.clone()).entries.len();
        if state.find_count_limit.is_some_and(|limit| expanded > limit) {
            return error(500, "ErrorExceededFindCountLimit");
        }
        let mut round = changes(state, link);
        if !state.next_delta_extra.is_empty() {
            round.entries.append(&mut state.next_delta_extra);
        }
        round
    } else {
        let (Some(start), Some(end)) = (query.get("startDateTime"), query.get("endDateTime"))
        else {
            return error(400, "ErrorInvalidParameter");
        };
        let round = first(state, calendar, (short(start), short(end)));
        if state
            .find_count_limit
            .is_some_and(|limit| round.entries.len() > limit)
        {
            return error(500, "ErrorExceededFindCountLimit");
        }
        round
    };
    let (page, rest) = round.entries.split_at(round.entries.len().min(size));
    let mut answer = json!({ "value": page });
    state.next += 1;
    if rest.is_empty() {
        let mut token = format!("d{}", state.next);
        if let Some((skip, pad)) = state.delta_link_pad.take() {
            if skip == 0 {
                token.push_str(&"a".repeat(pad));
            } else {
                state.delta_link_pad = Some((skip - 1, pad));
            }
        }
        state.deltas.insert(
            token.clone(),
            DeltaLink {
                calendar: round.calendar.clone(),
                window: round.window.clone(),
                version: round.version,
            },
        );
        answer["@odata.deltaLink"] = format!("{root}/{base}?$deltatoken={token}").into();
    } else {
        let token = format!("s{}", state.next);
        state.rounds.insert(
            token.clone(),
            Round {
                entries: rest.to_vec(),
                ..round.clone()
            },
        );
        answer["@odata.nextLink"] = format!("{root}/{base}?$skiptoken={token}").into();
    }
    Reply::new(200).set_body_json(answer)
}

fn inside(event: &FakeEvent, window: &(String, String)) -> bool {
    let (start, end) = event.span();
    start < window.1 && (window.0 < end || window.0 == start)
}

/// A new round: every live instance in the window.
fn first(state: &GraphState, calendar: &str, window: (String, String)) -> Round {
    let entries = state
        .events
        .values()
        .filter(|e| e.calendar == calendar && !e.deleted && e.kind() != "seriesMaster")
        .filter(|e| inside(e, &window))
        .map(|e| e.json.clone())
        .collect();
    Round {
        calendar: calendar.into(),
        window,
        version: state.version,
        entries,
    }
}

/// What changed since `link`: live inside the window, `@removed` for a deletion and for any
/// change outside the window.
fn changes(state: &GraphState, link: DeltaLink) -> Round {
    let entries = state
        .events
        .iter()
        .filter(|(_, e)| e.calendar == link.calendar && e.version > link.version)
        .filter(|(_, e)| e.kind() != "seriesMaster")
        .map(|(id, e)| {
            if e.deleted || !inside(e, &link.window) {
                json!({ "id": id, "@removed": { "reason": "deleted" } })
            } else {
                e.json.clone()
            }
        })
        .collect();
    Round {
        calendar: link.calendar,
        window: link.window,
        version: state.version,
        entries,
    }
}

fn calendar<'a>(state: &'a GraphState, id: &str) -> Option<&'a FakeCalendar> {
    state.calendars.iter().find(|c| c.id == id)
}

/// Times in another zone, as Graph answers them under `outlook.timezone="UTC"`: in UTC, with the
/// zone the client wrote kept as `originalStartTimeZone` / `originalEndTimeZone`.
fn in_utc(json: &mut Value) {
    for (key, original) in [
        ("start", "originalStartTimeZone"),
        ("end", "originalEndTimeZone"),
    ] {
        let Some(name) = json[key]["timeZone"].as_str().map(str::to_owned) else {
            continue;
        };
        json[original] = name.clone().into();
        if name == "UTC" {
            continue;
        }
        let zone = crate::graph_series::zone(&name)
            .map_or_else(|| jiff::tz::TimeZone::get(&name), jiff::tz::TimeZone::get)
            .expect("a zone the fake knows");
        let local: jiff::civil::DateTime = short(json[key]["dateTime"].as_str().unwrap())
            .parse()
            .unwrap();
        let at = local.to_zoned(zone).unwrap().timestamp();
        json[key] = json!({
            "dateTime": format!("{}.0000000", at.strftime("%Y-%m-%dT%H:%M:%S")),
            "timeZone": "UTC"
        });
    }
}

/// How far the fake expands a series: three years from now.
fn horizon() -> jiff::civil::Date {
    jiff::Zoned::now()
        .date()
        .checked_add(jiff::ToSpan::years(3))
        .unwrap()
}

/// Makes the occurrences of the series `master` again from its pattern: the old occurrences and
/// exceptions go, as when Outlook writes a new pattern.
fn expand(state: &mut GraphState, master: &str) {
    state.version += 1;
    let version = state.version;
    for event in state.events.values_mut() {
        if !event.deleted && event.json["seriesMasterId"] == master {
            event.deleted = true;
            event.version = version;
        }
    }
    let event = &state.events[master];
    let (calendar, json) = (event.calendar.clone(), event.json.clone());
    for mut occurrence in crate::graph_series::occurrences(&json, horizon()) {
        state.version += 1;
        let version = state.version;
        stamp(&mut occurrence, version);
        let id = occurrence["id"].as_str().unwrap().to_owned();
        state.events.insert(
            id,
            FakeEvent {
                calendar: calendar.clone(),
                json: occurrence,
                version,
                deleted: false,
            },
        );
    }
}

/// An occurrence became an exception, or left: Exchange changes the master too.
fn touch_master(state: &mut GraphState, occurrence: &str, cancelled: bool) {
    let Some(master) = state.events[occurrence].json["seriesMasterId"]
        .as_str()
        .map(str::to_owned)
    else {
        return;
    };
    let original = state.events[occurrence].json["originalStart"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    state.version += 1;
    let version = state.version;
    let Some(event) = state.events.get_mut(&master) else {
        return;
    };
    let json = event.json.as_object_mut().unwrap();
    let list = |json: &mut Map<String, Value>, key: &str| -> Vec<Value> {
        json.get(key)
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
    };
    if cancelled {
        let at: jiff::Timestamp = original.parse().unwrap();
        let day = match crate::graph_series::series_zone(&event.json) {
            Some(zone) if event.json["isAllDay"] != true => at.to_zoned(zone).date(),
            _ => at.to_zoned(jiff::tz::TimeZone::UTC).date(),
        };
        let json = event.json.as_object_mut().unwrap();
        let mut cancelled = list(json, "cancelledOccurrences");
        cancelled.push(format!("OID.{master}.{day}").into());
        json.insert("cancelledOccurrences".into(), cancelled.into());
        let mut exceptions = list(json, "exceptionOccurrences");
        exceptions.retain(|e| e["id"] != occurrence);
        json.insert("exceptionOccurrences".into(), exceptions.into());
    } else {
        let mut exceptions = list(json, "exceptionOccurrences");
        if !exceptions.iter().any(|e| e["id"] == occurrence) {
            exceptions.push(json!({ "id": occurrence }));
        }
        json.insert("exceptionOccurrences".into(), exceptions.into());
    }
    stamp(&mut event.json, version);
    event.version = version;
}

fn create(state: &mut GraphState, calendar_id: &str, body: Value) -> Reply {
    let Some(calendar) = calendar(state, calendar_id).cloned() else {
        return error(404, "ErrorItemNotFound");
    };
    let transaction = body["transactionId"].as_str().map(str::to_owned);
    if let Some(id) = transaction.as_ref().and_then(|t| state.transactions.get(t))
        && let Some(event) = live(state, id)
    {
        // ASSUMPTION: see `GraphState::reused_transaction`.
        return match state.reused_transaction {
            Some(status) => error(status, "ErrorDuplicateTransactionId"),
            None => Reply::new(201).set_body_json(event.json.clone()),
        };
    }
    if !calendar.can_edit {
        return error(403, "ErrorAccessDenied");
    }
    state.next += 1;
    let id = format!("AAMkADimm{}", state.next);
    let mut json = body;
    json["id"] = id.clone().into();
    json["iCalUId"] = format!("uid-{id}").into();
    let series = json["recurrence"].is_object();
    json["type"] = if series {
        "seriesMaster"
    } else {
        "singleInstance"
    }
    .into();
    if series {
        json["cancelledOccurrences"] = json!([]);
        json["exceptionOccurrences"] = json!([]);
    }
    json["isOrganizer"] = true.into();
    json["organizer"] = json!({ "emailAddress": { "name": "Lina", "address": ORGANIZER } });
    in_utc(&mut json);
    meeting(&mut json, &calendar, state.next);
    state.version += 1;
    stamp(&mut json, state.version);
    created(&mut json, state.version);
    state.events.insert(
        id.clone(),
        FakeEvent {
            calendar: calendar_id.into(),
            json: json.clone(),
            version: state.version,
            deleted: false,
        },
    );
    if series {
        expand(state, &id);
    }
    if let Some(transaction) = transaction {
        state.transactions.insert(transaction, id);
    }
    if std::mem::take(&mut state.lose_next_create) {
        return error(504, "GatewayTimeout");
    }
    Reply::new(201).set_body_json(json)
}

/// An online meeting gets its join link when the calendar allows the provider; otherwise the
/// event is made without one, as Graph does.
fn meeting(json: &mut Value, calendar: &FakeCalendar, n: u64) {
    if json["isOnlineMeeting"] != true || json["onlineMeeting"].is_object() {
        return;
    }
    let provider = json["onlineMeetingProvider"].as_str().unwrap_or("unknown");
    if calendar.providers.contains(&provider) {
        json["onlineMeeting"] =
            json!({ "joinUrl": format!("https://teams.example.com/l/meetup-join/{n}") });
    } else {
        json["isOnlineMeeting"] = false.into();
        json["onlineMeetingProvider"] = "unknown".into();
    }
}

fn precondition(event: &FakeEvent, if_match: Option<&str>) -> bool {
    if_match.is_none_or(|tag| event.json["@odata.etag"] == tag)
}

fn patch(state: &mut GraphState, id: &str, if_match: Option<&str>, body: Value) -> Reply {
    let Some(event) = live(state, id) else {
        return error(404, "ErrorItemNotFound");
    };
    if !precondition(event, if_match) {
        return error(state.conflict_status, "ErrorIrresolvableConflict");
    }
    if !patchable(&body) {
        return error(400, "ErrorInvalidRequest");
    }
    let kind = event.kind().to_owned();
    let mut body = body;
    in_utc(&mut body);
    let calendar = calendar(state, &event.calendar).cloned();
    state.version += 1;
    state.next += 1;
    let (version, n) = (state.version, state.next);
    let event = state.events.get_mut(id).unwrap();
    // The HTML body of an online meeting holds its join information: a body sent as text
    // replaces it, and the meeting is off (Microsoft, event: update).
    let blob_lost = event.json["onlineMeeting"].is_object()
        && body.get("body").is_some_and(|b| {
            !b["contentType"]
                .as_str()
                .is_some_and(|t| t.eq_ignore_ascii_case("html"))
        });
    let json = event.json.as_object_mut().unwrap();
    if blob_lost {
        json.insert("isOnlineMeeting".into(), false.into());
        json.remove("onlineMeeting");
        json.insert("onlineMeetingProvider".into(), "unknown".into());
    }
    for (key, value) in body.as_object().cloned().unwrap_or_default() {
        if value.is_null() {
            json.remove(&key);
        } else {
            json.insert(key, value);
        }
    }
    if let Some(calendar) = calendar {
        meeting(&mut event.json, &calendar, n);
    }
    if kind == "occurrence" {
        event.json["type"] = "exception".into();
    }
    stamp(&mut event.json, version);
    event.version = version;
    let saved = event.json.clone();
    match kind.as_str() {
        "occurrence" | "exception" => touch_master(state, id, false),
        "seriesMaster" if body.get("recurrence").is_some_and(Value::is_object) => {
            let json = state
                .events
                .get_mut(id)
                .unwrap()
                .json
                .as_object_mut()
                .unwrap();
            json.insert("cancelledOccurrences".into(), json!([]));
            json.insert("exceptionOccurrences".into(), json!([]));
            expand(state, id);
        }
        // The plain occurrences take the master's new values.
        "seriesMaster" => {
            let fields = body.as_object().cloned().unwrap_or_default();
            state.version += 1;
            let version = state.version;
            for event in state.events.values_mut() {
                if !event.deleted
                    && event.json["seriesMasterId"] == id
                    && event.json["type"] == "occurrence"
                {
                    for (key, value) in &fields {
                        if matches!(key.as_str(), "start" | "end" | "recurrence") {
                            continue;
                        }
                        let json = event.json.as_object_mut().unwrap();
                        if value.is_null() {
                            json.remove(key);
                        } else {
                            json.insert(key.clone(), value.clone());
                        }
                    }
                    stamp(&mut event.json, version);
                    event.version = version;
                }
            }
        }
        _ => {}
    }
    Reply::new(200).set_body_json(saved)
}

/// ASSUMPTION (Graph documents `null` only for `recurrence`; Hyperbox clears `location` with
/// `null`): any other `null`, also an attendee's `"type": null`, is a bad request.
fn patchable(body: &Value) -> bool {
    let Some(fields) = body.as_object() else {
        return false;
    };
    let null_type = |a: &Value| a.get("type").is_some_and(Value::is_null);
    fields
        .iter()
        .all(|(key, value)| !value.is_null() || key == "recurrence" || key == "location")
        && body["attendees"]
            .as_array()
            .is_none_or(|list| !list.iter().any(null_type))
}

fn remove(state: &mut GraphState, id: &str, if_match: Option<&str>) -> Reply {
    let Some(event) = live(state, id) else {
        return error(404, "ErrorItemNotFound");
    };
    if !precondition(event, if_match) {
        return error(state.conflict_status, "ErrorIrresolvableConflict");
    }
    gone(state, id);
    Reply::new(204)
}

/// The event `id` leaves: a series with its occurrences, an occurrence into the master's
/// cancelled list.
fn gone(state: &mut GraphState, id: &str) {
    let kind = state.events[id].kind().to_owned();
    if matches!(kind.as_str(), "occurrence" | "exception") {
        touch_master(state, id, true);
    }
    state.version += 1;
    let version = state.version;
    for event in state.events.values_mut() {
        if !event.deleted && kind == "seriesMaster" && event.json["seriesMasterId"] == id {
            event.deleted = true;
            event.version = version;
        }
    }
    let event = state.events.get_mut(id).unwrap();
    event.deleted = true;
    event.version = version;
}

/// The occurrences and exceptions of the series `master` that touch the query's range.
fn instances(state: &GraphState, master: &str, query: &HashMap<String, String>) -> Reply {
    let (Some(start), Some(end)) = (query.get("startDateTime"), query.get("endDateTime")) else {
        return error(400, "ErrorInvalidParameter");
    };
    let window = (short(start), short(end));
    let value: Vec<Value> = state
        .events
        .values()
        .filter(|e| !e.deleted && e.json["seriesMasterId"] == master)
        .filter(|e| inside(e, &window))
        .map(|e| e.json.clone())
        .collect();
    Reply::new(200).set_body_json(json!({ "value": value }))
}

/// `GET /me/calendars/{id}/events`: the single events and series masters, newest first with
/// `$orderby=createdDateTime desc`, in pages of [`GraphState::list_page`].
fn events(state: &GraphState, calendar: &str, query: &HashMap<String, String>) -> Reply {
    let mut found: Vec<(&String, &FakeEvent)> = state
        .events
        .iter()
        .filter(|(_, e)| !e.deleted && e.calendar == calendar)
        .filter(|(_, e)| matches!(e.kind(), "singleInstance" | "seriesMaster"))
        .collect();
    if query.get("$orderby").map(String::as_str) == Some("createdDateTime desc") {
        found.sort_by(|a, b| {
            let at = |e: &FakeEvent| e.json["createdDateTime"].as_str().unwrap_or("").to_owned();
            at(b.1).cmp(&at(a.1))
        });
    }
    let from: usize = (query.get("$skiptoken"))
        .and_then(|t| t.parse().ok())
        .unwrap_or(0);
    let to = (from + state.list_page.unwrap_or(usize::MAX)).min(found.len());
    let value: Vec<Value> = found[from.min(to)..to]
        .iter()
        .map(|(id, e)| json!({ "id": id, "transactionId": e.json["transactionId"] }))
        .collect();
    let mut page = json!({ "value": value });
    if to < found.len() {
        let mut link =
            reqwest::Url::parse(&format!("{ROOT}/me/calendars/{calendar}/events")).expect("a link");
        link.query_pairs_mut()
            .extend_pairs(query.iter().filter(|(k, _)| *k != "$skiptoken"))
            .append_pair("$skiptoken", &to.to_string());
        page["@odata.nextLink"] = link.to_string().into();
    }
    Reply::new(200).set_body_json(page)
}

fn act(state: &mut GraphState, id: &str, action: &str, body: &Value) -> Reply {
    let Some(event) = live(state, id) else {
        return error(404, "ErrorItemNotFound");
    };
    let organizer = event.json["isOrganizer"] == true;
    let response = match action {
        "accept" => "accepted",
        "tentativelyAccept" => "tentativelyAccepted",
        "decline" => "declined",
        "cancel" if organizer => {
            gone(state, id);
            return Reply::new(202);
        }
        "cancel" => return error(400, "ErrorAccessDenied"),
        _ => return error(400, "BadRequest"),
    };
    if organizer {
        return error(400, "ErrorInvalidRequest");
    }
    if body["sendResponse"].as_bool().is_none() {
        return error(400, "ErrorInvalidParameter");
    }
    state.version += 1;
    let version = state.version;
    let event = state.events.get_mut(id).unwrap();
    event.json["responseStatus"] = json!({ "response": response });
    stamp(&mut event.json, version);
    event.version = version;
    Reply::new(202)
}
