use std::collections::{BTreeSet, HashMap, HashSet};

use hyperbox_conformance::graph::{Expiry, FakeGraph, series, single};
use hyperbox_graph::{Coverage, Cursor, Error, Event, EventType, Graph, Known, Page, Result, Span};

use crate::{MAIN, client};

/// A year back and two ahead of 2026-11-18 (ADR 0011).
fn window() -> Span {
    Span {
        start: "2025-11-18T00:00:00Z".parse().unwrap(),
        end: "2028-11-18T00:00:00Z".parse().unwrap(),
    }
}

/// What a caller stores: the instances, the masters and the cursor, each page in one
/// transaction; a `Window` run sweeps after its last page.
#[derive(Default)]
struct Store {
    events: HashMap<String, Event>,
    masters: HashMap<String, Event>,
    cursor: Option<Cursor>,
}

impl Store {
    fn known(&self) -> HashMap<String, Known> {
        self.events
            .iter()
            .filter_map(|(id, e)| {
                let known = Known {
                    span: e.span()?,
                    series: e.series_master_id.clone(),
                };
                Some((id.clone(), known))
            })
            .collect()
    }

    fn ids(&self) -> BTreeSet<&str> {
        self.events.keys().map(String::as_str).collect()
    }

    fn subject(&self, id: &str) -> &str {
        self.events[id].subject.as_deref().unwrap()
    }
}

/// One run, each page applied as it comes.
async fn sync(graph: &Graph, store: &mut Store, window: Span) -> Result<Coverage> {
    let known = store.known();
    let mut run = graph.changes(MAIN, window, store.cursor.as_ref(), &known)?;
    let mut seen = HashSet::new();
    while let Some(page) = run.next().await? {
        let last = page.cursor.is_some();
        apply(store, page, &mut seen);
        if last && run.coverage() == Coverage::Window {
            store.events.retain(|id, _| seen.contains(id));
        }
    }
    Ok(run.coverage())
}

fn apply(store: &mut Store, page: Page, seen: &mut HashSet<String>) {
    for event in page.events {
        seen.insert(event.id.clone());
        store.events.insert(event.id.clone(), event);
    }
    for master in page.masters {
        store.masters.insert(master.id.clone(), master);
    }
    for id in page.removed {
        store.events.remove(&id);
        store.masters.remove(&id);
    }
    if let Some(cursor) = page.cursor {
        store.cursor = Some(cursor);
    }
}

fn many(fake: &FakeGraph, n: usize) {
    for i in 0..n {
        let day = 1 + i % 28;
        fake.put(
            MAIN,
            single(
                &format!("e{i:03}"),
                &format!("Event {i}"),
                &format!("2026-12-{day:02}T09:00:00"),
                &format!("2026-12-{day:02}T10:00:00"),
            ),
        );
    }
}

fn expired(err: &Error) -> bool {
    matches!(err, Error::CursorExpired(_))
}

