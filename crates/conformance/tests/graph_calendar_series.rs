//! Graph series masters (docs/adr/0016 D5): the parity test of the converted patterns
//! against FakeGraph's own expansion, and the cases around a series: a pattern that does not
//! convert, a master read that fails or is cut, a deleted series, a cancelled occurrence before
//! and after a restart, rows of the first Graph cursor (`graph2`) when masters arrive, a series that
//! stops converting and converts again, and one that converts after the snapshot.
use std::collections::BTreeSet;

use hyperbox_conformance::calendar_suite::{CalendarFixture, Read, Run};
use hyperbox_conformance::graph::single;
use hyperbox_conformance::graph_calendar::{GraphFixture, MAIN};
use hyperbox_conformance::graph_series::{self, zone};
use hyperbox_core::contract::Error;
use hyperbox_core::contract::calendar::{CalendarCursor, CalendarRange, Occurrence, When};
use hyperbox_core::contract::store::Store;
use hyperbox_sync::{AccountState, calendar_window};
use jiff::civil::{Date, DateTime, Time};
use jiff::tz::TimeZone;
use jiff::{Timestamp, ToSpan};
use serde_json::{Value, json};

const DAY_MS: i64 = 86_400_000;

fn now_ms() -> i64 {
    Timestamp::now().as_millisecond()
}

fn today() -> Date {
    Timestamp::now().to_zoned(TimeZone::UTC).date()
}

fn window() -> CalendarRange {
    calendar_window(now_ms()).unwrap()
}

/// Past the engine's window: the fake holds every occurrence the window can show.
fn horizon() -> Date {
    window()
        .end_date
        .parse::<Date>()
        .unwrap()
        .checked_add(60.days())
        .unwrap()
}

fn utc(at: Timestamp) -> String {
    at.strftime("%Y-%m-%dT%H:%M:%S.0000000").to_string()
}

/// A timed series in the Windows zone `windows`, from the first date on or after `from` that
/// its pattern has, at `time` local, for `minutes`.
// Each argument is one field of the Graph event a test reads; a struct would only rename them.
#[allow(clippy::too_many_arguments)]
fn timed(
    id: &str,
    subject: &str,
    windows: &str,
    from: Date,
    time: Time,
    minutes: i64,
    pattern: Value,
    range: Value,
) -> Value {
    let zoned = |day: Date| {
        day.to_datetime(time)
            .to_zoned(TimeZone::get(zone(windows).unwrap()).unwrap())
            .unwrap()
            .timestamp()
    };
    let start = zoned(from);
    let end = start.checked_add(minutes.minutes()).unwrap();
    let mut master = single(id, subject, &utc(start)[..19], &utc(end)[..19]);
    master["originalStartTimeZone"] = windows.into();
    master["originalEndTimeZone"] = windows.into();
    series(master, from, pattern, range, Some(windows))
}

/// An all-day series of `days` days from the first date on or after `from` that its pattern has.
fn all_day(id: &str, subject: &str, from: Date, days: i64, pattern: Value, range: Value) -> Value {
    let end = from.checked_add(days.days()).unwrap();
    let mut master = single(
        id,
        subject,
        &format!("{from}T00:00:00"),
        &format!("{end}T00:00:00"),
    );
    master["isAllDay"] = true.into();
    series(master, from, pattern, range, None)
}

/// `event` as a master whose start is its first occurrence, as Graph gives a master.
fn series(
    mut master: Value,
    from: Date,
    pattern: Value,
    mut range: Value,
    windows: Option<&str>,
) -> Value {
    master["type"] = "seriesMaster".into();
    range["startDate"] = from.to_string().into();
    if let Some(windows) = windows {
        range["recurrenceTimeZone"] = windows.into();
    }
    master["recurrence"] = json!({ "pattern": pattern, "range": range });
    master["cancelledOccurrences"] = json!([]);
    let first = graph_series::occurrences(&master, horizon()).remove(0);
    master["start"] = first["start"].clone();
    master["end"] = first["end"].clone();
    master
}

/// One shown event: its title and its times to the minute (dates for an all-day one).
type Shown = (String, String, String);

fn shown(title: &str, when: &When) -> Shown {
    let minute = |ms: i64| {
        Timestamp::from_millisecond(ms)
            .unwrap()
            .strftime("%Y-%m-%dT%H:%MZ")
            .to_string()
    };
    match when {
        When::Timed { start, end, .. } => (title.into(), minute(*start), minute(*end)),
        When::AllDay { start, end } => (title.into(), start.clone(), end.clone()),
    }
}

fn inside(when: &When, window: &CalendarRange) -> bool {
    match when {
        When::Timed { start, end, .. } => *start >= window.start_ms && *end <= window.end_ms,
        When::AllDay { start, end } => *start >= window.start_date && *end <= window.end_date,
    }
}

/// What the week view shows in the window, sorted. (The store's query is asked for the window:
/// asked up to 9999-12-31, as `Run::rows` does, it gives no occurrence of an open all-day
/// series, whose length it adds to that date.)
fn week(run: &Run<'_, GraphFixture>) -> Vec<Shown> {
    let window = window();
    let mut rows: Vec<Shown> = run
        .store()
        .calendar_events(
            window.start_ms,
            window.end_ms,
            &window.start_date,
            &window.end_date,
        )
        .unwrap()
        .into_iter()
        .map(|(_, e)| e)
        .filter(|e| inside(&e.when, &window))
        .map(|e| shown(&e.title, &e.when))
        .collect();
    rows.sort();
    rows
}

/// Graph's instances in the window as the fake holds them, sorted.
fn graphs_instances(f: &GraphFixture) -> Vec<Shown> {
    let window = window();
    let state = f.fake.state();
    let mut rows: Vec<Shown> = state
        .events
        .values()
        .filter(|e| !e.deleted && e.json["type"] != "seriesMaster")
        .filter_map(|e| {
            let at = |key: &str| -> Timestamp {
                let at: DateTime = e.json[key]["dateTime"].as_str().unwrap()[..19]
                    .parse()
                    .unwrap();
                at.to_zoned(TimeZone::UTC).unwrap().timestamp()
            };
            let when = if e.json["isAllDay"] == true {
                let day = |key: &str| e.json[key]["dateTime"].as_str().unwrap()[..10].to_owned();
                When::AllDay {
                    start: day("start"),
                    end: day("end"),
                }
            } else {
                When::Timed {
                    start: at("start").as_millisecond(),
                    end: at("end").as_millisecond(),
                    timezone: "UTC".into(),
                }
            };
            inside(&when, &window).then(|| shown(e.json["subject"].as_str().unwrap(), &when))
        })
        .collect();
    rows.sort();
    rows
}

/// `got` equals `want`; else the failure names what is missing and what is extra.
#[track_caller]
fn same(got: &[Shown], want: &[Shown]) {
    let missing: Vec<_> = want.iter().filter(|w| !got.contains(w)).collect();
    let extra: Vec<_> = got.iter().filter(|g| !want.contains(g)).collect();
    assert!(
        got == want,
        "missing {missing:?}\nextra {extra:?}\n({} shown, {} wanted)",
        got.len(),
        want.len()
    );
}

/// The rows of `kind` in the engine's store, shown or not.
fn stored(run: &Run<'_, GraphFixture>, kind: &str) -> usize {
    let db = rusqlite::Connection::open(run.store_path()).unwrap();
    db.query_row(
        "SELECT count(*) FROM calendar_items WHERE kind = ?",
        [kind],
        |r| r.get::<_, i64>(0),
    )
    .unwrap() as usize
}

/// The ids of the rows the week shows for `series`.
fn uids(run: &Run<'_, GraphFixture>, series: &str) -> BTreeSet<String> {
    run.rows()
        .into_iter()
        .filter(|e| e.uid.starts_with(series))
        .map(|e| e.uid)
        .collect()
}

