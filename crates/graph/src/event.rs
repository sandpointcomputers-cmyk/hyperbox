//! Graph's event as it comes (`Event`), and the fields this crate writes (`Draft`).
//!
//! Every field is optional or has a default, and a `null` reads as absent: Graph sends `null`
//! for fields it has no value for, and one odd event must not fail a whole page. Times are in
//! UTC (the transport asks for `outlook.timezone="UTC"`); the zone the organizer chose is in
//! `original_start_time_zone`, a Windows name that the adapter maps to IANA
//! (`hyperbox-ical::tz`, docs/adr/0016 D5).

use jiff::Timestamp;
use jiff::civil::DateTime;
use reqwest::Url;
use serde::de::{DeserializeOwned, Deserializer};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// A `null` reads as the default.
fn nullable<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Default + DeserializeOwned,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Event {
    /// The immutable id: the same after a move to another calendar.
    pub id: String,
    /// The revision a write must match (`If-Match`).
    #[serde(rename = "@odata.etag", default)]
    pub etag: Option<String>,
    #[serde(default)]
    pub change_key: Option<String>,
    /// Different for each occurrence of a series (Graph).
    #[serde(rename = "iCalUId", default)]
    pub ical_uid: Option<String>,
    #[serde(rename = "type", default, deserialize_with = "nullable")]
    pub kind: EventType,
    /// The series of an occurrence or an exception.
    #[serde(default)]
    pub series_master_id: Option<String>,
    /// The start of an occurrence or an exception before any change: the recurrence id.
    #[serde(default)]
    pub original_start: Option<String>,
    /// A Windows zone name, or `tzone://Microsoft/Custom`.
    #[serde(default)]
    pub original_start_time_zone: Option<String>,
    #[serde(default)]
    pub original_end_time_zone: Option<String>,
    #[serde(default)]
    pub subject: Option<String>,
    #[serde(default)]
    pub body: Option<ItemBody>,
    #[serde(default)]
    pub start: Option<DateTimeTimeZone>,
    #[serde(default)]
    pub end: Option<DateTimeTimeZone>,
    #[serde(default, deserialize_with = "nullable")]
    pub is_all_day: bool,
    #[serde(default, deserialize_with = "nullable")]
    pub is_cancelled: bool,
    #[serde(default, deserialize_with = "nullable")]
    pub is_organizer: bool,
    #[serde(default)]
    pub location: Option<Location>,
    #[serde(default)]
    pub organizer: Option<Recipient>,
    #[serde(default, deserialize_with = "nullable")]
    pub attendees: Vec<Attendee>,
    #[serde(default)]
    pub response_status: Option<ResponseStatus>,
    #[serde(default)]
    pub show_as: Option<String>,
    #[serde(default)]
    pub sensitivity: Option<String>,
    #[serde(default)]
    pub web_link: Option<String>,
    #[serde(default, deserialize_with = "nullable")]
    pub is_online_meeting: bool,
    #[serde(default)]
    pub online_meeting_provider: Option<String>,
    #[serde(default)]
    pub online_meeting: Option<OnlineMeeting>,
    /// Series masters only.
    #[serde(default)]
    pub recurrence: Option<PatternedRecurrence>,
    /// Series masters fetched by id only: the `occurrenceId`s of cancelled occurrences.
    #[serde(default, deserialize_with = "nullable")]
    pub cancelled_occurrences: Vec<String>,
    /// Series masters fetched by id only: the ids of the exceptions.
    #[serde(default, deserialize_with = "nullable")]
    pub exception_occurrences: Vec<IdOnly>,
    /// Only on events this app created with one.
    #[serde(default)]
    pub transaction_id: Option<String>,
}

