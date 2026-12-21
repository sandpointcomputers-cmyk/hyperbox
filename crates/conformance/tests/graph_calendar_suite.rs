//! The calendar conformance suite on the Graph source and [`GraphFixture`], and the Graph cases
//! beyond it: the request shape, server instances, an event that does not read (no sweep), an
//! outage on every page, `syncStateNotFound`, a throttled page, a page link off Graph, and an
//! event moved out of the window, a tenant without consent, and the primary calendar alone.
use std::collections::BTreeMap;

use hyperbox_conformance::calendar_suite::{CalendarFixture, Read, Run};
use hyperbox_conformance::graph::{Expiry, series};
use hyperbox_conformance::graph_calendar::{GraphFixture, MAIN};
use std::time::Duration;

use hyperbox_core::contract::calendar::{CalendarSource, Occurrence};
use hyperbox_core::contract::store::Store;
use hyperbox_core::contract::{Blocked, Error};
use hyperbox_sync::{AccountState, calendar_window};
use serde_json::Value;

mod suite {
    hyperbox_conformance::calendar_suite!(
        hyperbox_conformance::graph_calendar::GraphFixture::start
    );
}

const DAY_MS: i64 = 86_400_000;

fn now_ms() -> i64 {
    jiff::Timestamp::now().as_millisecond()
}

fn titles(rows: &[(&str, &str)]) -> BTreeMap<String, String> {
    rows.iter()
        .map(|(uid, title)| (uid.to_string(), title.to_string()))
        .collect()
}

fn utc(ms: i64) -> String {
    jiff::Timestamp::from_millisecond(ms)
        .unwrap()
        .strftime("%Y-%m-%dT%H:%M:%S")
        .to_string()
}

fn is_server(state: &AccountState) -> bool {
    matches!(state, AccountState::Offline(Error::Server { .. }))
}

/// Every delta request goes to the primary calendar's `calendarView/delta` with immutable ids,
/// UTC times, plain-text bodies and pages of 50.
#[tokio::test]
async fn delta_requests_ask_for_immutable_ids_utc_and_pages_of_fifty() {
    let f = GraphFixture::start().await;
    f.put("a", "A", now_ms() + DAY_MS);
    let mut run = Run::start(&f).await;
    run.refreshed().await;
    run.refresh().await;
    let deltas: Vec<_> = f
        .fake
        .take_seen()
        .into_iter()
        .filter(|s| s.path.ends_with("/delta"))
        .collect();
    assert_eq!(deltas.len(), 2);
    for seen in &deltas {
        assert_eq!(seen.path, "/v1.0/me/calendarView/delta");
        for wanted in [
            r#"IdType="ImmutableId""#,
            r#"outlook.timezone="UTC""#,
            r#"outlook.body-content-type="text""#,
            "odata.maxpagesize=50",
        ] {
            assert!(seen.prefer.contains(wanted), "{}", seen.prefer);
        }
    }
    assert!(deltas[0].query.contains("startDateTime="));
    assert!(deltas[1].query.contains("deltatoken="));
    run.stop().await;
}

/// Occurrences of a series whose pattern does not convert (day 31) are kept as the
/// server's instances with their series; a cancelled occurrence leaves, and the others stay.
#[tokio::test]
async fn occurrences_are_server_instances_and_a_cancelled_one_leaves() {
    let f = GraphFixture::start().await;
    let now = now_ms();
    let starts: Vec<(String, String)> = (1..=2)
        .map(|n| {
            (
                utc(now + n * 7 * DAY_MS),
                utc(now + n * 7 * DAY_MS + 3_600_000),
            )
        })
        .collect();
    let starts: Vec<(&str, &str)> = starts
        .iter()
        .map(|(a, b)| (a.as_str(), b.as_str()))
        .collect();
    for mut event in series("s1", "Weekly", &starts) {
        if event["type"] == "seriesMaster" {
            event["recurrence"]["pattern"] =
                serde_json::json!({ "type": "absoluteMonthly", "dayOfMonth": 31 });
        }
        f.fake.put(MAIN, event);
    }
    let mut run = Run::start(&f).await;
    run.refreshed().await;
    assert_eq!(
        run.titles(),
        titles(&[("s1-o0", "Weekly"), ("s1-o1", "Weekly")])
    );
    for row in run.rows() {
        assert_eq!(row.details.occurrence, Occurrence::Instance);
        assert_eq!(row.details.series_id, "s1");
    }
    f.delete("s1-o1");
    run.refresh().await;
    assert_eq!(run.titles(), titles(&[("s1-o0", "Weekly")]));
    run.stop().await;
}