fn weekly_standup(from: Date) -> Value {
    timed(
        "standup",
        "Standup",
        "W. Europe Standard Time",
        from,
        Time::new(9, 0, 0, 0).unwrap(),
        30,
        json!({ "type": "weekly", "interval": 1, "daysOfWeek": ["monday", "wednesday"], "firstDayOfWeek": "monday" }),
        json!({ "type": "noEnd" }),
    )
}

/// Parity: for each converted pattern, the store's local expansion equals the occurrences
/// Graph (the fake) gives, to the minute; all-day dates included; a cancelled occurrence and
/// moved exceptions included. The patterns that do not convert (February 29, day 31) show the
/// server's instances. Each master is read once in the snapshot, though its occurrences span
/// pages.
#[tokio::test]
async fn converted_patterns_equal_graphs_instances() {
    let f = GraphFixture::start().await;
    let from = today().checked_sub(330.days()).unwrap();
    let at = |h, m| Time::new(h, m, 0, 0).unwrap();
    let masters = [
        // Both daylight saving changes of Berlin.
        weekly_standup(from),
        // WKST matters: with Monday first, Sunday ends the week. New York's changes.
        timed(
            "fortnight",
            "Fortnight",
            "Eastern Standard Time",
            from,
            at(18, 0),
            60,
            json!({ "type": "weekly", "interval": 2, "daysOfWeek": ["sunday", "tuesday"], "firstDayOfWeek": "monday" }),
            json!({ "type": "endDate", "endDate": from.checked_add(400.days()).unwrap().to_string() }),
        ),
        timed(
            "every3",
            "Every third day",
            "Eastern Standard Time",
            from,
            at(8, 30),
            45,
            json!({ "type": "daily", "interval": 3 }),
            json!({ "type": "numbered", "numberOfOccurrences": 60 }),
        ),
        // The last Friday, in London.
        timed(
            "review",
            "Monthly review",
            "GMT Standard Time",
            from,
            at(17, 0),
            60,
            json!({ "type": "relativeMonthly", "interval": 1, "daysOfWeek": ["friday"], "index": "last" }),
            json!({ "type": "endDate", "endDate": from.checked_add(500.days()).unwrap().to_string() }),
        ),
        timed(
            "weekday1",
            "First weekday",
            "Tokyo Standard Time",
            from,
            at(7, 45),
            30,
            json!({ "type": "relativeMonthly", "daysOfWeek": ["monday", "tuesday", "wednesday", "thursday", "friday"], "index": "first" }),
            json!({ "type": "noEnd" }),
        ),
        timed(
            "payday",
            "Payday",
            "UTC",
            from,
            at(12, 0),
            15,
            json!({ "type": "absoluteMonthly", "interval": 2, "dayOfMonth": 15 }),
            json!({ "type": "numbered", "numberOfOccurrences": 12 }),
        ),
        all_day(
            "birthday",
            "Birthday",
            Date::new(2001, 3, 14).unwrap(),
            1,
            json!({ "type": "absoluteYearly", "month": 3, "dayOfMonth": 14 }),
            json!({ "type": "noEnd" }),
        ),
        all_day(
            "thanks",
            "Thanksgiving",
            Date::new(2020, 1, 1).unwrap(),
            1,
            json!({ "type": "relativeYearly", "month": 11, "daysOfWeek": ["thursday"], "index": "fourth" }),
            json!({ "type": "noEnd" }),
        ),
        all_day(
            "weekend",
            "Weekend trip",
            from,
            2,
            json!({ "type": "weekly", "daysOfWeek": ["friday"], "firstDayOfWeek": "sunday" }),
            json!({ "type": "endDate", "endDate": from.checked_add(200.days()).unwrap().to_string() }),
        ),
        // Not converted: Outlook moves these to the month's last day.
        all_day(
            "leap",
            "Leap day",
            Date::new(2024, 2, 29).unwrap(),
            1,
            json!({ "type": "absoluteYearly", "month": 2, "dayOfMonth": 29 }),
            json!({ "type": "noEnd" }),
        ),
        timed(
            "last31",
            "On the 31st",
            "W. Europe Standard Time",
            from,
            at(10, 0),
            60,
            json!({ "type": "absoluteMonthly", "dayOfMonth": 31 }),
            json!({ "type": "noEnd" }),
        ),
    ];
    for master in masters {
        f.fake.put_series(MAIN, master, horizon());
    }
    f.put("single", "Single", now_ms() + DAY_MS);
    // A cancelled occurrence of a timed and of an all-day series, and moved exceptions.
    let occurrence = |series: &str, n: usize| {
        let state = f.fake.state();
        let mut ids: Vec<&String> = state
            .events
            .keys()
            .filter(|id| id.starts_with(&format!("{series}-")))
            .collect();
        ids.sort();
        ids[n].clone()
    };
    let day_of = |id: &str| {
        let d = &id[id.len() - 8..];
        format!("{}-{}-{}", &d[..4], &d[4..6], &d[6..])
    };
    let gone = occurrence("standup", 40);
    f.fake.cancel_occurrence("standup", &day_of(&gone));
    let gone = occurrence("weekend", 3);
    f.fake.cancel_occurrence("weekend", &day_of(&gone));
    let moved = occurrence("standup", 41);
    let start = f.fake.event(&moved).unwrap()["start"]["dateTime"]
        .as_str()
        .unwrap()[..19]
        .parse::<DateTime>()
        .unwrap();
    f.fake.make_exception(&moved, |e| {
        e.insert("subject".into(), "Standup (moved)".into());
        let later = |h: i64| json!({ "dateTime": format!("{}.0000000", start.checked_add(h.hours()).unwrap()), "timeZone": "UTC" });
        e.insert("start".into(), later(2));
        e.insert("end".into(), later(3));
    });
    let birthday = occurrence("birthday", 25);
    f.fake.make_exception(&birthday, |e| {
        e.insert("subject".into(), "Birthday party".into());
    });
    f.page_size(20);

    let mut run = Run::start(&f).await;
    run.refreshed().await;
    let expected = graphs_instances(&f);
    assert!(expected.len() > 400, "{}", expected.len());
    same(&week(&run), &expected);
    assert_eq!(f.fake.item_reads(), 11, "one read per master");
    // Converted series show locally expanded occurrences, not the server's instances.
    assert!(
        uids(&run, "standup")
            .iter()
            .all(|u| u.starts_with("standup_") || u == &moved)
    );
    assert!(uids(&run, "leap").iter().all(|u| u.starts_with("leap-")));
    assert!(
        uids(&run, "last31")
            .iter()
            .all(|u| u.starts_with("last31-"))
    );
    assert_eq!(stored(&run, "master"), 9);

    // A delta that changes nothing reads no master.
    f.fake.take_seen();
    run.refresh().await;
    assert_eq!(f.fake.item_reads(), 0);
    same(&week(&run), &expected);
    run.stop().await;
}