#[tokio::test]
async fn first_fill_gives_the_window_its_series_masters_and_immutable_ids() {
    let fake = FakeGraph::start().await;
    fake.put(
        MAIN,
        single(
            "e1",
            "Dentist",
            "2026-11-20T09:00:00",
            "2026-11-20T10:00:00",
        ),
    );
    fake.put(
        MAIN,
        single(
            "old",
            "Long ago",
            "2020-01-10T09:00:00",
            "2020-01-10T10:00:00",
        ),
    );
    for event in series(
        "s1",
        "Standup",
        &[
            ("2026-11-20T08:00:00", "2026-11-20T08:15:00"),
            ("2026-11-27T08:00:00", "2026-11-27T08:15:00"),
        ],
    ) {
        fake.put(MAIN, event);
    }
    let graph = client(&fake);
    let mut store = Store::default();

    let coverage = sync(&graph, &mut store, window()).await.unwrap();

    assert_eq!(coverage, Coverage::Window);
    assert_eq!(store.ids(), BTreeSet::from(["e1", "s1-o0", "s1-o1"]));
    let occurrence = &store.events["s1-o1"];
    assert_eq!(occurrence.kind, EventType::Occurrence);
    assert_eq!(occurrence.series_master_id.as_deref(), Some("s1"));
    assert_eq!(
        occurrence.original_start.as_deref(),
        Some("2026-11-27T08:00:00Z")
    );
    assert_eq!(
        occurrence.original_start_time_zone.as_deref(),
        Some("W. Europe Standard Time")
    );
    let master = &store.masters["s1"];
    assert_eq!(master.kind, EventType::SeriesMaster);
    assert!(master.recurrence.is_some());
    assert!(store.cursor.is_some());
    let seen = fake.take_seen();
    let masters: Vec<_> = seen
        .iter()
        .filter(|s| s.path.ends_with("/me/calendars/cal-main/events/s1"))
        .collect();
    assert_eq!(masters.len(), 1, "one GET per series");
    assert!(masters[0].query.contains("cancelledOccurrences"));
    assert!(masters[0].query.contains("exceptionOccurrences"));
    for request in &seen {
        assert!(
            request.prefer.contains(r#"IdType="ImmutableId""#),
            "{request:?}"
        );
        assert!(
            request.prefer.contains(r#"outlook.timezone="UTC""#),
            "{request:?}"
        );
    }
    assert!(seen[0].prefer.contains("odata.maxpagesize=50"));
}

#[tokio::test]
async fn only_the_last_page_gives_the_cursor() {
    let fake = FakeGraph::start().await;
    many(&fake, 120);
    let graph = client(&fake);
    let known = HashMap::new();

    let mut run = graph.changes(MAIN, window(), None, &known).unwrap();
    let mut pages = Vec::new();
    while let Some(page) = run.next().await.unwrap() {
        pages.push((page.events.len(), page.cursor.is_some()));
    }

    assert_eq!(pages, [(50, false), (50, false), (20, true)]);
}

#[tokio::test]
async fn a_delta_gives_changes_and_removals() {
    let fake = FakeGraph::start().await;
    fake.put(
        MAIN,
        single(
            "e1",
            "Dentist",
            "2026-11-20T09:00:00",
            "2026-11-20T10:00:00",
        ),
    );
    fake.put(
        MAIN,
        single("e2", "Lunch", "2026-11-21T12:00:00", "2026-11-21T13:00:00"),
    );
    let graph = client(&fake);
    let mut store = Store::default();
    sync(&graph, &mut store, window()).await.unwrap();

    fake.edit("e1", |e| {
        e.insert("subject".into(), "Dentist (moved)".into());
    });
    fake.delete("e2");
    fake.put(
        MAIN,
        single("e3", "Gym", "2026-11-22T18:00:00", "2026-11-22T19:00:00"),
    );
    let coverage = sync(&graph, &mut store, window()).await.unwrap();

    assert_eq!(coverage, Coverage::Delta);
    assert_eq!(store.ids(), BTreeSet::from(["e1", "e3"]));
    assert_eq!(store.subject("e1"), "Dentist (moved)");
    let seen = fake.take_seen();
    let last = seen
        .iter()
        .rev()
        .find(|s| s.path.ends_with("/delta"))
        .unwrap();
    assert!(last.query.contains("$deltatoken="), "{last:?}");
}

#[tokio::test]
async fn a_removal_counts_only_inside_the_window() {
    let fake = FakeGraph::start().await;
    fake.put(
        MAIN,
        single(
            "inside",
            "Dentist",
            "2026-11-20T09:00:00",
            "2026-11-20T10:00:00",
        ),
    );
    fake.put(
        MAIN,
        single(
            "moves",
            "Review",
            "2026-11-23T09:00:00",
            "2026-11-23T10:00:00",
        ),
    );
    fake.put(
        MAIN,
        single("far", "Trip", "2030-05-01T09:00:00", "2030-05-01T10:00:00"),
    );
    let graph = client(&fake);
    let mut store = Store::default();
    sync(&graph, &mut store, window()).await.unwrap();
    // An event the caller keeps from an older, wider window.
    let far = graph.event(MAIN, "far").await.unwrap().unwrap();
    store.events.insert(far.id.clone(), far);

    fake.delete("inside");
    fake.delete("far");
    fake.edit("moves", |e| {
        e.insert(
            "start".into(),
            serde_json::json!({ "dateTime": "2031-01-01T09:00:00.0000000", "timeZone": "UTC" }),
        );
        e.insert(
            "end".into(),
            serde_json::json!({ "dateTime": "2031-01-01T10:00:00.0000000", "timeZone": "UTC" }),
        );
    });
    fake.put(
        MAIN,
        single(
            "never",
            "Elsewhere",
            "2032-01-01T09:00:00",
            "2032-01-01T10:00:00",
        ),
    );
    let known = store.known();
    let mut run = graph
        .changes(MAIN, window(), store.cursor.as_ref(), &known)
        .unwrap();
    let mut removed = BTreeSet::new();
    while let Some(page) = run.next().await.unwrap() {
        removed.extend(page.removed);
    }

    // Graph names all four under @removed; "far" and "never" are outside the window.
    assert_eq!(removed, BTreeSet::from(["inside".into(), "moves".into()]));
}

#[tokio::test]
async fn an_expired_delta_link_is_cursor_expired_and_a_new_fill_recovers() {
    for expiry in [Expiry::Gone, Expiry::SyncStateNotFound] {
        let fake = FakeGraph::start().await;
        fake.state().expiry = expiry;
        fake.put(
            MAIN,
            single(
                "e1",
                "Dentist",
                "2026-11-20T09:00:00",
                "2026-11-20T10:00:00",
            ),
        );
        let graph = client(&fake);
        let mut store = Store::default();
        sync(&graph, &mut store, window()).await.unwrap();

        fake.expire_delta_links();
        let err = sync(&graph, &mut store, window()).await.unwrap_err();
        assert!(expired(&err), "{expiry:?}: {err:?}");

        store.cursor = None;
        assert_eq!(
            sync(&graph, &mut store, window()).await.unwrap(),
            Coverage::Window
        );
        assert_eq!(store.ids(), BTreeSet::from(["e1"]));
    }
}

#[tokio::test]
async fn a_cut_run_commits_no_cursor_and_the_next_run_sees_every_change() {
    let fake = FakeGraph::start().await;
    fake.put(
        MAIN,
        single(
            "e1",
            "Dentist",
            "2026-11-20T09:00:00",
            "2026-11-20T10:00:00",
        ),
    );
    let graph = client(&fake);
    let mut store = Store::default();
    sync(&graph, &mut store, window()).await.unwrap();
    let before = store.cursor.clone().unwrap();
    many(&fake, 120);
    fake.delete("e1");

    let known = store.known();
    let mut run = graph
        .changes(MAIN, window(), Some(&before), &known)
        .unwrap();
    let first = run.next().await.unwrap().unwrap();
    assert!(first.cursor.is_none());
    apply(&mut store, first, &mut HashSet::new());
    fake.fault(503, None, None);
    let err = run.next().await.unwrap_err();
    assert!(matches!(err, Error::Server { .. }), "{err:?}");
    assert!(
        run.next().await.unwrap().is_none(),
        "the run ends after an error"
    );
    assert_eq!(store.cursor.as_ref(), Some(&before));

    let coverage = sync(&graph, &mut store, window()).await.unwrap();
    assert_eq!(coverage, Coverage::Delta);
    assert_eq!(store.events.len(), 120);
    assert!(!store.events.contains_key("e1"));
    assert_ne!(store.cursor.as_ref(), Some(&before));
}

#[tokio::test]
async fn another_window_starts_a_new_round() {
    let fake = FakeGraph::start().await;
    fake.put(
        MAIN,
        single(
            "e1",
            "Dentist",
            "2026-11-20T09:00:00",
            "2026-11-20T10:00:00",
        ),
    );
    fake.put(
        MAIN,
        single("e2", "Later", "2029-03-01T09:00:00", "2029-03-01T10:00:00"),
    );
    let graph = client(&fake);
    let mut store = Store::default();
    sync(&graph, &mut store, window()).await.unwrap();
    assert_eq!(store.ids(), BTreeSet::from(["e1"]));

    let moved = Span {
        start: "2026-11-18T00:00:00Z".parse().unwrap(),
        end: "2029-11-18T00:00:00Z".parse().unwrap(),
    };
    let coverage = sync(&graph, &mut store, moved).await.unwrap();

    assert_eq!(coverage, Coverage::Window);
    assert_eq!(store.ids(), BTreeSet::from(["e1", "e2"]));
    let seen = fake.take_seen();
    let last = seen
        .iter()
        .rev()
        .find(|s| s.path.ends_with("/delta"))
        .unwrap();
    assert!(last.query.contains("startDateTime=2026-11-18"), "{last:?}");
}

/// A weekly standup on three Fridays of November 2026: master `s1`, occurrences `s1-o0..2`.
fn standup(fake: &FakeGraph) {
    for event in series(
        "s1",
        "Standup",
        &[
            ("2026-11-13T08:00:00", "2026-11-13T08:15:00"),
            ("2026-11-20T08:00:00", "2026-11-20T08:15:00"),
            ("2026-11-27T08:00:00", "2026-11-27T08:15:00"),
        ],
    ) {
        fake.put(MAIN, event);
    }
}

#[tokio::test]
async fn a_removed_occurrence_reads_its_master_again() {
    let fake = FakeGraph::start().await;
    standup(&fake);
    let graph = client(&fake);
    let mut store = Store::default();
    sync(&graph, &mut store, window()).await.unwrap();
    assert!(store.masters["s1"].cancelled_occurrences.is_empty());

    // Cancelling one occurrence: Graph names only the occurrence, and the master changes.
    fake.delete("s1-o1");
    fake.edit("s1", |m| {
        m.insert(
            "cancelledOccurrences".into(),
            serde_json::json!(["occ-2026-11-20"]),
        );
    });
    sync(&graph, &mut store, window()).await.unwrap();

    assert_eq!(store.ids(), BTreeSet::from(["s1-o0", "s1-o2"]));
    assert_eq!(
        store.masters["s1"].cancelled_occurrences,
        ["occ-2026-11-20"]
    );
}

#[tokio::test]
async fn a_deleted_series_leaves_no_master() {
    let fake = FakeGraph::start().await;
    standup(&fake);
    let graph = client(&fake);
    let mut store = Store::default();
    sync(&graph, &mut store, window()).await.unwrap();
    assert!(store.masters.contains_key("s1"));

    for id in ["s1", "s1-o0", "s1-o1", "s1-o2"] {
        fake.delete(id);
    }
    fake.take_seen();
    sync(&graph, &mut store, window()).await.unwrap();

    assert!(store.events.is_empty());
    assert!(store.masters.is_empty());
    let masters = fake
        .take_seen()
        .iter()
        .filter(|s| s.path.ends_with("/events/s1"))
        .count();
    assert_eq!(masters, 1, "Graph is asked; its 404 removes the master");
}

#[tokio::test]
async fn a_master_with_an_occurrence_outside_the_window_stays() {
    let fake = FakeGraph::start().await;
    for event in series(
        "s9",
        "Review",
        &[
            ("2024-03-01T09:00:00", "2024-03-01T10:00:00"),
            ("2026-11-20T09:00:00", "2026-11-20T10:00:00"),
        ],
    ) {
        fake.put(MAIN, event);
    }
    let graph = client(&fake);
    let mut store = Store::default();
    sync(&graph, &mut store, window()).await.unwrap();
    assert_eq!(store.ids(), BTreeSet::from(["s9-o1"]));

    // The person cancels the one occurrence inside the window; the series goes on.
    fake.delete("s9-o1");
    sync(&graph, &mut store, window()).await.unwrap();

    assert!(store.events.is_empty());
    assert!(store.masters.contains_key("s9"));
}

#[tokio::test]
async fn a_series_edit_split_across_pages_never_removes_the_master() {
    let fake = FakeGraph::start().await;
    standup(&fake);
    let graph = client(&fake);
    let mut store = Store::default();
    sync(&graph, &mut store, window()).await.unwrap();

    // 47 other changes and the 3 old occurrences fill page 1 (50); the new ones are on page 2.
    many(&fake, 47);
    for id in ["s1-o0", "s1-o1", "s1-o2"] {
        fake.delete(id);
    }
    for (n, mut occurrence) in series(
        "s1",
        "Standup (moved)",
        &[
            ("2026-11-13T09:00:00", "2026-11-13T09:15:00"),
            ("2026-11-20T09:00:00", "2026-11-20T09:15:00"),
            ("2026-11-27T09:00:00", "2026-11-27T09:15:00"),
        ],
    )
    .into_iter()
    .skip(1)
    .enumerate()
    {
        occurrence["id"] = format!("s1-p{n}").into();
        fake.put(MAIN, occurrence);
    }
    let known = store.known();
    let mut run = graph
        .changes(MAIN, window(), store.cursor.as_ref(), &known)
        .unwrap();
    let mut pages = Vec::new();
    while let Some(page) = run.next().await.unwrap() {
        pages.push(page);
    }

    assert_eq!(pages.len(), 2);
    assert_eq!(pages[0].removed.len(), 3, "the old occurrences, on page 1");
    assert_eq!(pages[1].events.len(), 3, "the new occurrences, on page 2");
    for page in &pages {
        assert!(!page.removed.contains(&"s1".to_owned()), "the master stays");
    }
}

#[tokio::test]
async fn a_master_graph_says_is_gone_is_removed() {
    let fake = FakeGraph::start().await;
    standup(&fake);
    let graph = client(&fake);
    let mut store = Store::default();
    sync(&graph, &mut store, window()).await.unwrap();

    // The master is gone, and the delta names only one of its occurrences so far.
    fake.delete("s1");
    fake.delete("s1-o2");
    sync(&graph, &mut store, window()).await.unwrap();

    assert!(store.masters.is_empty());
    assert_eq!(store.ids(), BTreeSet::from(["s1-o0", "s1-o1"]));
}

#[tokio::test]
async fn a_master_graph_refuses_leaves_its_instances_and_is_not_blocked() {
    let fake = FakeGraph::start().await;
    standup(&fake);
    fake.state().hidden.insert("s1".into());
    let graph = client(&fake);
    let mut store = Store::default();

    sync(&graph, &mut store, window()).await.unwrap();

    assert_eq!(store.ids(), BTreeSet::from(["s1-o0", "s1-o1", "s1-o2"]));
    assert!(store.masters.is_empty());
}

#[tokio::test]
async fn a_page_over_the_limit_is_asked_for_again_smaller() {
    let fake = FakeGraph::start().await;
    many(&fake, 40);
    let graph = client(&fake).with_page_limit(page_bytes(&fake, 20));

    let mut store = Store::default();
    sync(&graph, &mut store, window()).await.unwrap();

    assert_eq!(store.events.len(), 40);
    let sizes: Vec<_> = fake
        .take_seen()
        .iter()
        .filter(|s| s.path.ends_with("/delta"))
        .map(|s| s.prefer.rsplit('=').next().unwrap().to_owned())
        .collect();
    assert_eq!(sizes[..3], ["50", "25", "12"]);
    assert!(sizes[3..].iter().all(|s| s == "12"), "{sizes:?}");
}

#[tokio::test]
async fn a_page_over_the_limit_at_the_smallest_size_is_rejected() {
    let fake = FakeGraph::start().await;
    many(&fake, 1);
    let graph = client(&fake).with_page_limit(100);

    let err = sync(&graph, &mut Store::default(), window())
        .await
        .unwrap_err();

    assert!(matches!(err, Error::Rejected(_)), "{err:?}");
    let tries = fake
        .take_seen()
        .iter()
        .filter(|s| s.path.ends_with("/delta"))
        .count();
    assert_eq!(tries, 4, "50, 25, 12, 10 events, then no more");
}

/// About the bytes of a delta page of `events` of [`many`]'s events.
fn page_bytes(fake: &FakeGraph, events: usize) -> usize {
    let one = serde_json::to_vec(&fake.event("e000").unwrap())
        .unwrap()
        .len();
    one * events + 200
}

/// Exchange Online refuses a wide `calendarView/delta` window past 1,000 expanded items with
/// `500 ErrorExceededFindCountLimit`. The run splits the window until each slice fits, commits
/// the cursor only on the last page, and handles later delta edits, cross-slice moves, and
/// deletions without losing events.
#[tokio::test]
async fn a_window_over_the_find_count_limit_splits_and_syncs_every_event() {
    let fake = FakeGraph::start().await;
    fake.state().find_count_limit = Some(25);
    // 60 events spread across 2026, 2027, and 2028 (all inside the 2025-11-18..2028-11-18 window).
    for (year_idx, year) in [2026, 2027, 2028].into_iter().enumerate() {
        for n in 0..20 {
            let month = 1 + (n % 10);
            let day = 1 + (n % 25);
            fake.put(
                MAIN,
                single(
                    &format!("y{year_idx}-{n:02}"),
                    &format!("Event {year}-{n}"),
                    &format!("{year}-{month:02}-{day:02}T09:00:00"),
                    &format!("{year}-{month:02}-{day:02}T10:00:00"),
                ),
            );
        }
    }
    let graph = client(&fake);
    let mut store = Store::default();

    let coverage = sync(&graph, &mut store, window()).await.unwrap();
    assert_eq!(coverage, Coverage::Window);
    assert_eq!(store.events.len(), 60);
    assert!(store.cursor.is_some());

    // Edit in early slice, move early -> late, move late -> early, delete in early slice.
    fake.edit("y0-00", |e| {
        e.insert("subject".into(), "Edited early".into());
    });
    fake.edit("y0-01", |e| {
        e.insert(
            "start".into(),
            serde_json::json!({ "dateTime": "2028-06-15T09:00:00.0000000", "timeZone": "UTC" }),
        );
        e.insert(
            "end".into(),
            serde_json::json!({ "dateTime": "2028-06-15T10:00:00.0000000", "timeZone": "UTC" }),
        );
    });
    fake.edit("y2-00", |e| {
        e.insert(
            "start".into(),
            serde_json::json!({ "dateTime": "2026-02-10T09:00:00.0000000", "timeZone": "UTC" }),
        );
        e.insert(
            "end".into(),
            serde_json::json!({ "dateTime": "2026-02-10T10:00:00.0000000", "timeZone": "UTC" }),
        );
    });
    fake.delete("y0-02");

    let coverage = sync(&graph, &mut store, window()).await.unwrap();
    assert_eq!(coverage, Coverage::Delta);
    assert_eq!(store.events.len(), 59);
    assert_eq!(store.subject("y0-00"), "Edited early");
    assert!(store.events.contains_key("y0-01"), "early -> late kept");
    assert!(store.events.contains_key("y2-00"), "late -> early kept");
    assert!(!store.events.contains_key("y0-02"), "deleted event gone");
}

/// A narrow slice that still exceeds the find count limit returns `Rejected` instead of looping
/// or retrying a permanent failure.
#[tokio::test]
async fn a_window_over_the_find_count_limit_at_the_smallest_slice_fails() {
    let fake = FakeGraph::start().await;
    fake.state().find_count_limit = Some(1);
    for id in ["e1", "e2"] {
        fake.put(
            MAIN,
            single(id, id, "2026-11-20T09:10:00", "2026-11-20T09:30:00"),
        );
    }
    let tiny = Span {
        start: "2026-11-20T09:00:00Z".parse().unwrap(),
        end: "2026-11-20T10:00:00Z".parse().unwrap(),
    };
    let graph = client(&fake);
    let err = sync(&graph, &mut Store::default(), tiny).await.unwrap_err();
    assert!(matches!(err, Error::Rejected(_)), "{err:?}");
    let deltas = fake
        .take_seen()
        .iter()
        .filter(|s| s.path.ends_with("/delta"))
        .count();
    assert_eq!(deltas, 1);
}

/// When a `Graph::changes` delta round or `$skiptoken` page hits `ErrorExceededFindCountLimit`,
/// it returns `CursorExpired` so the caller discards staged progress and runs a fresh window.
#[tokio::test]
async fn find_count_limit_on_delta_or_skiptoken_returns_cursor_expired() {
    let fake = FakeGraph::start().await;
    for n in 0..4 {
        let month = 1 + n * 2;
        fake.put(
            MAIN,
            single(
                &format!("e{n}"),
                &format!("Event {n}"),
                &format!("2026-{month:02}-10T09:00:00"),
                &format!("2026-{month:02}-10T10:00:00"),
            ),
        );
    }
    let graph = client(&fake);
    let mut store = Store::default();

    // First: `$skiptoken` FindCount limit during Window returns CursorExpired.
    fake.state().max_page = Some(2);
    fake.state().fail_next_skiptoken_find_count_limit = true;
    let err = sync(&graph, &mut store, window()).await.unwrap_err();
    assert!(matches!(err, Error::CursorExpired(_)), "{err:?}");
    assert!(store.cursor.is_none());

    // Fresh retry succeeds and publishes a cursor.
    let coverage = sync(&graph, &mut store, window()).await.unwrap();
    assert_eq!(coverage, Coverage::Window);
    assert_eq!(store.events.len(), 4);
    assert!(store.cursor.is_some());

    // Calendar grows past find_count_limit (even with just 1 new event): Delta returns CursorExpired.
    fake.put(
        MAIN,
        single(
            "e4",
            "Event 4",
            "2027-06-10T09:00:00",
            "2027-06-10T10:00:00",
        ),
    );
    fake.state().find_count_limit = Some(4);
    let err = sync(&graph, &mut store, window()).await.unwrap_err();
    assert!(matches!(err, Error::CursorExpired(_)), "{err:?}");

    // Clearing the expired cursor lets a fresh Window split and sync all 5 events.
    store.cursor = None;
    let coverage = sync(&graph, &mut store, window()).await.unwrap();
    assert_eq!(coverage, Coverage::Window);
    assert_eq!(store.events.len(), 5);
    assert!(store.cursor.is_some());
}

/// R2-4: emitting a multi-slice `graph2` cursor enforces `MAX_LINK_BYTES` symmetrically with
/// `Cursor::read`, while single-window `graph1` cursors keep `origin/main` behavior unchanged.
#[tokio::test]
async fn multi_slice_oversized_delta_link_is_rejected_while_single_window_keeps_graph1() {
    let fake = FakeGraph::start().await;
    fake.put(
        MAIN,
        single("e0", "Early", "2026-02-10T09:00:00", "2026-02-10T10:00:00"),
    );
    fake.put(
        MAIN,
        single("e1", "Late", "2028-02-10T09:00:00", "2028-02-10T10:00:00"),
    );
    let graph = client(&fake);

    // Single-window `graph1` accepts an oversized link (unchanged from origin/main).
    fake.state().delta_link_pad = Some((0, 17 * 1024));
    let mut single_store = Store::default();
    let coverage = sync(&graph, &mut single_store, window()).await.unwrap();
    assert_eq!(coverage, Coverage::Window);
    assert!(
        single_store
            .cursor
            .as_ref()
            .unwrap()
            .0
            .starts_with("graph1 ")
    );
    // And the saved `graph1` cursor still decodes on the next delta sync.
    let coverage = sync(&graph, &mut single_store, window()).await.unwrap();
    assert_eq!(coverage, Coverage::Delta);

    // Multi-slice `graph2` rejects emitting a slice link over MAX_LINK_BYTES with Rejected.
    fake.state().find_count_limit = Some(1);
    fake.state().delta_link_pad = Some((1, 17 * 1024));
    let mut split_store = Store::default();
    let err = sync(&graph, &mut split_store, window()).await.unwrap_err();
    assert!(matches!(err, Error::Rejected(_)), "{err:?}");
    assert!(split_store.cursor.is_none());
}

/// Speedups 1 & 2:
/// - Uniform pre-splitting cuts wasted `ErrorExceededFindCountLimit` 500s from `N - 1` to
///   `log2(N)` (up to the 16-slice pre-split cap) in both `Graph::changes` (`sync.rs`) and
///   `CalendarSource::changes` (`source.rs`).
/// - Coalescing empty finished slices in multi-slice `Delta` returns one `CalendarPage` (`more =
///   false`) for an entire idle K-slice calendar instead of K intermediate checkpoint pages.
/// - Reusing proven slice spans in `Memo::last_slices` on same-window re-snapshots
///   (`cursor = None`) avoids repeating 500s.
#[tokio::test]
async fn uniform_presplit_idle_delta_coalescing_and_last_slices_reuse() {
    use hyperbox_core::contract::calendar::{CalendarRange, CalendarSource};

    let fake = FakeGraph::start().await;
    let whole = window();
    let total_ms = whole.end.as_millisecond() - whole.start.as_millisecond();
    let count = 80_usize;
    let step = total_ms / (count as i64 + 1);
    for n in 0..count {
        let start =
            jiff::Timestamp::from_millisecond(whole.start.as_millisecond() + (n as i64 + 1) * step)
                .unwrap();
        let end = jiff::Timestamp::from_millisecond(start.as_millisecond() + 1_800_000).unwrap();
        fake.put(
            MAIN,
            single(
                &format!("u{n:02}"),
                &format!("Uniform {n:02}"),
                &start.strftime("%Y-%m-%dT%H:%M:%S").to_string(),
                &end.strftime("%Y-%m-%dT%H:%M:%S").to_string(),
            ),
        );
    }
    // 80 uniform events with limit 12 require 8 slices (10 events each): log2(8) = 3 wasted 500s
    // + 8 successful slice reads = 11 total `/delta` requests (vs 15 without pre-splitting).
    fake.state().find_count_limit = Some(12);

    // 1. `Graph::changes` (`sync.rs`) pre-splitting.
    let graph_sync = client(&fake);
    let mut store = Store::default();
    let coverage = sync(&graph_sync, &mut store, whole).await.unwrap();
    assert_eq!(coverage, Coverage::Window);
    assert_eq!(store.events.len(), count);
    let sync_deltas = fake
        .take_seen()
        .iter()
        .filter(|s| s.path.ends_with("/delta"))
        .count();
    assert_eq!(
        sync_deltas, 11,
        "8-slice uniform calendar should take log2(8) + 8 = 11 delta calls, got {sync_deltas}"
    );

    // 2. `CalendarSource::changes` (`source.rs`) pre-splitting + idle delta coalescing + reuse.
    let graph = client(&fake);
    let calendars = CalendarSource::calendars(&graph).await.unwrap();
    let cal_id = calendars[0].remote_id.clone();
    let range = CalendarRange {
        start_ms: whole.start.as_millisecond(),
        end_ms: whole.end.as_millisecond(),
        start_date: "2025-11-18".into(),
        end_date: "2028-11-18".into(),
    };
    fake.take_seen();

    let mut cursor = None;
    let mut items = 0;
    loop {
        let page = CalendarSource::changes(&graph, &cal_id, &range, cursor.as_ref())
            .await
            .unwrap();
        items += page.items.len();
        cursor = Some(page.cursor);
        if !page.more {
            break;
        }
    }
    assert_eq!(items, count);
    assert!(cursor.as_ref().unwrap().0.starts_with("graph4 "));
    let source_deltas = fake
        .take_seen()
        .iter()
        .filter(|s| s.path.ends_with("/delta"))
        .count();
    assert_eq!(
        source_deltas, 11,
        "8-slice CalendarSource snapshot should take log2(8) + 8 = 11 delta calls, got {source_deltas}"
    );

    // Idle multi-slice delta: all 8 empty slices coalesce into ONE CalendarPage (`more = false`).
    let idle = CalendarSource::changes(&graph, &cal_id, &range, cursor.as_ref())
        .await
        .unwrap();
    assert!(
        !idle.more,
        "idle 8-slice delta must coalesce into a single final CalendarPage"
    );
    assert!(idle.items.is_empty() && idle.removed.is_empty() && idle.skipped == 0);
    assert!(idle.cursor.0.starts_with("graph4 "));
    let idle_deltas = fake
        .take_seen()
        .iter()
        .filter(|s| s.path.ends_with("/delta"))
        .count();
    assert_eq!(idle_deltas, 8, "idle delta still polls all 8 slices");

    // In-process re-snapshot (`cursor = None` for same window) reuses `Memo::last_slices`: 0 500s.
    let mut resnap_cursor = None;
    let mut resnap_items = 0;
    loop {
        let page = CalendarSource::changes(&graph, &cal_id, &range, resnap_cursor.as_ref())
            .await
            .unwrap();
        resnap_items += page.items.len();
        resnap_cursor = Some(page.cursor);
        if !page.more {
            break;
        }
    }
    assert_eq!(resnap_items, count);
    let resnap_deltas = fake
        .take_seen()
        .iter()
        .filter(|s| s.path.ends_with("/delta"))
        .count();
    assert_eq!(
        resnap_deltas, 8,
        "in-process re-snapshot reuses proven 8 slices with 0 wasted 500s, got {resnap_deltas}"
    );
}