/// On Graph: a snapshot with an event it cannot read keeps that event's row and
/// sweeps nothing, so a deleted event stays until a snapshot reads every event.
#[tokio::test]
async fn a_snapshot_with_an_event_it_cannot_read_removes_nothing() {
    let f = GraphFixture::start().await;
    let now = now_ms();
    for uid in ["a", "b", "c"] {
        f.put(uid, &uid.to_uppercase(), now + DAY_MS);
    }
    let mut run = Run::start(&f).await;
    run.refreshed().await;
    let start = f.fake.event("b").unwrap()["start"].clone();
    f.fake.edit("b", |b| {
        b.insert("start".into(), Value::Null);
        b.insert("subject".into(), "B2".into());
    });
    f.delete("c");
    f.expire_cursors();
    run.refresh().await;
    assert_eq!(run.titles(), titles(&[("a", "A"), ("b", "B"), ("c", "C")]));

    f.fake.edit("b", |b| {
        b.insert("start".into(), start);
    });
    f.expire_cursors();
    run.refresh().await;
    assert_eq!(run.titles(), titles(&[("a", "A"), ("b", "B2")]));
    run.stop().await;
}

/// On Graph: when every page fails, the first fill ends as `Server`, never as an
/// empty calendar, and publishes no cursor; the next refresh fills it.
#[tokio::test]
async fn an_outage_on_every_page_is_server_and_never_an_empty_fill() {
    let f = GraphFixture::start().await;
    f.put("a", "A", now_ms() + DAY_MS);
    f.fail_after(0, 1000);
    let mut run = Run::start(&f).await;
    let state = run.refresh_state().await;
    assert!(is_server(&state), "{state:?}");
    assert!(run.cursor().is_none());
    assert!(run.titles().is_empty());

    f.fake.state().fail = None;
    run.refresh().await;
    assert_eq!(run.titles(), titles(&[("a", "A")]));
    run.stop().await;
}

/// The other expiry Graph sends: a 400 `syncStateNotFound` gives one snapshot.
#[tokio::test]
async fn sync_state_not_found_gives_one_snapshot() {
    let f = GraphFixture::start().await;
    let now = now_ms();
    f.put("a", "A", now + DAY_MS);
    f.put("b", "B", now + DAY_MS);
    let mut run = Run::start(&f).await;
    run.refreshed().await;
    f.fake.state().expiry = Expiry::SyncStateNotFound;
    f.delete("b");
    f.expire_cursors();
    let reads = f.reads().len();
    run.refresh().await;
    assert_eq!(&f.reads()[reads..], [Read::Delta, Read::Snapshot]);
    assert_eq!(run.titles(), titles(&[("a", "A")]));
    run.stop().await;
}

/// A 429 with `Retry-After` ends the refresh as `Server` with that wait and keeps the cursor;
/// the next refresh brings the change.
#[tokio::test]
async fn a_throttled_page_keeps_the_cursor_and_the_next_refresh_lands() {
    let f = GraphFixture::start().await;
    let now = now_ms();
    f.put("a", "A", now + DAY_MS);
    let mut run = Run::start(&f).await;
    run.refreshed().await;
    let before = run.cursor();
    f.put("b", "B", now + DAY_MS);
    f.fake.fault(429, Some("1"), Some("ApplicationThrottled"));
    let state = run.refresh_to_end().await;
    assert!(
        matches!(
            state,
            AccountState::Offline(Error::Server {
                retry_after: Some(1),
                ..
            })
        ),
        "{state:?}"
    );
    assert_eq!(run.cursor(), before);
    assert_eq!(run.titles(), titles(&[("a", "A")]));
    run.refresh().await;
    assert_eq!(run.titles(), titles(&[("a", "A"), ("b", "B")]));
    run.stop().await;
}