/// A pattern that does not convert keeps the server's instances: rows keyed by their own ids,
/// with that id as `instance`, no master row; a changed occurrence changes its row, and a
/// cancelled one leaves.
#[tokio::test]
async fn unknown_pattern_keeps_server_instance_rows() {
    let f = GraphFixture::start().await;
    let from = today().checked_sub(40.days()).unwrap();
    f.fake.put_series(
        MAIN,
        timed(
            "last31",
            "On the 31st",
            "W. Europe Standard Time",
            from,
            Time::new(10, 0, 0, 0).unwrap(),
            60,
            json!({ "type": "absoluteMonthly", "dayOfMonth": 31 }),
            json!({ "type": "numbered", "numberOfOccurrences": 6 }),
        ),
        horizon(),
    );
    let mut run = Run::start(&f).await;
    run.refreshed().await;
    let rows = run.rows();
    assert_eq!(rows.len(), 6);
    for row in &rows {
        assert!(row.uid.starts_with("last31-2"), "{}", row.uid);
        assert_eq!(row.details.occurrence, Occurrence::Instance);
        assert_eq!(row.details.series_id, "last31");
    }
    assert_eq!(stored(&run, "master"), 0);
    assert_eq!(stored(&run, "server_instance"), 6);

    let ids: Vec<String> = rows.iter().map(|r| r.uid.clone()).collect();
    f.fake.make_exception(&ids[1], |e| {
        e.insert("subject".into(), "Moved".into());
    });
    f.delete(&ids[2]);
    run.refresh().await;
    let titles = run.titles();
    assert_eq!(titles.len(), 5);
    assert_eq!(titles[&ids[1]], "Moved");
    assert!(!titles.contains_key(&ids[2]));
    same(&week(&run), &graphs_instances(&f));
    run.stop().await;
}

/// A master read that fails never removes the series: a 503 fails the page (the engine reads it
/// again with the same cursor, so the change is not lost); a 404 while its occurrences are
/// live, or a 400, skips them, so the snapshot sweeps nothing (also not an event deleted
/// meanwhile); the next good read lands every change.
#[tokio::test]
async fn a_failed_master_read_never_removes_the_series() {
    let f = GraphFixture::start().await;
    f.fake.put_series(
        MAIN,
        weekly_standup(today().checked_sub(20.days()).unwrap()),
        horizon(),
    );
    f.put("a", "A", now_ms() + DAY_MS);
    f.put("b", "B", now_ms() + DAY_MS);
    let mut run = Run::start(&f).await;
    run.refreshed().await;
    let full = week(&run);
    let cursor = run.cursor();

    let id = f
        .fake
        .state()
        .events
        .keys()
        .find(|id| id.starts_with("standup-"))
        .unwrap()
        .clone();
    f.fake.make_exception(&id, |e| {
        e.insert("subject".into(), "Standup (moved)".into());
    });
    f.fake.state().item_faults.push_back(503);
    let state = run.refresh_to_end().await;
    assert!(
        matches!(state, AccountState::Offline(Error::Server { .. })),
        "{state:?}"
    );
    same(&week(&run), &full);
    assert_eq!(run.cursor(), cursor);

    for status in [404, 400] {
        f.fake.state().item_faults.push_back(status);
        f.delete("b");
        f.expire_cursors();
        run.refresh().await;
        same(&week(&run), &full);
        f.put("b", "B", now_ms() + DAY_MS);
    }

    // A skipped change waits for a snapshot that reads every event (as in `graph_calendar_suite`).
    f.delete("b");
    f.expire_cursors();
    run.refresh().await;
    same(&week(&run), &graphs_instances(&f));
    assert!(
        week(&run)
            .iter()
            .any(|(title, ..)| title == "Standup (moved)")
    );
    assert!(!run.titles().contains_key("b"));
    run.stop().await;
}

/// A series deleted on the server leaves with its exceptions: the delta removes its instances,
/// the master read answers 404, and the series key takes the rest.
#[tokio::test]
async fn a_deleted_series_leaves_with_its_exceptions() {
    let f = GraphFixture::start().await;
    f.fake.put_series(
        MAIN,
        weekly_standup(today().checked_sub(20.days()).unwrap()),
        horizon(),
    );
    f.put("a", "A", now_ms() + DAY_MS);
    let mut run = Run::start(&f).await;
    run.refreshed().await;
    let id = f
        .fake
        .state()
        .events
        .keys()
        .find(|id| id.starts_with("standup-"))
        .unwrap()
        .clone();
    f.fake.make_exception(&id, |e| {
        e.insert("subject".into(), "Standup (moved)".into());
    });
    run.refresh().await;
    assert!(run.titles().values().any(|t| t == "Standup (moved)"));

    f.fake.delete_series("standup");
    run.refresh().await;
    assert_eq!(
        run.titles().into_values().collect::<Vec<_>>(),
        ["A"],
        "{:?}",
        run.titles()
    );
    assert_eq!(stored(&run, "master") + stored(&run, "exception"), 0);
    run.stop().await;
}

/// A cancelled occurrence comes as `@removed` with its id only. While the source knows the id
/// it leaves in the delta; after a restart (an empty memory) the delta becomes a snapshot, and
/// it leaves too. Both times the week equals Graph's instances.
#[tokio::test]
async fn a_cancelled_occurrence_leaves_in_a_delta_and_after_a_restart() {
    let f = GraphFixture::start().await;
    f.fake.put_series(
        MAIN,
        weekly_standup(today().checked_sub(20.days()).unwrap()),
        horizon(),
    );
    let mut run = Run::start(&f).await;
    run.refreshed().await;
    let ids: Vec<String> = f
        .fake
        .state()
        .events
        .keys()
        .filter(|id| id.starts_with("standup-"))
        .cloned()
        .collect();
    let day = |id: &str| {
        let d = &id[id.len() - 8..];
        format!("{}-{}-{}", &d[..4], &d[4..6], &d[6..])
    };
    let shown = week(&run).len();

    f.fake.cancel_occurrence("standup", &day(&ids[10]));
    let reads = f.reads().len();
    run.refresh().await;
    assert_eq!(&f.reads()[reads..], [Read::Delta]);
    assert_eq!(week(&run).len(), shown - 1);
    same(&week(&run), &graphs_instances(&f));

    run.stop().await;
    f.fake.cancel_occurrence("standup", &day(&ids[11]));
    let reads = f.reads().len();
    run.open().await;
    run.refreshed().await;
    let after = &f.reads()[reads..];
    assert_eq!(after[..2], [Read::Delta, Read::Snapshot], "{after:?}");
    assert_eq!(week(&run).len(), shown - 2);
    same(&week(&run), &graphs_instances(&f));
    run.stop().await;
}

/// The app is killed while a master read is in flight, after its delta page came: nothing of
/// that page is saved, and after the restart the same page and the master are read again; the
/// series shows once.
#[tokio::test]
async fn a_cut_between_the_master_read_and_the_page_restarts_cleanly() {
    let f = GraphFixture::start().await;
    f.put("a", "A", now_ms() + DAY_MS);
    let mut run = Run::start(&f).await;
    run.refreshed().await;
    let cursor = run.cursor();

    // Inside the window: a change outside it would come as `@removed` of an id the new process
    // does not know, and that delta would become a snapshot (a third master read).
    let numbered = timed(
        "standup",
        "Standup",
        "W. Europe Standard Time",
        today().checked_sub(20.days()).unwrap(),
        Time::new(9, 0, 0, 0).unwrap(),
        30,
        json!({ "type": "weekly", "daysOfWeek": ["monday", "wednesday"], "firstDayOfWeek": "monday" }),
        json!({ "type": "numbered", "numberOfOccurrences": 10 }),
    );
    f.fake.put_series(MAIN, numbered, horizon());
    let held = std::sync::Arc::new(tokio::sync::Notify::new());
    f.fake.state().item_cut = Some(std::sync::Arc::clone(&held));
    run.engine().sync_calendar(run.account);
    tokio::time::timeout(std::time::Duration::from_secs(10), held.notified())
        .await
        .expect("the master read did not come");
    run.stop().await;
    assert_eq!(run.cursor(), cursor);
    assert_eq!(run.titles().len(), 1);

    run.open().await;
    run.refreshed().await;
    assert_eq!(f.fake.item_reads(), 2);
    same(&week(&run), &graphs_instances(&f));
    assert_eq!(stored(&run, "master"), 1);
    run.stop().await;
}