impl Event {
    /// The UTC start and end, when Graph sent them in UTC.
    pub fn span(&self) -> Option<Span> {
        Some(Span {
            start: self.start.as_ref()?.utc()?,
            end: self.end.as_ref()?.utc()?,
        })
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum EventType {
    #[default]
    SingleInstance,
    Occurrence,
    Exception,
    SeriesMaster,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct IdOnly {
    pub id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DateTimeTimeZone {
    /// `2026-11-20T09:00:00.0000000`, without an offset.
    pub date_time: String,
    pub time_zone: String,
}

impl DateTimeTimeZone {
    pub fn utc_at(at: Timestamp) -> Self {
        Self {
            date_time: at.strftime("%Y-%m-%dT%H:%M:%S").to_string(),
            time_zone: "UTC".into(),
        }
    }

    /// The instant, when the zone is UTC.
    pub fn utc(&self) -> Option<Timestamp> {
        if !self.time_zone.eq_ignore_ascii_case("UTC") {
            return None;
        }
        let civil: DateTime = self.date_time.trim_end_matches('Z').parse().ok()?;
        civil
            .to_zoned(jiff::tz::TimeZone::UTC)
            .ok()
            .map(|z| z.timestamp())
    }
}

/// The narrowest time slice a `calendarView/delta` window splits into when Exchange Online
/// answers `ErrorExceededFindCountLimit` (1 hour).
pub(crate) const MIN_SLICE_SECS: i64 = 3_600;
/// Maximum total slices allowed when pre-splitting larger queued slices alongside a failing slice
/// on `ErrorExceededFindCountLimit`. Keeps uniform calendars at `log2(N)` 500s up to the 16-slice
/// pre-split cap without exploding slice count on localized spikes.
pub(crate) const PRESPLIT_SLICES: usize = 16;
/// Most slices one cursor may carry, so a stored cursor cannot ask for unbounded work.
pub(crate) const MAX_SLICES: usize = 256;
/// Largest encoded multi-slice cursor string accepted or emitted (checked before JSON
/// deserialization).
pub(crate) const MAX_CURSOR_BYTES: usize = 256 * 1024;
/// Largest single Graph URL accepted or emitted inside a multi-slice cursor.
pub(crate) const MAX_LINK_BYTES: usize = 16 * 1024;

/// A UTC time range: an event's, or the sync window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Span {
    pub start: Timestamp,
    pub end: Timestamp,
}

impl Span {
    /// Duration in whole milliseconds (`end - start`).
    pub(crate) fn duration_ms(self) -> i64 {
        self.end.as_millisecond() - self.start.as_millisecond()
    }

    /// The two ranges share time. An event of no length at the start of the range counts.
    pub fn overlaps(&self, other: &Span) -> bool {
        self.start < other.end && (other.start < self.end || other.start == self.start)
    }

    /// Splits this range into two adjacent non-empty halves of at least [`MIN_SLICE_SECS`] each.
    pub(crate) fn split(self) -> Option<(Span, Span)> {
        let min_ms = MIN_SLICE_SECS * 1_000;
        let dur_ms = self
            .end
            .as_millisecond()
            .checked_sub(self.start.as_millisecond())?;
        if dur_ms < min_ms * 2 {
            return None;
        }
        let mid_ms = self.start.as_millisecond().checked_add(dur_ms / 2)?;
        let floor_s = mid_ms.div_euclid(1_000);
        let mid_s = if floor_s * 1_000 - self.start.as_millisecond() >= min_ms {
            floor_s
        } else {
            floor_s + 1
        };
        let mid = Timestamp::from_second(mid_s).ok()?;
        let left_ms = mid
            .as_millisecond()
            .checked_sub(self.start.as_millisecond())?;
        let right_ms = self
            .end
            .as_millisecond()
            .checked_sub(mid.as_millisecond())?;
        (self.start < mid && mid < self.end && left_ms >= min_ms && right_ms >= min_ms).then_some((
            Span {
                start: self.start,
                end: mid,
            },
            Span {
                start: mid,
                end: self.end,
            },
        ))
    }

    /// Whether `url` is a valid delta/page URL for this slice: tokenized links (`$deltatoken` or
    /// `$skiptoken`) are owned by Graph; un-tokenized links must declare exact matching
    /// `startDateTime` and `endDateTime` bounds.
    pub(crate) fn matches_url(&self, url: &Url) -> bool {
        let mut tokenized = false;
        let mut start = None;
        let mut end = None;
        for (k, v) in url.query_pairs() {
            if k.eq_ignore_ascii_case("$deltatoken") || k.eq_ignore_ascii_case("$skiptoken") {
                tokenized = true;
                continue;
            }
            let slot = if k.eq_ignore_ascii_case("startDateTime") {
                &mut start
            } else if k.eq_ignore_ascii_case("endDateTime") {
                &mut end
            } else {
                continue;
            };
            if slot.replace(v.into_owned()).is_some() {
                return false;
            }
        }
        if tokenized {
            return true;
        }
        let Some(start) = start.and_then(|s| s.parse::<Timestamp>().ok()) else {
            return false;
        };
        let Some(end) = end.and_then(|e| e.parse::<Timestamp>().ok()) else {
            return false;
        };
        start == self.start && end == self.end
    }
}

/// Halves queued slices in `rest` whose duration is strictly larger than `target_ms`, while
/// keeping `done_len + 2 + rest.len() <= PRESPLIT_SLICES` (and `<= MAX_SLICES`). Preserves exact
/// contiguous ordering of `rest`.
pub(crate) fn presplit_rest(
    done_len: usize,
    target_ms: i64,
    rest: &mut std::collections::VecDeque<Span>,
) {
    let limit = PRESPLIT_SLICES.min(MAX_SLICES);
    let mut total = done_len + 2 + rest.len();
    if total >= limit {
        return;
    }
    let mut out = std::collections::VecDeque::with_capacity(rest.len().min(limit));
    while let Some(span) = rest.pop_front() {
        if total < limit
            && span.duration_ms() > target_ms
            && let Some((a, b)) = span.split()
        {
            out.push_back(a);
            out.push_back(b);
            total += 1;
        } else {
            out.push_back(span);
        }
    }
    *rest = out;
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ItemBody {
    /// `text` or `html`.
    pub content_type: String,
    pub content: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Location {
    #[serde(default, deserialize_with = "nullable")]
    pub display_name: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EmailAddress {
    #[serde(default, deserialize_with = "nullable")]
    pub name: String,
    #[serde(default, deserialize_with = "nullable")]
    pub address: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Recipient {
    #[serde(default, deserialize_with = "nullable")]
    pub email_address: EmailAddress,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Attendee {
    #[serde(default, deserialize_with = "nullable")]
    pub email_address: EmailAddress,
    /// `required`, `optional`, `resource`.
    #[serde(rename = "type", default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    /// Graph's answer only; never written.
    #[serde(default, skip_serializing)]
    pub status: Option<ResponseStatus>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResponseStatus {
    /// `none`, `organizer`, `tentativelyAccepted`, `accepted`, `declined`, `notResponded`.
    #[serde(default)]
    pub response: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OnlineMeeting {
    #[serde(default)]
    pub join_url: Option<String>,
}

/// Graph's recurrence: a pattern and a range, not an RRULE. The adapter converts the patterns
/// that map exactly and leaves the others to the server's instances (docs/adr/0016 D5).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PatternedRecurrence {
    pub pattern: Value,
    pub range: Value,
}

/// An online meeting service (`onlineMeetingProviderType`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MeetingProvider {
    TeamsForBusiness,
    SkypeForBusiness,
    SkypeForConsumer,
}

impl MeetingProvider {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::TeamsForBusiness => "teamsForBusiness",
            Self::SkypeForBusiness => "skypeForBusiness",
            Self::SkypeForConsumer => "skypeForConsumer",
        }
    }

    /// `unknown` and names this crate does not know are `None`.
    pub(crate) fn from_name(name: &str) -> Option<Self> {
        [
            Self::TeamsForBusiness,
            Self::SkypeForBusiness,
            Self::SkypeForConsumer,
        ]
        .into_iter()
        .find(|p| p.name().eq_ignore_ascii_case(name))
    }
}

/// The fields of an event this crate writes: the whole state, as the stored copy has it. A
/// field without a value (`None`, an empty list, `false`) is left out of a create; in an
/// update it is sent as Graph's empty value when the previous draft had one (docs/adr/0016
/// D6: never omitted, or Graph keeps the old value).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Draft {
    pub subject: Option<String>,
    pub body: Option<ItemBody>,
    pub start: Option<DateTimeTimeZone>,
    pub end: Option<DateTimeTimeZone>,
    pub is_all_day: bool,
    pub location: Option<Location>,
    pub attendees: Vec<Attendee>,
    pub recurrence: Option<PatternedRecurrence>,
    pub show_as: Option<String>,
    pub sensitivity: Option<String>,
    /// An online meeting (Teams). Graph cannot take one away again.
    pub online_meeting: Option<MeetingProvider>,
}

impl Draft {
    /// The JSON fields with a value.
    pub(crate) fn fields(&self) -> Map<String, Value> {
        fn put<T: Serialize>(map: &mut Map<String, Value>, key: &str, value: &Option<T>) {
            if let Some(value) = value {
                map.insert(
                    key.into(),
                    serde_json::to_value(value).expect("a draft field is JSON"),
                );
            }
        }
        let mut map = Map::new();
        put(&mut map, "subject", &self.subject);
        put(&mut map, "body", &self.body);
        put(&mut map, "start", &self.start);
        put(&mut map, "end", &self.end);
        if self.is_all_day {
            map.insert("isAllDay".into(), Value::Bool(true));
        }
        put(&mut map, "location", &self.location);
        if !self.attendees.is_empty() {
            put(&mut map, "attendees", &Some(&self.attendees));
        }
        put(&mut map, "recurrence", &self.recurrence);
        put(&mut map, "showAs", &self.show_as);
        put(&mut map, "sensitivity", &self.sensitivity);
        if let Some(provider) = self.online_meeting {
            map.insert("isOnlineMeeting".into(), Value::Bool(true));
            map.insert("onlineMeetingProvider".into(), provider.name().into());
        }
        map
    }

    /// The PATCH body from `previous` to `self`: changed fields, and Graph's empty value for
    /// each field `previous` had and `self` has not. Unchanged fields are left out. `None`
    /// for a field Graph cannot clear (the start, the end, an online meeting).
    pub(crate) fn patch(&self, previous: &Draft) -> Option<Map<String, Value>> {
        let before = previous.fields();
        let now = self.fields();
        let mut after = now.clone();
        after.retain(|key, value| before.get(key) != Some(value));
        for key in before.keys() {
            if !now.contains_key(key) {
                after.insert(key.clone(), cleared(key)?);
            }
        }
        Some(after)
    }
}

/// Graph's "no value" for a field: `null` for `recurrence` (documented, event: update) and
/// `location` (a cleared place is sent as `null`); every other field takes its own empty
/// or default value. ASSUMPTION for `location`: not checked on a real account.
fn cleared(key: &str) -> Option<Value> {
    Some(match key {
        "recurrence" | "location" => Value::Null,
        "subject" => Value::String(String::new()),
        "body" => serde_json::json!({ "contentType": "text", "content": "" }),
        "attendees" => Value::Array(Vec::new()),
        "isAllDay" => Value::Bool(false),
        "showAs" => Value::String("busy".into()),
        "sensitivity" => Value::String("normal".into()),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_removed_field_is_sent_empty_and_an_unchanged_one_is_left_out() {
        let attendee = Attendee {
            email_address: EmailAddress {
                name: "Sam".into(),
                address: "sam@example.com".into(),
            },
            kind: None,
            status: None,
        };
        let previous = Draft {
            subject: Some("Planning".into()),
            location: Some(Location {
                display_name: "Room 4".into(),
            }),
            body: Some(ItemBody {
                content_type: "text".into(),
                content: "Agenda".into(),
            }),
            is_all_day: true,
            attendees: vec![attendee.clone()],
            recurrence: Some(PatternedRecurrence {
                pattern: serde_json::json!({ "type": "daily", "interval": 1 }),
                range: serde_json::json!({ "type": "noEnd", "startDate": "2026-11-20" }),
            }),
            show_as: Some("busy".into()),
            ..Draft::default()
        };
        let next = Draft {
            subject: Some("Planning".into()),
            show_as: Some("free".into()),
            ..Draft::default()
        };
        let patch = next.patch(&previous).unwrap();
        assert_eq!(
            Value::Object(patch),
            serde_json::json!({
                "location": null,
                "body": { "contentType": "text", "content": "" },
                "isAllDay": false,
                "attendees": [],
                "recurrence": null,
                "showAs": "free"
            })
        );
        let invited = Draft {
            attendees: vec![attendee],
            ..Draft::default()
        };
        let added = invited.patch(&Draft::default()).unwrap();
        assert_eq!(
            added["attendees"],
            serde_json::json!([{ "emailAddress": { "name": "Sam", "address": "sam@example.com" } }])
        );
    }

    #[test]
    fn a_start_cannot_be_cleared() {
        let previous = Draft {
            start: Some(DateTimeTimeZone::utc_at(
                "2026-11-20T09:00:00Z".parse().unwrap(),
            )),
            ..Draft::default()
        };
        assert_eq!(Draft::default().patch(&previous), None);
    }

    #[test]
    fn nulls_and_unknown_values_read_as_absent() {
        let event: Event = serde_json::from_value(serde_json::json!({
            "id": "e1", "type": "somethingNew", "attendees": null, "isAllDay": null,
            "cancelledOccurrences": null, "start": null
        }))
        .unwrap();
        assert_eq!(event.kind, EventType::Unknown);
        assert!(event.attendees.is_empty());
        assert!(event.span().is_none());
    }

    #[test]
    fn a_utc_time_reads_and_another_zone_does_not() {
        let utc = DateTimeTimeZone {
            date_time: "2026-11-20T09:00:00.0000000".into(),
            time_zone: "UTC".into(),
        };
        assert_eq!(
            utc.utc().unwrap(),
            "2026-11-20T09:00:00Z".parse::<Timestamp>().unwrap()
        );
        let local = DateTimeTimeZone {
            time_zone: "W. Europe Standard Time".into(),
            ..utc
        };
        assert!(local.utc().is_none());
    }

    #[test]
    fn span_split_enforces_min_slice_duration_with_fractional_seconds() {
        let too_short = Span {
            start: "2026-11-20T09:00:00.900Z".parse().unwrap(),
            end: "2026-11-20T11:00:00.000Z".parse().unwrap(),
        };
        assert_eq!(too_short.split(), None);

        let just_enough = Span {
            start: "2026-11-20T09:00:00.900Z".parse().unwrap(),
            end: "2026-11-20T11:00:01.000Z".parse().unwrap(),
        };
        let (left, right) = just_enough.split().unwrap();
        assert_eq!(left.end, right.start);
        assert!(left.end.as_millisecond() - left.start.as_millisecond() >= MIN_SLICE_SECS * 1_000);
        assert!(
            right.end.as_millisecond() - right.start.as_millisecond() >= MIN_SLICE_SECS * 1_000
        );
    }

    #[test]
    fn presplit_rest_halves_larger_queued_slices_up_to_cap_without_exploding_spikes() {
        let whole = Span {
            start: "2026-01-01T00:00:00Z".parse().unwrap(),
            end: "2029-01-01T00:00:00Z".parse().unwrap(),
        };
        let (h1, h2) = whole.split().unwrap();
        let (q1, q2) = h1.split().unwrap();
        let mut rest = std::collections::VecDeque::from([h2]);
        presplit_rest(0, q1.duration_ms().max(q2.duration_ms()), &mut rest);
        rest.push_front(q2);
        assert_eq!(rest.len(), 3, "h2 splits into two quarters alongside q2");
        assert_eq!(q1.end, rest[0].start);
        assert!(rest.windows_contiguous(q1.end, whole.end));

        // Once total slices reach PRESPLIT_SLICES, further localized splits leave `rest` untouched.
        let mut current = q1;
        while 1 + rest.len() < PRESPLIT_SLICES {
            let (l, r) = current.split().unwrap();
            presplit_rest(0, l.duration_ms().max(r.duration_ms()), &mut rest);
            rest.push_front(r);
            current = l;
        }
        assert_eq!(1 + rest.len(), PRESPLIT_SLICES);
        let rest_before = rest.clone();
        let (l, r) = current.split().unwrap();
        presplit_rest(0, l.duration_ms().max(r.duration_ms()), &mut rest);
        assert_eq!(rest, rest_before, "cap prevents localized spike explosion");
        rest.push_front(r);
        assert_eq!(1 + rest.len(), PRESPLIT_SLICES + 1);
    }

    trait ContiguousCheck {
        fn windows_contiguous(&self, start: Timestamp, end: Timestamp) -> bool;
    }
    impl ContiguousCheck for std::collections::VecDeque<Span> {
        fn windows_contiguous(&self, start: Timestamp, end: Timestamp) -> bool {
            let v: Vec<Span> = self.iter().copied().collect();
            !v.is_empty()
                && v[0].start == start
                && v[v.len() - 1].end == end
                && v.windows(2).all(|p| p[0].end == p[1].start)
        }
    }
}