/// A `nextLink` on another host is never followed: the fill ends as `Server` after its first
/// page and publishes no cursor.
#[tokio::test]
async fn a_page_link_off_graph_is_never_followed() {
    let f = GraphFixture::start().await;
    let now = now_ms();
    f.page_size(1);
    f.put("a", "A", now + DAY_MS);
    f.put("b", "B", now + DAY_MS);
    f.fake.state().foreign_links = true;
    let mut run = Run::start(&f).await;
    let state = run.refresh_state().await;
    assert!(is_server(&state), "{state:?}");
    assert_eq!(f.reads(), [Read::Snapshot]);
    assert!(run.cursor().is_none());
    run.stop().await;
}

/// Graph says `@removed` for an event moved out of the window: its row leaves by its key.
#[tokio::test]
async fn an_event_moved_out_of_the_window_leaves() {
    let f = GraphFixture::start().await;
    let now = now_ms();
    let window = calendar_window(now).unwrap();
    f.put("a", "A", now + DAY_MS);
    f.put("b", "B", now + DAY_MS);
    let mut run = Run::start(&f).await;
    run.refreshed().await;
    f.put("b", "B", window.end_ms + 10 * DAY_MS);
    run.refresh().await;
    assert_eq!(run.titles(), titles(&[("a", "A")]));
    run.stop().await;
}