/// The cursor tag question (`graph2` → `graph3`): rows of a `graph2` read keep series
/// as instances keyed by their own ids. With the new tag the first read is a snapshot: every
/// series gets its master at once, each occurrence shows once, and the sweep removes the old
/// rows. Without it (a cursor the source still takes), a series converts only when a delta
/// touches it; the old rows of a converted series are hidden (no occurrence shows twice) but
/// stay stored until a snapshot.
#[tokio::test]
async fn old_id_keyed_rows_leave_when_masters_arrive() {
    let f = GraphFixture::start().await;
    f.fake.put_series(
        MAIN,
        weekly_standup(today().checked_sub(20.days()).unwrap()),
        horizon(),
    );
    // A `graph2` read: the master is not read, so the occurrences are server instances.
    f.fake.state().hidden.insert("standup".into());
    let mut run = Run::start(&f).await;
    run.refreshed().await;
    let expected = graphs_instances(&f);
    let instances = stored(&run, "server_instance");
    assert!(instances > 100);
    same(&week(&run), &expected);
    let p20b = run.cursor().unwrap();
    f.fake.state().hidden.clear();

    // Without the tag change: nothing touches the series, so it stays as it was.
    run.refresh().await;
    assert_eq!(stored(&run, "master"), 0);
    same(&week(&run), &expected);
    // A delta touches it: the master arrives; the old rows are hidden, not removed.
    let id = run.rows()[3].uid.clone();
    f.fake.make_exception(&id, |e| {
        e.insert("subject".into(), "Standup (moved)".into());
    });
    run.refresh().await;
    let expected = graphs_instances(&f);
    assert_eq!(stored(&run, "master"), 1);
    same(&week(&run), &expected);
    assert_eq!(stored(&run, "server_instance"), instances - 1);

    // With it: a `graph2` cursor (no series mark) starts a snapshot whose sweep removes them.
    let parts: Vec<&str> = p20b.0.split(' ').collect();
    assert_eq!(parts[0], "graph3");
    let old = format!("graph2 {} {} {} {}", parts[1], parts[2], parts[3], parts[5]);
    run.publish_cursor(&CalendarCursor(old));
    let reads = f.reads().len();
    run.refresh().await;
    assert_eq!(f.reads()[reads], Read::Snapshot);
    same(&week(&run), &expected);
    assert_eq!(stored(&run, "server_instance"), 0);
    assert_eq!(stored(&run, "master"), 1);
    run.stop().await;
}

/// A monthly series of 20 on `day`, from 330 days ago, in Berlin: a change of its pattern
/// fits one delta page.
fn monthly(day: i64) -> Value {
    timed(
        "pay",
        "Pay",
        "W. Europe Standard Time",
        today().checked_sub(330.days()).unwrap(),
        Time::new(10, 0, 0, 0).unwrap(),
        60,
        json!({ "type": "absoluteMonthly", "dayOfMonth": day }),
        json!({ "type": "numbered", "numberOfOccurrences": 20 }),
    )
}

/// The pattern of `master`'s series changes on the server: Graph removes the old occurrences
/// and gives the new ones.
fn repattern(f: &GraphFixture, master: Value) {
    let id = master["id"].as_str().unwrap().to_owned();
    let old: Vec<String> = f
        .fake
        .state()
        .events
        .iter()
        .filter(|(_, e)| !e.deleted && e.json["seriesMasterId"] == id.as_str())
        .map(|(id, _)| id.clone())
        .collect();
    for occurrence in old {
        f.delete(&occurrence);
    }
    f.fake.put_series(MAIN, master, horizon());
}

/// A series that stops converting (the 15th → the 31st) leaves no `removed` marker of its old
/// occurrences, so when it converts again (→ the 15th) every occurrence shows.
#[tokio::test]
async fn a_series_that_converts_again_shows_every_occurrence() {
    let f = GraphFixture::start().await;
    f.fake.put_series(MAIN, monthly(15), horizon());
    let mut run = Run::start(&f).await;
    run.refreshed().await;
    let first = week(&run);
    assert_eq!(first.len(), 20);
    same(&first, &graphs_instances(&f));
    assert_eq!(stored(&run, "master"), 1);

    repattern(&f, monthly(31));
    run.refresh().await;
    same(&week(&run), &graphs_instances(&f));
    assert_eq!(stored(&run, "master"), 0);
    assert_eq!(stored(&run, "exception"), 0);

    repattern(&f, monthly(15));
    let reads = f.reads().len();
    run.refresh().await;
    assert_eq!(&f.reads()[reads..], [Read::Delta]);
    same(&week(&run), &first);
    run.stop().await;
}

/// A series read as the server's instances in the snapshot (its master hidden) converts in a
/// later delta that names one exception. The memory holds none of its other occurrences, so a
/// cancelled one is not keyed by its own id only: the delta becomes a snapshot, and it leaves.
#[tokio::test]
async fn a_series_converted_after_the_snapshot_loses_a_cancelled_occurrence() {
    let f = GraphFixture::start().await;
    f.fake.put_series(
        MAIN,
        weekly_standup(today().checked_sub(20.days()).unwrap()),
        horizon(),
    );
    f.fake.state().hidden.insert("standup".into());
    let mut run = Run::start(&f).await;
    run.refreshed().await;
    f.fake.state().hidden.clear();

    let mut ids: Vec<String> = f
        .fake
        .state()
        .events
        .keys()
        .filter(|id| id.starts_with("standup-"))
        .cloned()
        .collect();
    ids.sort();
    f.fake.make_exception(&ids[5], |e| {
        e.insert("subject".into(), "Standup (moved)".into());
    });
    run.refresh().await;
    assert_eq!(stored(&run, "master"), 1);
    same(&week(&run), &graphs_instances(&f));

    let day = |id: &str| {
        let d = &id[id.len() - 8..];
        format!("{}-{}-{}", &d[..4], &d[4..6], &d[6..])
    };
    let shown = week(&run).len();
    f.fake.cancel_occurrence("standup", &day(&ids[10]));
    let reads = f.reads().len();
    run.refresh().await;
    assert_eq!(f.reads()[reads..][..2], [Read::Delta, Read::Snapshot]);
    assert_eq!(week(&run).len(), shown - 1);
    same(&week(&run), &graphs_instances(&f));
    run.stop().await;
}

/// A daily recurring series over the 3-year window expands past Exchange Online's 1,000-item
/// FindCount limit. Splitting the window syncs the series cleanly, fetches its master once across
/// all slices, and keeps parity across delta occurrence cancellations and exceptions.
#[tokio::test]
async fn daily_series_over_find_count_limit_splits_and_keeps_parity() {
    let f = GraphFixture::start().await;
    let from = today().checked_sub(330.days()).unwrap();
    let daily = timed(
        "daily",
        "Daily check-in",
        "W. Europe Standard Time",
        from,
        Time::new(9, 0, 0, 0).unwrap(),
        15,
        json!({ "type": "daily", "interval": 1 }),
        json!({ "type": "noEnd" }),
    );
    f.fake.put_series(MAIN, daily, horizon());
    f.fake.state().find_count_limit = Some(400);

    let mut run = Run::start(&f).await;
    run.refreshed().await;
    assert_eq!(stored(&run, "master"), 1);
    assert_eq!(f.fake.item_reads(), 1, "one master GET across all slices");
    let expected = graphs_instances(&f);
    assert!(
        expected.len() > 900,
        "daily series spans >900 occurrences: {}",
        expected.len()
    );
    same(&week(&run), &expected);

    let mut ids: Vec<String> = f
        .fake
        .state()
        .events
        .keys()
        .filter(|id| id.starts_with("daily-"))
        .cloned()
        .collect();
    ids.sort();
    let day = |id: &str| {
        let d = &id[id.len() - 8..];
        format!("{}-{}-{}", &d[..4], &d[4..6], &d[6..])
    };
    // Cancel an early occurrence and edit a late occurrence strictly inside the final slice.
    f.fake.cancel_occurrence("daily", &day(&ids[20]));
    f.fake.make_exception(&ids[ids.len() - 90], |e| {
        e.insert("subject".into(), "Daily check-in (special)".into());
    });
    run.refresh().await;
    let shown = week(&run);
    assert!(
        shown
            .iter()
            .any(|(title, _, _)| title == "Daily check-in (special)"),
        "edited late exception must appear inside the window"
    );
    same(&shown, &graphs_instances(&f));
    run.stop().await;
}

/// M2: in a multi-slice delta, an exception that previously lived in Slice A and reverts to a
/// plain `Occurrence` in Slice B (or a live plain `Occurrence` in Slice A alongside `@removed`
/// for a replaced id of the same `(series, rid)` in Slice B) triggers `CursorExpired` -> fresh
/// snapshot instead of writing a `removed: true` tombstone that hides the live meeting.
#[tokio::test]
async fn cross_slice_reverted_plain_occurrence_stays_visible() {
    let f = GraphFixture::start().await;
    let from = today().checked_sub(330.days()).unwrap();
    let daily = timed(
        "daily",
        "Daily standup",
        "W. Europe Standard Time",
        from,
        Time::new(9, 0, 0, 0).unwrap(),
        15,
        json!({ "type": "daily", "interval": 1 }),
        json!({ "type": "noEnd" }),
    );
    f.fake.put_series(MAIN, daily, horizon());
    f.fake.state().find_count_limit = Some(400);

    let mut run = Run::start(&f).await;
    run.refreshed().await;
    assert!(run.cursor().unwrap().0.starts_with("graph4 "));
    same(&week(&run), &graphs_instances(&f));

    let mut ids: Vec<String> = f
        .fake
        .state()
        .events
        .keys()
        .filter(|id| id.starts_with("daily-"))
        .cloned()
        .collect();
    ids.sort();

    // Direction 1: move a Slice B occurrence into Slice A as an exception, sync, then revert it
    // back to a plain `Occurrence` in Slice B.
    let early_sample = f.fake.event(&ids[20]).unwrap();
    let slice_a_start = early_sample["start"].clone();
    let slice_a_end = early_sample["end"].clone();
    let slice_b_id = ids[400].clone();
    let slice_b_orig = f.fake.event(&slice_b_id).unwrap();
    let slice_b_start = slice_b_orig["start"].clone();
    let slice_b_end = slice_b_orig["end"].clone();

    f.fake.make_exception(&slice_b_id, |e| {
        e.insert("start".into(), slice_a_start.clone());
        e.insert("end".into(), slice_a_end.clone());
    });
    run.refresh().await;
    same(&week(&run), &graphs_instances(&f));

    // Revert back to a plain Occurrence in Slice B: Slice A sends `@removed`, Slice B sends a
    // live plain `Occurrence` (which emits no CalendarItem).
    f.fake.edit(&slice_b_id, |e| {
        e.insert("type".into(), "occurrence".into());
        e.insert("start".into(), slice_b_start);
        e.insert("end".into(), slice_b_end);
    });
    let reads = f.reads().len();
    run.refresh().await;
    assert!(
        f.reads()[reads..].contains(&Read::Snapshot),
        "reverted plain occurrence after cross-slice @removed must expire cursor and resnapshot: {:?}",
        &f.reads()[reads..]
    );
    same(&week(&run), &graphs_instances(&f));
    // Must stay visible across subsequent deltas too.
    run.refresh().await;
    same(&week(&run), &graphs_instances(&f));

    // Direction 2: move a Slice A occurrence into Slice B as an exception, sync, then restore it
    // as a plain Occurrence in Slice A under a new Graph id while deleting the old Slice B id.
    let slice_a_id = ids[30].clone();
    let slice_a_orig = f.fake.event(&slice_a_id).unwrap();
    let slice_b_target = f.fake.event(&ids[410]).unwrap();
    f.fake.make_exception(&slice_a_id, |e| {
        e.insert("start".into(), slice_b_target["start"].clone());
        e.insert("end".into(), slice_b_target["end"].clone());
    });
    run.refresh().await;
    same(&week(&run), &graphs_instances(&f));

    let mut restored = slice_a_orig;
    restored["id"] = format!("{slice_a_id}-restored").into();
    restored["type"] = "occurrence".into();
    f.fake.put(MAIN, restored);
    f.fake.delete(&slice_a_id);
    let reads = f.reads().len();
    run.refresh().await;
    assert!(
        f.reads()[reads..].contains(&Read::Snapshot),
        "cross-slice @removed under replaced id must expire cursor and resnapshot: {:?}",
        &f.reads()[reads..]
    );
    same(&week(&run), &graphs_instances(&f));
    run.refresh().await;
    same(&week(&run), &graphs_instances(&f));
    run.stop().await;
}

/// M11: a Hyperbox-created series (whose master carries a `hb1.<req>.<uid>` `transactionId`)
/// synced across split slices resolves its Graph id via `memo.id_of(&series)` when an occurrence
/// is cancelled, instead of requesting the client UUID and deleting the whole series with 404.
#[tokio::test]
async fn split_hyperbox_created_series_cancels_occurrence_without_404() {
    const CLIENT_UID: &str = "6f1c2b9a-5d1e-4c3b-9a7f-2e8d4c1b0a9e";
    let f = GraphFixture::start().await;
    let from = today().checked_sub(330.days()).unwrap();
    let mut daily = timed(
        "daily-graph",
        "Daily sync",
        "W. Europe Standard Time",
        from,
        Time::new(9, 0, 0, 0).unwrap(),
        15,
        json!({ "type": "daily", "interval": 1 }),
        json!({ "type": "noEnd" }),
    );
    daily["transactionId"] =
        format!("hb1.00000000-0000-4000-8000-0000000000a1.{CLIENT_UID}").into();
    f.fake.put_series(MAIN, daily, horizon());
    f.fake.state().find_count_limit = Some(400);

    let mut run = Run::start(&f).await;
    run.refreshed().await;
    assert!(run.cursor().unwrap().0.starts_with("graph4 "));
    assert_eq!(stored(&run, "master"), 1);
    same(&week(&run), &graphs_instances(&f));

    let mut ids: Vec<String> = f
        .fake
        .state()
        .events
        .keys()
        .filter(|id| id.starts_with("daily-graph-"))
        .cloned()
        .collect();
    ids.sort();
    let day = |id: &str| {
        let d = &id[id.len() - 8..];
        format!("{}-{}-{}", &d[..4], &d[4..6], &d[6..])
    };
    let before = week(&run).len();
    f.fake.cancel_occurrence("daily-graph", &day(&ids[20]));
    run.refresh().await;
    assert_eq!(stored(&run, "master"), 1, "master must not 404 on cancel");
    assert_eq!(week(&run).len(), before - 1);
    same(&week(&run), &graphs_instances(&f));
    run.stop().await;
}