/// A work tenant that did not approve Hyperbox answers 403 `ErrorAccessDenied`: the calendar is
/// `Blocked` (contract v14d), keeps its rows, and a refresh asks Graph nothing until the
/// person retries the service.
#[tokio::test]
async fn a_tenant_without_consent_blocks_the_calendar_and_graph_is_not_asked_again() {
    let f = GraphFixture::start().await;
    f.put("a", "A", now_ms() + DAY_MS);
    let mut run = Run::start(&f).await;
    run.refreshed().await;
    f.fake.state().consent_missing = true;
    let state = run.refresh_to_end().await;
    assert_eq!(
        state,
        AccountState::Blocked {
            reason: Blocked::AdminConsent,
            help: None
        }
    );
    assert_eq!(run.titles(), titles(&[("a", "A")]));
    f.fake.take_seen();
    for _ in 0..3 {
        run.engine().sync_calendar(run.account);
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(f.fake.take_seen().is_empty());
    run.stop().await;
}

/// The primary calendar comes from `/me/calendar`, not from the list's `isDefaultCalendar`
/// flags: with no flag the calendar and its rows stay; with two, its events show once.
#[tokio::test]
async fn the_primary_calendar_does_not_depend_on_the_default_flags() {
    let f = GraphFixture::start().await;
    f.put("a", "A", now_ms() + DAY_MS);
    let mut run = Run::start(&f).await;
    run.refreshed().await;

    f.fake.state().default_flags = Some(Vec::new());
    let listed = CalendarSource::calendars(&f.graph()).await.unwrap();
    assert_eq!(
        listed
            .iter()
            .map(|c| c.remote_id.as_str())
            .collect::<Vec<_>>(),
        [MAIN]
    );
    run.refresh().await;
    assert_eq!(run.titles(), titles(&[("a", "A")]));

    f.fake.state().default_flags = Some(vec![MAIN.into(), "cal-shared".into()]);
    let listed = CalendarSource::calendars(&f.graph()).await.unwrap();
    assert_eq!(
        listed
            .iter()
            .map(|c| c.remote_id.as_str())
            .collect::<Vec<_>>(),
        [MAIN]
    );
    run.refresh().await;
    let rows = run.rows();
    assert_eq!(rows.len(), 1, "{rows:?}");
    run.stop().await;
}

/// `/me/calendar` fails: the refresh is `Server` and the stored calendar keeps its rows.
#[tokio::test]
async fn a_failed_primary_read_is_server_and_keeps_the_rows() {
    let f = GraphFixture::start().await;
    f.put("a", "A", now_ms() + DAY_MS);
    let mut run = Run::start(&f).await;
    run.refreshed().await;
    f.fake.fault(503, None, None);
    let state = run.refresh_to_end().await;
    assert!(is_server(&state), "{state:?}");
    assert_eq!(run.titles(), titles(&[("a", "A")]));
    run.stop().await;
}

/// `changes` for a calendar that is not the primary is refused before any delta read: the
/// primary's events can never be written into another calendar.
#[tokio::test]
async fn changes_of_another_calendar_are_refused_without_a_read() {
    let f = GraphFixture::start().await;
    f.put("a", "A", now_ms() + DAY_MS);
    let window = calendar_window(now_ms()).unwrap();
    let err = CalendarSource::changes(&f.graph(), "cal-shared", &window, None)
        .await
        .unwrap_err();
    assert!(matches!(err, Error::Rejected(_)), "{err:?}");
    assert!(f.reads().is_empty());
}

/// Exchange Online refuses a wide `calendarView/delta` window past 1,000 expanded items with
/// `500 ErrorExceededFindCountLimit`. The Graph source splits the window into narrower slices,
/// finishes initial sync, keeps every event across delta edits, cross-slice moves, deletions,
/// and restarts, and also recovers if a previously single-window cursor hits the limit later.
#[tokio::test]
async fn find_count_limit_splits_the_window_and_syncs_deltas_and_restarts() {
    let f = GraphFixture::start().await;
    let now = now_ms();
    let window = calendar_window(now).unwrap();
    // Spread 40 events evenly across the 37-month window so the whole window exceeds the limit
    // of 15, while narrower slices fit under it.
    let step = (window.end_ms - window.start_ms) / 42;
    let mut expected = BTreeMap::new();
    for n in 0..40 {
        let uid = format!("e{n:02}");
        let title = format!("Event {n:02}");
        let start = window.start_ms + (n as i64 + 1) * step;
        f.put(&uid, &title, start);
        expected.insert(uid, title);
    }
    f.fake.state().find_count_limit = Some(15);

    let mut run = Run::start(&f).await;
    run.refreshed().await;
    assert_eq!(run.titles(), expected);
    assert!(run.cursor().is_some());
    assert!(run.cursor().unwrap().0.starts_with("graph4 "));

    // Delta sync: edit early event, move late -> early, move early -> late, delete early event.
    let early_time = window.start_ms + 2 * step;
    let late_time = window.end_ms - 2 * step;
    f.put("e01", "Event 01 (edited)", early_time);
    expected.insert("e01".into(), "Event 01 (edited)".into());
    f.put("e38", "Event 38 (moved early)", early_time + DAY_MS);
    expected.insert("e38".into(), "Event 38 (moved early)".into());
    f.put("e02", "Event 02 (moved late)", late_time);
    expected.insert("e02".into(), "Event 02 (moved late)".into());
    f.delete("e03");
    expected.remove("e03");

    run.refresh().await;
    assert_eq!(run.titles(), expected);

    // After a restart, a removal falls back cleanly to a snapshot without losing live events.
    run.stop().await;
    f.delete("e37");
    expected.remove("e37");
    f.put("e04", "Event 04 (after restart)", early_time + 2 * DAY_MS);
    expected.insert("e04".into(), "Event 04 (after restart)".into());
    run.open().await;
    run.refreshed().await;
    assert_eq!(run.titles(), expected);

    // Interrupted multi-slice snapshot: cut AFTER at least one split slice page succeeds and is
    // checkpointed, assert the saved `graph4` continuation and unchanged published cursor, then
    // restart and verify final sweep.
    let before = run.cursor();
    f.expire_cursors();
    f.delete("e05");
    expected.remove("e05");
    // Read 0: expired 410 delta; Read 1: full window (500); Read 2: first half (500);
    // Read 3: first quarter (200, staged as graph4 window continuation); Read 4: held.
    let cut = f.cut_after(4);
    run.engine().sync_calendar(run.account);
    tokio::time::timeout(Duration::from_secs(10), cut.notified())
        .await
        .expect("cut read did not arrive");
    run.stop().await;
    let cp = run
        .store()
        .calendar_checkpoint(run.account)
        .unwrap()
        .expect("split snapshot must checkpoint its graph4 continuation");
    let cont = cp
        .continuation
        .as_ref()
        .expect("continuation staged after first split slice");
    assert!(
        cont.0.starts_with("graph4 ") && cont.0.contains("\"step\":\"window\""),
        "{}",
        cont.0
    );
    assert_eq!(
        run.cursor(),
        before,
        "cut snapshot keeps previous published cursor"
    );
    assert!(
        run.titles().contains_key("e05"),
        "cut snapshot publishes nothing"
    );
    run.open().await;
    run.refreshed().await;
    assert_eq!(run.titles(), expected);
    assert!(run.cursor().is_some() && run.cursor() != before);
    assert!(
        run.store()
            .calendar_checkpoint(run.account)
            .unwrap()
            .is_none(),
        "completed snapshot clears checkpoint"
    );
    run.stop().await;
}

/// A calendar that originally synced with a single-window `graph3` cursor later grows past
/// `ErrorExceededFindCountLimit` (even with a single new event): the next delta recovers
/// automatically by splitting.
#[tokio::test]
async fn single_window_cursor_splits_when_calendar_grows_past_find_count_limit() {
    let f = GraphFixture::start().await;
    let now = now_ms();
    let window = calendar_window(now).unwrap();
    let step = (window.end_ms - window.start_ms) / 14;
    let mut expected = BTreeMap::new();
    for n in 0..10 {
        let uid = format!("g{n:02}");
        let title = format!("Seed {n:02}");
        f.put(&uid, &title, window.start_ms + (n as i64 + 1) * step);
        expected.insert(uid, title);
    }
    let mut run = Run::start(&f).await;
    run.refreshed().await;
    assert!(run.cursor().unwrap().0.starts_with("graph3 "));

    // Adding a single event pushes the expanded view past 10 while delta changes == 1.
    f.put("g10", "Grew 10", window.start_ms + 11 * step);
    expected.insert("g10".into(), "Grew 10".into());
    f.fake.state().find_count_limit = Some(10);

    run.refresh().await;
    assert_eq!(run.titles(), expected);
    assert!(run.cursor().unwrap().0.starts_with("graph4 "));
    run.stop().await;
}

/// M4: a later slice of an existing `graph4` `Done` cursor grows past `find_count_limit` after
/// slice 1 already staged -> `CursorExpired` drops staged slice 1 and runs a clean snapshot.
#[tokio::test]
async fn later_slice_growth_past_find_count_limit_restarts_cleanly() {
    let f = GraphFixture::start().await;
    let now = now_ms();
    let window = calendar_window(now).unwrap();
    let mid = window.start_ms + (window.end_ms - window.start_ms) / 2;
    let mut expected = BTreeMap::new();
    // 4 events in first half, 4 in second half; limit = 5 splits into 2 slices.
    for n in 0..4 {
        let uid = format!("a{n}");
        f.put(&uid, &uid, window.start_ms + (n + 1) * 30 * DAY_MS);
        expected.insert(uid.clone(), uid);
    }
    for n in 0..4 {
        let uid = format!("b{n}");
        f.put(&uid, &uid, mid + (n + 1) * 30 * DAY_MS);
        expected.insert(uid.clone(), uid);
    }
    f.fake.state().find_count_limit = Some(5);

    let mut run = Run::start(&f).await;
    run.refreshed().await;
    assert!(run.cursor().unwrap().0.starts_with("graph4 "));
    assert_eq!(run.titles(), expected);

    // Edit in slice 1 (so slice 1 stages a delta change), and grow slice 2 past limit 5.
    f.put("a0", "a0-edited", window.start_ms + 30 * DAY_MS);
    expected.insert("a0".into(), "a0-edited".into());
    for n in 4..6 {
        let uid = format!("b{n}");
        f.put(&uid, &uid, mid + (n + 1) * 40 * DAY_MS);
        expected.insert(uid.clone(), uid);
    }
    let reads = f.reads().len();
    run.refresh().await;
    let after = &f.reads()[reads..];
    assert!(
        after.contains(&Read::Delta) && after.contains(&Read::Snapshot),
        "later-slice limit must expire cursor and resnapshot: {after:?}"
    );
    assert_eq!(run.titles(), expected);
    assert!(
        run.store()
            .calendar_checkpoint(run.account)
            .unwrap()
            .is_none()
    );
    run.stop().await;
}

/// M1: `$skiptoken` hitting `ErrorExceededFindCountLimit` returns `CursorExpired` (restarts once
/// and succeeds), and an unsplittable later slice returns `Rejected` (clears the staged
/// checkpoint so subsequent refreshes are never wedged).
#[tokio::test]
async fn skiptoken_limit_recovers_and_unsplittable_later_slice_clears_checkpoint() {
    let f = GraphFixture::start().await;
    let now = now_ms();
    let window = calendar_window(now).unwrap();
    let mid = window.start_ms + (window.end_ms - window.start_ms) / 2;
    let mut expected = BTreeMap::new();
    for n in 0..4 {
        let uid = format!("e{n}");
        f.put(&uid, &uid, window.start_ms + (n + 1) * 20 * DAY_MS);
        expected.insert(uid.clone(), uid);
    }
    f.page_size(2);
    f.fake.state().fail_next_skiptoken_find_count_limit = true;

    let mut run = Run::start(&f).await;
    run.refreshed().await;
    assert_eq!(run.titles(), expected);
    assert!(
        run.store()
            .calendar_checkpoint(run.account)
            .unwrap()
            .is_none()
    );

    // Now put 2 events in the same 10-minute slot in the second half and set limit = 1:
    // the first slice stages cleanly, then the dense slot exhausts MIN_SLICE_SECS -> Rejected,
    // clearing the checkpoint instead of wedging forever.
    f.fake.state().max_page = None;
    f.put("dense1", "Dense 1", mid + 10 * DAY_MS);
    f.put("dense2", "Dense 2", mid + 10 * DAY_MS + 60_000);
    f.expire_cursors();
    f.fake.state().find_count_limit = Some(1);

    run.refresh_to_end().await;
    assert!(
        run.store()
            .calendar_checkpoint(run.account)
            .unwrap()
            .is_none(),
        "unsplittable later slice must release staged checkpoint"
    );

    // Once the dense conflict is resolved, the next refresh succeeds cleanly without wedging.
    f.delete("dense2");
    f.fake.state().find_count_limit = Some(10);
    expected.insert("dense1".into(), "Dense 1".into());
    run.refresh().await;
    assert_eq!(run.titles(), expected);
    run.stop().await;
}

/// M7: in a multi-slice delta where one slice spans multiple `$skiptoken` pages, an event seen
/// live on page 1 of a slice and `@removed` on page 2 of the SAME slice is removed (not dropped
/// as an earlier-slice live id).
#[tokio::test]
async fn same_slice_later_page_removal_wins_in_multi_slice_delta() {
    let f = GraphFixture::start().await;
    let now = now_ms();
    let window = calendar_window(now).unwrap();
    let mid = window.start_ms + (window.end_ms - window.start_ms) / 2;
    let mut expected = BTreeMap::new();
    for n in 0..4 {
        let uid = format!("a{n}");
        f.put(&uid, &uid, window.start_ms + (n + 1) * 30 * DAY_MS);
        expected.insert(uid.clone(), uid);
    }
    for n in 0..4 {
        let uid = format!("b{n}");
        f.put(&uid, &uid, mid + (n + 1) * 30 * DAY_MS);
        expected.insert(uid.clone(), uid);
    }
    f.fake.state().find_count_limit = Some(5);

    let mut run = Run::start(&f).await;
    run.refreshed().await;
    assert!(run.cursor().unwrap().0.starts_with("graph4 "));

    // Slice 1 delta has live `a0` on page 1 and `@removed` `a0` on page 2 (same slice!).
    f.page_size(1);
    f.put("a0", "a0-temp", window.start_ms + 30 * DAY_MS);
    f.fake
        .state()
        .next_delta_extra
        .push(serde_json::json!({ "id": "a0", "@removed": { "reason": "deleted" } }));
    expected.remove("a0");

    run.refresh().await;
    assert_eq!(run.titles(), expected);
    run.stop().await;
}

/// When empty finished slices `1..k` are coalesced inside `Graph::read` and slice `k+1` fails
/// transiently (`503`) or hits `ErrorExceededFindCountLimit`, no partial checkpoint is left
/// behind: a transient error retries from the unchanged published cursor, while `CursorExpired`
/// starts a fresh snapshot cleanly with zero event loss.
#[tokio::test]
async fn empty_coalesced_delta_slices_recover_cleanly_when_later_slice_fails() {
    let f = GraphFixture::start().await;
    let now = now_ms();
    let window = calendar_window(now).unwrap();
    let total = window.end_ms - window.start_ms;
    let quarter = total / 4;
    let mut expected = BTreeMap::new();
    // Seed 4 slices with 4, 4, 4, and 6 events at limit 6 (18 total -> 4 quarter slices).
    for (q, count) in [(0_i64, 4_i64), (1, 4), (2, 4), (3, 6)] {
        let base = window.start_ms + q * quarter;
        for n in 0..count {
            let uid = format!("q{q}-{n}");
            let at = base + ((n + 1) * quarter) / (count + 1);
            f.put(&uid, &uid, at);
            expected.insert(uid.clone(), uid);
        }
    }
    f.fake.state().find_count_limit = Some(6);

    let mut run = Run::start(&f).await;
    run.refreshed().await;
    let published = run.cursor().unwrap();
    assert!(published.0.starts_with("graph4 "));
    assert_eq!(run.titles(), expected);

    // Phase 1: edit only an event in Slice 4 (Slices 1..3 are empty and coalesce inside `read()`),
    // and fail Slice 4 (the 4th delta read) with a transient 503.
    let late_at = window.start_ms + 3 * quarter + (6 * quarter) / 7;
    f.put("q3-5", "q3-5-edited", late_at);
    expected.insert("q3-5".into(), "q3-5-edited".into());
    f.fake.state().fail = Some((3, 1));

    let state = run.refresh_to_end().await;
    assert!(
        matches!(state, AccountState::Offline(Error::Server { .. })),
        "{state:?}"
    );
    assert!(
        run.store()
            .calendar_checkpoint(run.account)
            .unwrap()
            .is_none(),
        "coalesced empty slices leave no partial checkpoint on slice k+1 503"
    );
    assert_eq!(
        run.cursor().unwrap(),
        published,
        "published cursor must stay unchanged after slice k+1 503"
    );

    // Retry starts from the unchanged published cursor with `Read::Delta` and applies Slice 4.
    let reads = f.reads().len();
    run.refresh().await;
    assert_eq!(f.reads()[reads], Read::Delta);
    assert_eq!(run.titles(), expected);

    // Phase 2: lower limit to 5 without adding unseen events so Slices 1..3 (4 events each) are
    // genuinely empty and coalesce inside `read()`, then Slice 4 (6 events > 5) hits
    // `ErrorExceededFindCountLimit` -> `CursorExpired` -> fresh snapshot.
    f.fake.state().find_count_limit = Some(5);
    let reads = f.reads().len();
    run.refresh().await;
    let after = &f.reads()[reads..];
    assert_eq!(
        &after[..5],
        &[
            Read::Delta,
            Read::Delta,
            Read::Delta,
            Read::Delta,
            Read::Snapshot,
        ],
        "Slices 1..3 must coalesce empty deltas before Slice 4 triggers Snapshot: {after:?}"
    );
    assert_eq!(run.titles(), expected);
    assert!(
        run.store()
            .calendar_checkpoint(run.account)
            .unwrap()
            .is_none()
    );
    run.stop().await;
}