/// M7: if a `series_master` GET fails transiently (503) on a later slice of a multi-slice delta,
/// `Memo` must not have been mutated prematurely before the HTTP call, so a subsequent retry sees
/// clean state (a deletion arriving on retry is not dropped by stale `delta_live`).
#[tokio::test]
async fn failed_master_fetch_in_later_slice_does_not_pollute_memo_on_retry() {
    let f = GraphFixture::start().await;
    let from = today().checked_sub(330.days()).unwrap();
    let daily = timed(
        "daily",
        "Daily standup",
        "W. Europe Standard Time",
        from,
        Time::new(9, 0, 0, 0).unwrap(),
        15,
        json!({ "type": "daily", "interval": 1 }),
        json!({ "type": "noEnd" }),
    );
    f.fake.put_series(MAIN, daily, horizon());

    // A second series and a single event strictly inside the second half of the window.
    let late_start = today().checked_add(365.days()).unwrap();
    let late = timed(
        "late-series",
        "Late weekly",
        "W. Europe Standard Time",
        late_start,
        Time::new(14, 0, 0, 0).unwrap(),
        30,
        json!({ "type": "weekly", "interval": 1, "daysOfWeek": ["monday"], "firstDayOfWeek": "monday" }),
        json!({ "type": "numbered", "numberOfOccurrences": 5 }),
    );
    f.fake.put_series(MAIN, late, horizon());
    let early_ms = from
        .checked_add(10.days())
        .unwrap()
        .to_datetime(Time::new(11, 0, 0, 0).unwrap())
        .to_zoned(TimeZone::UTC)
        .unwrap()
        .timestamp()
        .as_millisecond();
    f.put("early-single", "Early Single", early_ms);
    let late_ms = late_start
        .to_datetime(Time::new(16, 0, 0, 0).unwrap())
        .to_zoned(TimeZone::UTC)
        .unwrap()
        .timestamp()
        .as_millisecond();
    f.put("late-single", "Late Single", late_ms);
    f.fake.state().find_count_limit = Some(400);

    let mut run = Run::start(&f).await;
    run.refreshed().await;
    assert!(run.cursor().unwrap().0.starts_with("graph4 "));
    same(&week(&run), &graphs_instances(&f));

    let late_occ = f
        .fake
        .state()
        .events
        .keys()
        .find(|id| id.starts_with("late-series-"))
        .cloned()
        .unwrap();
    // Edit an early-slice event so Slice 1 is non-empty and stages a checkpoint continuation, then
    // touch `late-single` and `late-series` (in a later slice) and fail the master GET with 503.
    f.put("early-single", "Early Single (edited)", early_ms);
    f.put("late-single", "Late Single (edited)", late_ms);
    f.fake.make_exception(&late_occ, |e| {
        e.insert("subject".into(), "Late weekly (moved)".into());
    });
    f.fake.state().item_faults.push_back(503);

    let state = run.refresh_to_end().await;
    assert!(
        matches!(state, AccountState::Offline(Error::Server { .. })),
        "{state:?}"
    );
    assert!(
        run.store()
            .calendar_checkpoint(run.account)
            .unwrap()
            .is_some(),
        "transient 503 mid-delta keeps staged checkpoint for retry"
    );

    // Delete `late-single` before retry: retry must apply the deletion (not drop it due to
    // premature Memo mutation from the failed 503 attempt).
    f.delete("late-single");
    run.refresh().await;
    let shown = week(&run);
    assert!(
        !shown.iter().any(|(t, _, _)| t.starts_with("Late Single")),
        "deleted single event must not survive after 503 retry"
    );
    same(&shown, &graphs_instances(&f));
    run.stop().await;
}

/// R2-1: a process restart mid-delta after Slice A checkpointed a `graph4` `Step::Delta`
/// continuation (staging `@removed` for a recurring occurrence) loses in-memory `Memo` conflict
/// sets. On restart, `Slices::Multi Step::Delta` with `delta_slice.is_none()` returns
/// `CursorExpired` so the engine drops the partial staged tombstone and runs a clean snapshot.
#[tokio::test]
async fn mid_delta_restart_in_multi_slice_expires_cursor_and_keeps_reverted_occurrence() {
    let f = GraphFixture::start().await;
    let from = today().checked_sub(330.days()).unwrap();
    let daily = timed(
        "daily",
        "Daily standup",
        "W. Europe Standard Time",
        from,
        Time::new(9, 0, 0, 0).unwrap(),
        15,
        json!({ "type": "daily", "interval": 1 }),
        json!({ "type": "noEnd" }),
    );
    f.fake.put_series(MAIN, daily, horizon());
    // Split into exactly 2 slices (Slice A and Slice B) so Slice B is the final slice and has
    // no later slice emitting `@removed` to mask a missing restart guard.
    f.fake.state().find_count_limit = Some(700);

    let mut run = Run::start(&f).await;
    run.refreshed().await;
    assert!(run.cursor().unwrap().0.starts_with("graph4 "));
    same(&week(&run), &graphs_instances(&f));

    let mut ids: Vec<String> = f
        .fake
        .state()
        .events
        .keys()
        .filter(|id| id.starts_with("daily-"))
        .cloned()
        .collect();
    ids.sort();

    // Move a Slice B occurrence into Slice A as an exception and sync.
    let early_sample = f.fake.event(&ids[20]).unwrap();
    let slice_b_id = ids[ids.len() - 120].clone();
    let slice_b_orig = f.fake.event(&slice_b_id).unwrap();
    f.fake.make_exception(&slice_b_id, |e| {
        e.insert("start".into(), early_sample["start"].clone());
        e.insert("end".into(), early_sample["end"].clone());
    });
    run.refresh().await;
    same(&week(&run), &graphs_instances(&f));

    // Revert back to a plain Occurrence in Slice B: Slice A emits `@removed`, Slice B emits only
    // a live plain Occurrence (no `@removed`). Cut right after Slice A stages its `Step::Delta`
    // checkpoint, then restart the process (wiping `Memo`).
    f.fake.edit(&slice_b_id, |e| {
        e.insert("type".into(), "occurrence".into());
        e.insert("start".into(), slice_b_orig["start"].clone());
        e.insert("end".into(), slice_b_orig["end"].clone());
    });
    let cut = f.cut_after(1);
    run.engine().sync_calendar(run.account);
    tokio::time::timeout(std::time::Duration::from_secs(10), cut.notified())
        .await
        .expect("cut read did not arrive");
    run.stop().await;

    let cp = run
        .store()
        .calendar_checkpoint(run.account)
        .unwrap()
        .expect("mid-delta cut must checkpoint graph4 delta continuation");
    let cont = cp
        .continuation
        .as_ref()
        .expect("delta continuation saved after Slice A");
    assert!(
        cont.0.starts_with("graph4 ") && cont.0.contains("\"step\":\"delta\""),
        "{}",
        cont.0
    );

    // Reopen fresh Graph/engine (empty Memo): must expire cursor and run a clean snapshot instead
    // of committing Slice A's staged tombstone.
    let reads = f.reads().len();
    run.open().await;
    run.refreshed().await;
    assert!(
        f.reads()[reads..].contains(&Read::Snapshot),
        "mid-delta restart must expire cursor and run a fresh snapshot: {:?}",
        &f.reads()[reads..]
    );
    same(&week(&run), &graphs_instances(&f));
    run.refresh().await;
    same(&week(&run), &graphs_instances(&f));
    run.stop().await;
}

/// R2-2: moving an occurrence across a slice boundary as a live `Exception` under a replacement
/// Graph id while `@removed` arrives for the old Graph id in the other slice preserves the live
/// exception in both arrival orders (Slice A live new_id + Slice B `@removed` old_id, and reverse).
#[tokio::test]
async fn cross_slice_replaced_id_live_exception_stays_visible() {
    let f = GraphFixture::start().await;
    let from = today().checked_sub(330.days()).unwrap();
    let daily = timed(
        "daily",
        "Daily standup",
        "W. Europe Standard Time",
        from,
        Time::new(9, 0, 0, 0).unwrap(),
        15,
        json!({ "type": "daily", "interval": 1 }),
        json!({ "type": "noEnd" }),
    );
    f.fake.put_series(MAIN, daily, horizon());
    f.fake.state().find_count_limit = Some(400);

    let mut run = Run::start(&f).await;
    run.refreshed().await;
    assert!(run.cursor().unwrap().0.starts_with("graph4 "));
    same(&week(&run), &graphs_instances(&f));

    let mut ids: Vec<String> = f
        .fake
        .state()
        .events
        .keys()
        .filter(|id| id.starts_with("daily-"))
        .cloned()
        .collect();
    ids.sort();

    // Order 1 (R2-2 blocker): Slice B occurrence promoted to live Exception in Slice A under a
    // replacement Graph id while old id is deleted in Slice B.
    let early_sample = f.fake.event(&ids[25]).unwrap();
    let slice_b_id = ids[405].clone();
    let mut moved_early = f.fake.event(&slice_b_id).unwrap();
    moved_early["id"] = format!("{slice_b_id}-moved-a").into();
    moved_early["type"] = "exception".into();
    moved_early["subject"] = "Daily standup (moved early)".into();
    moved_early["start"] = early_sample["start"].clone();
    moved_early["end"] = early_sample["end"].clone();
    f.fake.put(MAIN, moved_early);
    f.fake.delete(&slice_b_id);

    let reads = f.reads().len();
    run.refresh().await;
    assert!(
        f.reads()[reads..].contains(&Read::Snapshot),
        "Slice A live exception + Slice B @removed(old_id) must expire cursor: {:?}",
        &f.reads()[reads..]
    );
    let shown = week(&run);
    assert!(
        shown
            .iter()
            .any(|(t, _, _)| t == "Daily standup (moved early)"),
        "live exception in Slice A must not be tombstoned by Slice B @removed"
    );
    same(&shown, &graphs_instances(&f));
    run.refresh().await;
    same(&week(&run), &graphs_instances(&f));

    // Order 2 (reverse): Slice A occurrence promoted to live Exception in Slice B under a
    // replacement Graph id while old id is deleted in Slice A.
    let late_sample = f.fake.event(&ids[420]).unwrap();
    let slice_a_id = ids[35].clone();
    let mut moved_late = f.fake.event(&slice_a_id).unwrap();
    moved_late["id"] = format!("{slice_a_id}-moved-b").into();
    moved_late["type"] = "exception".into();
    moved_late["subject"] = "Daily standup (moved late)".into();
    moved_late["start"] = late_sample["start"].clone();
    moved_late["end"] = late_sample["end"].clone();
    f.fake.put(MAIN, moved_late);
    f.fake.delete(&slice_a_id);

    run.refresh().await;
    let shown = week(&run);
    assert!(
        shown
            .iter()
            .any(|(t, _, _)| t == "Daily standup (moved late)"),
        "live exception in Slice B must supersede Slice A @removed"
    );
    same(&shown, &graphs_instances(&f));
    run.refresh().await;
    same(&week(&run), &graphs_instances(&f));
    run.stop().await;
}

/// R2-4 + R2-5: if Slice 2 of a multi-slice delta returns a `deltaLink` over `MAX_LINK_BYTES`
/// after Slice 1 already popped an occurrence from `Memo::members`, emit validation rejects the
/// page cleanly without corrupting Slice 2's `Memo`, the engine drops the staged delta and keeps
/// the old published cursor, and the next refresh invalidates `complete` so replaying Slice 1's
/// `@removed` triggers a fresh snapshot instead of silently dropping the cancellation.
#[tokio::test]
async fn oversized_multi_slice_delta_link_rejects_and_abandoned_round_replays_cleanly() {
    let f = GraphFixture::start().await;
    let from = today().checked_sub(330.days()).unwrap();
    let daily = timed(
        "daily",
        "Daily standup",
        "W. Europe Standard Time",
        from,
        Time::new(9, 0, 0, 0).unwrap(),
        15,
        json!({ "type": "daily", "interval": 1 }),
        json!({ "type": "noEnd" }),
    );
    f.fake.put_series(MAIN, daily, horizon());
    f.fake.state().find_count_limit = Some(400);

    let mut run = Run::start(&f).await;
    run.refreshed().await;
    assert!(run.cursor().unwrap().0.starts_with("graph4 "));
    let before = week(&run).len();
    same(&week(&run), &graphs_instances(&f));

    let mut ids: Vec<String> = f
        .fake
        .state()
        .events
        .keys()
        .filter(|id| id.starts_with("daily-"))
        .cloned()
        .collect();
    ids.sort();
    let day = |id: &str| {
        let d = &id[id.len() - 8..];
        format!("{}-{}-{}", &d[..4], &d[4..6], &d[6..])
    };

    // Cancel an occurrence in Slice 1, and pad Slice 2's deltaLink past MAX_LINK_BYTES so Slice 2
    // fails with Rejected (`find_count_limit`) after Slice 1 popped from `memo.members`.
    f.fake.cancel_occurrence("daily", &day(&ids[20]));
    f.fake.state().delta_link_pad = Some((1, 17 * 1024));
    run.refresh_to_end().await;
    assert!(
        run.store()
            .calendar_checkpoint(run.account)
            .unwrap()
            .is_none(),
        "Rejected on oversized link must release checkpoint"
    );
    assert_eq!(
        week(&run).len(),
        before,
        "abandoned delta must not publish Slice 1's staged cancellation yet"
    );

    // Next refresh replays from the old published cursor: because `clear_round` invalidated
    // `complete`, Slice 1's replayed `@removed` triggers a snapshot and removes the occurrence.
    let reads = f.reads().len();
    run.refresh().await;
    assert!(
        f.reads()[reads..].contains(&Read::Snapshot),
        "replaying abandoned round after member removal must resnapshot: {:?}",
        &f.reads()[reads..]
    );
    assert_eq!(week(&run).len(), before - 1);
    same(&week(&run), &graphs_instances(&f));
    run.stop().await;
}

/// In a 2-slice `graph4` calendar, if Slice A finishes Round 1 (`dA1`) and Slice B pauses
/// on a transient `503` (same process), then an occurrence moves from Slice A into Slice B
/// under a replacement Graph id before Slice B retries and completes Round 1 (`dB1`), Round 2's
/// delayed `@removed(old_id)` from Slice A must hit `Memo::member_ids` and return
/// `CursorExpired` -> fresh `Window` snapshot instead of permanently tombstoning the live
/// exception. Subsequent cancellation of `new_id` must still remove it cleanly.
#[tokio::test]
async fn cross_round_replaced_id_move_from_slice_a_to_slice_b_preserves_live_exception() {
    let f = GraphFixture::start().await;
    let from = today().checked_sub(330.days()).unwrap();
    let daily = timed(
        "daily",
        "Daily standup",
        "W. Europe Standard Time",
        from,
        Time::new(9, 0, 0, 0).unwrap(),
        15,
        json!({ "type": "daily", "interval": 1 }),
        json!({ "type": "noEnd" }),
    );
    f.fake.put_series(MAIN, daily, horizon());
    let early_ms = from
        .checked_add(10.days())
        .unwrap()
        .to_datetime(Time::new(11, 0, 0, 0).unwrap())
        .to_zoned(TimeZone::UTC)
        .unwrap()
        .timestamp()
        .as_millisecond();
    f.put("early-touch", "Early Touch", early_ms);
    // Split into 2 slices (Slice A and Slice B).
    f.fake.state().find_count_limit = Some(700);

    let mut run = Run::start(&f).await;
    run.refreshed().await;
    assert!(run.cursor().unwrap().0.starts_with("graph4 "));
    same(&week(&run), &graphs_instances(&f));

    let mut ids: Vec<String> = f
        .fake
        .state()
        .events
        .keys()
        .filter(|id| id.starts_with("daily-"))
        .cloned()
        .collect();
    ids.sort();

    // Round 1, part 1: Slice A sees an edit (staging `Step::Delta` with `dA1`), then Slice B
    // fails transiently with 503 in the same process.
    f.put("early-touch", "Early Touch (r1)", early_ms);
    f.fake.state().fail = Some((1, 1));
    let state = run.refresh_to_end().await;
    assert!(
        matches!(state, AccountState::Offline(Error::Server { .. })),
        "{state:?}"
    );
    assert!(
        run.store()
            .calendar_checkpoint(run.account)
            .unwrap()
            .is_some(),
        "transient 503 on Slice B keeps staged continuation at dA1"
    );

    // Between `dA1` and `dB1`: move a Slice A occurrence into Slice B under a replacement Graph
    // id while deleting the old Graph id.
    let slice_a_id = ids[25].clone();
    let late_sample = f.fake.event(&ids[ids.len() - 120]).unwrap();
    let new_id = format!("{slice_a_id}-cross-round-b");
    let mut moved = f.fake.event(&slice_a_id).unwrap();
    moved["id"] = new_id.clone().into();
    moved["type"] = "exception".into();
    moved["subject"] = "Daily standup (cross-round B)".into();
    moved["start"] = late_sample["start"].clone();
    moved["end"] = late_sample["end"].clone();
    f.fake.put(MAIN, moved);
    f.fake.delete(&slice_a_id);

    // Round 1, part 2 (retry): Slice B completes (`dB1`), sees live `new_id`, clears round sets,
    // and publishes `(dA1, dB1)`.
    run.refresh().await;
    let shown = week(&run);
    assert!(
        shown
            .iter()
            .any(|(t, _, _)| t == "Daily standup (cross-round B)"),
        "live exception must be visible after Round 1 finishes"
    );
    same(&shown, &graphs_instances(&f));

    // Round 2: Slice A (`dA1 -> dA2`) delivers delayed `@removed(old_id)`. Persistent
    // `Memo::member_ids` must expire the cursor and run a clean snapshot instead of tombstoning
    // the live exception.
    let reads = f.reads().len();
    run.refresh().await;
    assert!(
        f.reads()[reads..].contains(&Read::Snapshot),
        "delayed cross-round @removed(old_id) must expire cursor and resnapshot: {:?}",
        &f.reads()[reads..]
    );
    let shown = week(&run);
    assert!(
        shown
            .iter()
            .any(|(t, _, _)| t == "Daily standup (cross-round B)"),
        "live exception must survive Round 2 delayed @removed(old_id)"
    );
    same(&shown, &graphs_instances(&f));

    // Idle Round 3 keeps parity.
    run.refresh().await;
    same(&week(&run), &graphs_instances(&f));

    // Cancelling the replacement id `new_id` still removes the occurrence cleanly.
    f.fake.delete(&new_id);
    run.refresh().await;
    let shown = week(&run);
    assert!(
        !shown
            .iter()
            .any(|(t, _, _)| t == "Daily standup (cross-round B)"),
        "deleting replacement id new_id must remove the exception"
    );
    same(&shown, &graphs_instances(&f));
    run.stop().await;
}

/// Mirror cross-round order: a Slice B exception whose original `RECURRENCE-ID` belongs in Slice A
/// reverts to its plain `Occurrence` in Slice A between `dA1` and `dB1` (while Slice B pauses on a
/// transient 503 in the same process). Slice B emits `@removed` in Round 1 and finishes; Round 2's
/// Slice A delivers the live plain `Occurrence`. Persistent `Memo::removed_member_keys` must
/// expire the cursor and run a clean snapshot instead of leaving the occurrence permanently
/// tombstoned, while a later valid cancellation still removes it.
#[tokio::test]
async fn cross_round_reverted_slice_b_exception_to_slice_a_plain_occurrence_stays_visible() {
    let f = GraphFixture::start().await;
    let from = today().checked_sub(330.days()).unwrap();
    let daily = timed(
        "daily",
        "Daily standup",
        "W. Europe Standard Time",
        from,
        Time::new(9, 0, 0, 0).unwrap(),
        15,
        json!({ "type": "daily", "interval": 1 }),
        json!({ "type": "noEnd" }),
    );
    f.fake.put_series(MAIN, daily, horizon());
    let early_ms = from
        .checked_add(10.days())
        .unwrap()
        .to_datetime(Time::new(11, 0, 0, 0).unwrap())
        .to_zoned(TimeZone::UTC)
        .unwrap()
        .timestamp()
        .as_millisecond();
    f.put("early-touch", "Early Touch", early_ms);
    // Split into 2 slices (Slice A and Slice B).
    f.fake.state().find_count_limit = Some(700);

    let mut run = Run::start(&f).await;
    run.refreshed().await;
    assert!(run.cursor().unwrap().0.starts_with("graph4 "));
    same(&week(&run), &graphs_instances(&f));

    let mut ids: Vec<String> = f
        .fake
        .state()
        .events
        .keys()
        .filter(|id| id.starts_with("daily-"))
        .cloned()
        .collect();
    ids.sort();
    let day = |id: &str| {
        let d = &id[id.len() - 8..];
        format!("{}-{}-{}", &d[..4], &d[4..6], &d[6..])
    };

    // Move a Slice A occurrence into Slice B as an exception and sync cleanly.
    let slice_a_id = ids[25].clone();
    let slice_a_orig = f.fake.event(&slice_a_id).unwrap();
    let late_sample = f.fake.event(&ids[ids.len() - 120]).unwrap();
    f.fake.make_exception(&slice_a_id, |e| {
        e.insert("subject".into(), "Daily standup (moved to B)".into());
        e.insert("start".into(), late_sample["start"].clone());
        e.insert("end".into(), late_sample["end"].clone());
    });
    run.refresh().await;
    same(&week(&run), &graphs_instances(&f));

    // Round 1, part 1: Slice A sees an edit (staging `Step::Delta` with `dA1`), then Slice B fails
    // transiently with 503 in the same process.
    f.put("early-touch", "Early Touch (r1)", early_ms);
    f.fake.state().fail = Some((1, 1));
    let state = run.refresh_to_end().await;
    assert!(
        matches!(state, AccountState::Offline(Error::Server { .. })),
        "{state:?}"
    );
    assert!(
        run.store()
            .calendar_checkpoint(run.account)
            .unwrap()
            .is_some(),
        "transient 503 on Slice B keeps staged continuation at dA1"
    );

    // Between `dA1` and `dB1`: revert the Slice B exception back to its plain `Occurrence` in
    // Slice A (keeping its unchanged Graph id).
    f.fake.edit(&slice_a_id, |e| {
        e.insert("type".into(), "occurrence".into());
        e.insert("subject".into(), slice_a_orig["subject"].clone());
        e.insert("start".into(), slice_a_orig["start"].clone());
        e.insert("end".into(), slice_a_orig["end"].clone());
    });

    // Round 1, part 2 (retry): Slice B delivers `@removed(slice_a_id)`, writes the tombstone,
    // finishes Round 1 (`clear_round()`), and publishes `(dA1, dB1)`.
    run.refresh().await;

    // Round 2: Slice A (`dA1 -> dA2`) delivers the live plain `Occurrence`. Persistent
    // `Memo::removed_member_keys` must expire the cursor and resnapshot to clear the tombstone.
    let reads = f.reads().len();
    run.refresh().await;
    assert!(
        f.reads()[reads..].contains(&Read::Snapshot),
        "cross-round live plain occurrence after Slice B @removed must resnapshot: {:?}",
        &f.reads()[reads..]
    );
    same(&week(&run), &graphs_instances(&f));

    // Idle Round 3 keeps full parity.
    run.refresh().await;
    same(&week(&run), &graphs_instances(&f));

    // A later valid cancellation of the restored occurrence still removes it cleanly.
    let before = week(&run).len();
    f.fake.cancel_occurrence("daily", &day(&slice_a_id));
    run.refresh().await;
    assert_eq!(week(&run).len(), before - 1);
    same(&week(&run), &graphs_instances(&f));
    run.stop().await;
}
