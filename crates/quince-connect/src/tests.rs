//! The broker as a connected program meets it: what each level allows, approvals, the guards,
//! Undo, the limits, and `skykeep mcp` end to end over the real channel — all in this
//! process, against a library in memory (or in a temporary folder), with no app running and
//! nothing sent to Apple.

use crate::broker::{self, key_hash, new_key, ApprovalView, Broker, Host, Session};
use crate::protocol::ToolError;
use crate::tools::{self, conforms};
use quince_core::connections::{Client, Kind, Level, Options, Paused};
use quince_core::Library;
use quince_sync::library_lock::LibraryLock;
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[derive(Default)]
struct Told {
    asked: Vec<ApprovalView>,
    settled: Vec<i64>,
    paused: Vec<String>,
    using: Vec<(String, String)>,
    changed: Vec<String>,
}

struct TestHost {
    library: LibraryLock,
    told: Mutex<Told>,
    /// Woken at each approval asked for, so [`allow_everything`] answers without polling.
    asking: tokio::sync::Notify,
}

impl Host for TestHost {
    fn library(&self) -> &LibraryLock {
        &self.library
    }
    fn changed(&self, services: &[&str]) {
        let mut told = self.told.lock().unwrap();
        told.changed
            .extend(services.iter().map(ToString::to_string));
    }
    fn asked(&self, approval: &ApprovalView) {
        self.told.lock().unwrap().asked.push(approval.clone());
        self.asking.notify_one();
    }
    fn settled(&self, approval: i64) {
        self.told.lock().unwrap().settled.push(approval);
    }
    fn using(&self, client: &Client, service: &str) {
        let mut told = self.told.lock().unwrap();
        told.using.push((client.name.clone(), service.to_string()));
    }
    fn activity(&self) {}
    fn paused(&self, client: &Client) {
        self.told.lock().unwrap().paused.push(client.id.clone());
    }
}

const NOW: i64 = 1_795_000_000;

/// A library with a list, two reminders, an own note, a locked note, a note someone shares,
/// and a writable calendar.
fn library() -> Library {
    use quince_core::calendar::Calendar;
    use quince_core::notes::{Note, NoteFolder};
    use quince_core::reminders::{Reminder, ReminderList};
    let mut l = Library::in_memory().unwrap();
    l.put_reminder_lists(&[ReminderList {
        guid: "L1".into(),
        title: "Groceries".into(),
        enabled: true,
        ..Default::default()
    }])
    .unwrap();
    l.put_reminders(&[
        Reminder {
            guid: "R1".into(),
            list_guid: "L1".into(),
            title: "Milk".into(),
            due_at: Some(NOW - 60),
            ..Default::default()
        },
        Reminder {
            guid: "R2".into(),
            list_guid: "L1".into(),
            title: "Bread\u{E0041}\u{E0042}".into(),
            ..Default::default()
        },
    ])
    .unwrap();
    let shared = quince_core::notes::shared_guid("asha@example.com", "zone", "N3");
    l.put_note_folders(&[NoteFolder {
        guid: "F1".into(),
        title: "Trips".into(),
        sort_order: 0,
        parent_guid: None,
        shared_by: None,
    }])
    .unwrap();
    let note = |guid: &str, title: &str, locked: bool, shared_by: Option<&str>| Note {
        guid: guid.into(),
        folder_guid: Some("F1".into()),
        title: title.into(),
        snippet: Some(format!("{title} snippet")),
        body: Some(format!("{title}\nmilk and bread")),
        locked,
        pinned: false,
        created_at: Some(NOW),
        modified_at: Some(NOW),
        editable: true,
        etag: None,
        runs: None,
        shared_by: shared_by.map(Into::into),
    };
    l.put_notes(&[
        note("N1", "Shopping", false, None),
        note("N2", "Shopping secrets", true, None),
        note(&shared, "Shopping with Asha", false, Some("Asha")),
    ])
    .unwrap();
    l.put_calendars(&[Calendar {
        guid: "C1".into(),
        title: "Home".into(),
        enabled: true,
        writable: true,
        is_default: true,
        ..Default::default()
    }])
    .unwrap();
    l
}

fn host(library: Library) -> TestHost {
    TestHost {
        library: LibraryLock::new(library, None),
        told: Mutex::new(Told::default()),
        asking: tokio::sync::Notify::new(),
    }
}

/// A broker over [`library`] with one connection, "Claude", given `access`; its key.
async fn broker_with(access: &[(&str, Level)], wait: Duration) -> (Arc<Broker<TestHost>>, String) {
    let broker = Broker::with_wait(host(library()), wait);
    let key = connect_client(&broker, "Claude", access).await;
    (broker, key)
}

/// Another connection on `broker`; its key.
async fn connect_client(
    broker: &Arc<Broker<TestHost>>,
    name: &str,
    access: &[(&str, Level)],
) -> String {
    let (id, key) = new_key();
    let mut l = broker.host().library().lock().await;
    l.connection_add(&id, name, Kind::Mcp, &key_hash(&key), NOW)
        .unwrap();
    for (service, level) in access {
        l.connection_set_level(&id, service, *level).unwrap();
    }
    key
}

async fn session(broker: &Arc<Broker<TestHost>>, key: &str) -> Arc<Session> {
    Arc::new(broker.hello(key).await.unwrap().0)
}

async fn call(
    broker: &Arc<Broker<TestHost>>,
    session: &Session,
    tool: &str,
    args: Value,
) -> Result<Value, ToolError> {
    let answer = broker.call(session, tool, &args, &|_| {}).await;
    if let Ok(value) = &answer {
        let spec = tools::find(tool).unwrap();
        conforms(&(spec.output)(), value).unwrap_or_else(|e| panic!("{tool}: {e}\n{value}"));
    }
    answer
}

async fn client_id(broker: &Arc<Broker<TestHost>>) -> String {
    broker.host().library().lock().await.connections().unwrap()[0]
        .id
        .clone()
}

async fn set_options(broker: &Arc<Broker<TestHost>>, options: Options) {
    let id = client_id(broker).await;
    broker
        .host()
        .library()
        .lock()
        .await
        .connection_set_options(&id, &options)
        .unwrap();
}

/// The changes asked of the person so far.
fn asked(broker: &Arc<Broker<TestHost>>) -> Vec<ApprovalView> {
    broker.host().told.lock().unwrap().asked.clone()
}

/// Wait (a few seconds at most) for `n` changes to have been asked.
async fn until_asked(broker: &Arc<Broker<TestHost>>, n: usize) -> ApprovalView {
    for _ in 0..1000 {
        if let Some(a) = asked(broker).get(n - 1) {
            return a.clone();
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("never asked");
}

/// Wait for `approval` to be settled (answered, timed out, or ended with its request).
async fn until_settled(broker: &Arc<Broker<TestHost>>, approval: i64) {
    for _ in 0..1000 {
        if broker
            .host()
            .told
            .lock()
            .unwrap()
            .settled
            .contains(&approval)
        {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("never settled");
}

/// The person allows (or denies) the next change that asks, as soon as it asks.
fn answer_next(broker: &Arc<Broker<TestHost>>, allow: bool, for_a_while: bool) {
    let broker = Arc::clone(broker);
    let seen = asked(&broker).len();
    tokio::spawn(async move {
        let a = until_asked(&broker, seen + 1).await;
        broker.decide(a.id, allow, for_a_while).await.unwrap();
    });
}

/// The person allows every change that asks, from now on.
fn allow_everything(broker: &Arc<Broker<TestHost>>) -> tokio::task::JoinHandle<()> {
    let broker = Arc::clone(broker);
    // Counted here, not when the task first runs: a change asked for before then was taken
    // as already seen, never answered, and the test waited out the broker's wait.
    let mut seen = asked(&broker).len();
    tokio::spawn(async move {
        loop {
            let waiting = broker.host().asking.notified();
            let new: Vec<_> = asked(&broker).into_iter().skip(seen).collect();
            seen += new.len();
            for a in new {
                let _ = broker.decide(a.id, true, false).await;
            }
            waiting.await;
        }
    })
}

/// The wait for a test whose approvals [`allow_everything`] answers: long enough that a busy
/// machine never runs out of it, since running out is not what those tests are about.
const ANSWERED: Duration = Duration::from_secs(60);

fn pending(l: &Library, service: &str) -> usize {
    l.outbox_pending(service).unwrap().len()
}

/// Off is nothing; Read Only reads; a read never hands over a locked note, takes out hidden
/// characters, says what others wrote, and is recorded as a count.
#[tokio::test]
async fn reads_follow_the_level_and_never_show_what_is_locked() {
    let (broker, key) = broker_with(&[("reminders", Level::Read)], Duration::from_secs(1)).await;
    let s = session(&broker, &key).await;
    let off = call(&broker, &s, "notes_search", json!({ "query": "shopping" }))
        .await
        .unwrap_err();
    assert_eq!(off.code, "not_allowed");
    assert!(off.next_step.contains("Read Only"), "{}", off.next_step);

    let id = client_id(&broker).await;
    broker
        .host()
        .library()
        .lock()
        .await
        .connection_set_level(&id, "notes", Level::Read)
        .unwrap();
    let found = call(&broker, &s, "notes_search", json!({ "query": "shopping" }))
        .await
        .unwrap();
    let notes = found["notes"].as_array().unwrap();
    let titles: Vec<&str> = notes.iter().map(|n| n["title"].as_str().unwrap()).collect();
    assert!(
        !titles.iter().any(|t| t.contains("secrets")),
        "locked: {titles:?}"
    );
    assert_eq!(notes.len(), 2);
    let theirs = notes.iter().find(|n| n["fromOthers"] == true).unwrap();
    assert_eq!(theirs["owner"], "Asha");
    let own = notes.iter().find(|n| n["id"] == "N1").unwrap();
    assert!(
        own["fromOthers"].is_null(),
        "an own note may be shared out: can't tell"
    );

    let locked = call(&broker, &s, "notes_get", json!({ "id": "N2" }))
        .await
        .unwrap_err();
    assert_eq!(locked.code, "locked");
    let page = call(&broker, &s, "notes_get", json!({ "id": "N1" }))
        .await
        .unwrap();
    assert_eq!(page["text"], "Shopping\nmilk and bread");
    assert!(page["nextOffset"].is_null());

    let list = call(&broker, &s, "reminders_list", json!({ "list": "L1" }))
        .await
        .unwrap();
    let titles: Vec<&str> = list["reminders"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["title"].as_str().unwrap())
        .collect();
    assert!(
        titles.contains(&"Bread"),
        "hidden tag characters taken out: {titles:?}"
    );

    let lines = broker
        .host()
        .library()
        .lock()
        .await
        .activities(None, None, 10)
        .unwrap();
    assert_eq!(lines[0].sentence, "read 2 reminders");
    assert_eq!(lines[0].count, 2);
    assert!(lines.iter().any(|a| a.what == "denied"));
    assert!(broker
        .host()
        .told
        .lock()
        .unwrap()
        .using
        .contains(&("Claude".into(), "notes".into())));
}

/// A long note comes in pages of 8,000 characters, each says where the next starts.
#[tokio::test]
async fn a_long_note_comes_in_pages() {
    let (broker, key) = broker_with(&[("notes", Level::Read)], Duration::from_secs(1)).await;
    let long = format!("Long\n{}", "é".repeat(20_000));
    broker
        .host()
        .library()
        .lock()
        .await
        .set_note_text("N1", &long, "Long", None)
        .unwrap();
    let s = session(&broker, &key).await;
    let mut offset = 0;
    let mut text = String::new();
    loop {
        let page = call(
            &broker,
            &s,
            "notes_get",
            json!({ "id": "N1", "offset": offset }),
        )
        .await
        .unwrap();
        let part = page["text"].as_str().unwrap();
        assert!(part.chars().count() <= crate::reads::PAGE);
        text.push_str(part);
        match page["nextOffset"].as_u64() {
            Some(next) => offset = next,
            None => break,
        }
    }
    assert_eq!(text, long);
    let past = call(
        &broker,
        &s,
        "notes_get",
        json!({ "id": "N1", "offset": 999_999 }),
    )
    .await
    .unwrap_err();
    assert_eq!(past.code, "bad_offset");
}

/// Read and Add asks first; a reminder list may be shared, and the card says so; allowed, the
/// reminders are made as Reminders makes them and queued; refused or unanswered, nothing.
#[tokio::test]
async fn a_change_waits_for_the_person() {
    let (broker, key) = broker_with(&[("reminders", Level::Add)], Duration::from_secs(2)).await;
    let s = session(&broker, &key).await;
    answer_next(&broker, true, false);
    let made = call(
        &broker,
        &s,
        "reminders_create",
        json!({ "list": "L1", "reminders": [
            { "title": "Eggs", "due": "2026-12-15" },
            { "title": "Tea\u{202E}", "due": "2026-12-15T09:00:00+05:30", "flagged": true }
        ] }),
    )
    .await
    .unwrap();
    assert_eq!(made["status"], "queued");
    let card = asked(&broker)[0].clone();
    assert_eq!(card.title, "Claude wants to add 2 reminders to Groceries");
    assert_eq!(card.items.len(), 2);
    assert_eq!(
        card.notification_actions,
        ["review"],
        "a bulk change is reviewed, never one click"
    );
    assert_eq!(card.default_button, "allow");
    assert!(card
        .shared
        .as_deref()
        .unwrap()
        .starts_with("Groceries may be shared with others"));
    assert_eq!(
        card.allow_for_a_while.as_deref(),
        Some("Allow adding to Groceries for the next 30 minutes")
    );
    let ids: Vec<String> = made["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["id"].as_str().unwrap().to_string())
        .collect();
    {
        let l = broker.host().library().lock().await;
        let tea = l.reminder(&ids[1]).unwrap().unwrap();
        assert_eq!(tea.title, "Tea", "hidden characters never written");
        assert!(tea.flagged);
        assert!(l.reminder(&ids[0]).unwrap().unwrap().all_day);
        assert_eq!(pending(&l, "reminders"), 2);
        assert_eq!(
            l.state(quince_sync::reminders::LAST_LIST)
                .unwrap()
                .as_deref(),
            Some("L1")
        );
    }
    assert!(broker
        .host()
        .told
        .lock()
        .unwrap()
        .changed
        .contains(&"reminders".into()));

    answer_next(&broker, false, false);
    let one = json!({ "reminders": [{ "title": "Jam" }] });
    assert_eq!(
        call(&broker, &s, "reminders_create", one.clone())
            .await
            .unwrap_err()
            .code,
        "denied"
    );
    assert_eq!(
        call(&broker, &s, "reminders_create", one)
            .await
            .unwrap_err()
            .code,
        "denied"
    );
    let l = broker.host().library().lock().await;
    assert_eq!(pending(&l, "reminders"), 2, "nothing more made");
    assert!(
        l.approvals_waiting(NOW * 2).unwrap().is_empty(),
        "every card settled"
    );
    let decisions: Vec<Option<String>> = (1..=3)
        .map(|id| l.approval(id).unwrap().unwrap().decision)
        .collect();
    assert_eq!(
        decisions,
        [
            Some("allow".into()),
            Some("deny".into()),
            Some("expired".into())
        ]
    );
}

/// Finding 4: a reminder list, a calendar or an own note may be shared with others; where the
/// library doesn't know whether it is (nothing read since it was kept), a write there asks
/// even when the person turned Ask First off, and the card says the place may be shared.
#[tokio::test]
async fn a_write_where_others_may_see_it_always_asks() {
    let (broker, key) = broker_with(
        &[
            ("reminders", Level::Full),
            ("calendar", Level::Full),
            ("notes", Level::Full),
        ],
        Duration::from_millis(300),
    )
    .await;
    set_options(
        &broker,
        Options {
            ask_changes: Some(false),
            ..Options::default()
        },
    )
    .await;
    let s = session(&broker, &key).await;
    for (tool, args) in [
        (
            "reminders_create",
            json!({ "reminders": [{ "title": "Eggs" }] }),
        ),
        ("reminders_complete", json!({ "ids": ["R1"] })),
        (
            "calendar_create_event",
            json!({ "title": "Dentist", "start": "2026-12-15T09:00:00Z" }),
        ),
        ("notes_append", json!({ "id": "N1", "text": "more" })),
        ("notes_create", json!({ "text": "Plan" })),
    ] {
        let before = asked(&broker).len();
        let err = call(&broker, &s, tool, args).await.unwrap_err();
        assert_eq!(err.code, "denied", "{tool}: nobody answered");
        let card = asked(&broker)
            .get(before)
            .cloned()
            .unwrap_or_else(|| panic!("{tool} didn't ask"));
        assert!(
            card.shared.unwrap().contains("may be shared with others"),
            "{tool}"
        );
    }
    let l = broker.host().library().lock().await;
    assert_eq!(
        l.outbox_all_pending().unwrap().len(),
        0,
        "nothing made unasked"
    );
}

/// Mark what the library knows of whom each place reaches, as a pass would: `places` are
/// (kind, id, share name or "" for none); `shares` whom each named share reaches.
async fn sharing(
    broker: &Arc<Broker<TestHost>>,
    places: &[(Place, &str, &str)],
    shares: &[(Place, &str, Sharing)],
) {
    let mut l = broker.host().library().lock().await;
    for (place, guid, share) in places {
        l.set_shares(*place, &[((*guid).to_string(), Some((*share).to_string()))])
            .unwrap();
    }
    for (place, name, reach) in shares {
        l.put_shares(*place, &[((*name).to_string(), *reach)], &[], false)
            .unwrap();
    }
}

use quince_core::sharing::{Place, Sharing};

/// Every place the person's alone, by what Apple last said.
const ALONE: &[(Place, &str, &str)] = &[
    (Place::ReminderList, "L1", ""),
    (Place::Calendar, "C1", ""),
    (Place::NoteFolder, "F1", ""),
    (Place::Note, "N1", ""),
];

/// The writes that add or change, one into each kind of place.
fn writes_into_each_place() -> [(&'static str, Value); 5] {
    [
        (
            "reminders_create",
            json!({ "list": "L1", "reminders": [{ "title": "Eggs" }] }),
        ),
        ("reminders_complete", json!({ "ids": ["R1"] })),
        (
            "calendar_create_event",
            json!({ "title": "Dentist", "start": "2026-12-15T09:00:00Z" }),
        ),
        ("notes_append", json!({ "id": "N1", "text": "more" })),
        ("notes_create", json!({ "folder": "F1", "text": "Plan" })),
    ]
}

/// A write into a list, calendar, folder or note the library knows only the person sees
/// follows the level they chose: made without a card when they turned Ask First off, and
/// asked as an ordinary change, saying nothing of sharing, when it is on.
#[tokio::test]
async fn a_write_into_the_persons_own_place_follows_the_level() {
    let (broker, key) = broker_with(
        &[
            ("reminders", Level::Full),
            ("calendar", Level::Add),
            ("notes", Level::Full),
        ],
        Duration::from_millis(300),
    )
    .await;
    sharing(&broker, ALONE, &[]).await;
    let s = session(&broker, &key).await;

    // Ask First on: each asks as any change does, the card saying nothing of sharing.
    for (tool, args) in writes_into_each_place() {
        let before = asked(&broker).len();
        let err = call(&broker, &s, tool, args).await.unwrap_err();
        assert_eq!(err.code, "denied", "{tool}: asked, nobody answered");
        let card = asked(&broker)[before].clone();
        assert_eq!((card.shared, card.shared_in), (None, None), "{tool}");
        let kept = broker
            .host()
            .library()
            .lock()
            .await
            .approval(card.id)
            .unwrap();
        assert_eq!(
            kept.unwrap().why,
            "asks",
            "{tool}: asked as any change asks"
        );
    }

    set_options(
        &broker,
        Options {
            ask_changes: Some(false),
            ..Options::default()
        },
    )
    .await;
    let before = asked(&broker).len();
    for (tool, args) in writes_into_each_place() {
        call(&broker, &s, tool, args)
            .await
            .unwrap_or_else(|e| panic!("{tool}: {}", e.message));
    }
    assert_eq!(asked(&broker).len(), before, "nothing asked");
    let l = broker.host().library().lock().await;
    for service in ["reminders", "calendar", "notes"] {
        assert!(pending(&l, service) > 0, "{service}: made");
    }
}

/// A write into a place the library knows is shared asks even with Ask First off, and the
/// card says whom it reaches: the people counted, anyone with its link, or people Apple
/// didn't count — a note in a shared folder is shared with it.
#[tokio::test]
async fn a_write_into_a_shared_place_says_whom_it_reaches() {
    let (broker, key) = broker_with(
        &[
            ("reminders", Level::Full),
            ("calendar", Level::Full),
            ("notes", Level::Full),
        ],
        Duration::from_millis(300),
    )
    .await;
    set_options(
        &broker,
        Options {
            ask_changes: Some(false),
            ..Options::default()
        },
    )
    .await;
    sharing(
        &broker,
        &[
            (Place::ReminderList, "L1", "S-list"),
            (Place::Calendar, "C1", "C1"),
            (Place::NoteFolder, "F1", "S-folder"),
            (Place::Note, "N1", ""),
        ],
        &[
            (Place::ReminderList, "S-list", Sharing::people(Some(2))),
            (Place::Calendar, "C1", Sharing::Public),
        ],
    )
    .await;
    let s = session(&broker, &key).await;
    let two = Sharing::People { count: Some(2) };
    let uncounted = Sharing::People { count: None };
    for ((tool, args), (reach, says)) in writes_into_each_place().into_iter().zip([
        (two, "Groceries is shared with 2 people"),
        (two, "Groceries is shared with 2 people"),
        (Sharing::Public, "Home is published"),
        (uncounted, "“Shopping” is shared with others"),
        (uncounted, "Trips is shared with others"),
    ]) {
        let before = asked(&broker).len();
        let err = call(&broker, &s, tool, args).await.unwrap_err();
        assert_eq!(err.code, "denied", "{tool}: asked, nobody answered");
        let card = asked(&broker)[before].clone();
        assert_eq!(card.shared_in.unwrap().reach, Some(reach), "{tool}");
        let said = card.shared.unwrap();
        assert!(said.starts_with(says), "{tool}: {said}");
        let kept = broker
            .host()
            .library()
            .lock()
            .await
            .approval(card.id)
            .unwrap();
        assert_eq!(kept.unwrap().why, "shared", "{tool}");
    }
    {
        let l = broker.host().library().lock().await;
        assert_eq!(
            l.outbox_all_pending().unwrap().len(),
            0,
            "nothing made unasked"
        );
    }
    // A note of the person's own in a shared folder: never said to be "not shared".
    let page = call(&broker, &s, "notes_get", json!({ "id": "N1" }))
        .await
        .unwrap();
    assert!(
        page["shared"].is_null() && page["fromOthers"].is_null(),
        "{page}"
    );
}

/// Reading the person's own unshared list or note is reading what only they wrote: a change
/// after it follows the level. Reading a list they share, or a note someone shares with them,
/// still makes changes ask — into their own unshared list too — and says why.
#[tokio::test]
async fn reading_only_what_the_person_wrote_doesnt_make_changes_ask() {
    let (broker, key) = broker_with(
        &[("reminders", Level::Add), ("notes", Level::Full)],
        Duration::from_millis(300),
    )
    .await;
    set_options(
        &broker,
        Options {
            ask_changes: Some(false),
            ..Options::default()
        },
    )
    .await;
    sharing(&broker, ALONE, &[]).await;
    let s = session(&broker, &key).await;
    let add = json!({ "list": "L1", "reminders": [{ "title": "Eggs" }] });

    let list = call(&broker, &s, "reminders_list", json!({ "list": "L1" }))
        .await
        .unwrap();
    assert_eq!(
        list["reminders"][0]["fromOthers"], false,
        "only the person's"
    );
    let page = call(&broker, &s, "notes_get", json!({ "id": "N1" }))
        .await
        .unwrap();
    assert_eq!(
        (&page["shared"], &page["fromOthers"]),
        (&json!(false), &json!(false))
    );
    call(&broker, &s, "reminders_create", add.clone())
        .await
        .unwrap();
    assert!(
        asked(&broker).is_empty(),
        "nothing read from others: not asked"
    );

    // Read a note someone shares: the next add into the person's own list asks, and why.
    call(&broker, &s, "notes_search", json!({ "query": "Asha" }))
        .await
        .unwrap();
    let err = call(&broker, &s, "reminders_create", add.clone())
        .await
        .unwrap_err();
    assert_eq!(err.code, "denied");
    let card = asked(&broker)[0].clone();
    assert!(card.why.unwrap().contains("a note Asha shared with you"));
    assert_eq!(card.shared_in, None, "the list is still the person's alone");

    // A fresh connection reading a list the person shares is tainted by it.
    sharing(
        &broker,
        &[(Place::ReminderList, "L1", "S-list")],
        &[(Place::ReminderList, "S-list", Sharing::people(Some(1)))],
    )
    .await;
    let other = connect_client(
        &broker,
        "Other",
        &[("reminders", Level::Add), ("notes", Level::Full)],
    )
    .await;
    let o = session(&broker, &other).await;
    let list = call(&broker, &o, "reminders_list", json!({ "list": "L1" }))
        .await
        .unwrap();
    assert!(
        list["reminders"][0]["fromOthers"].is_null(),
        "others may have written"
    );
    let before = asked(&broker).len();
    answer_next(&broker, false, false);
    call(
        &broker,
        &o,
        "notes_create",
        json!({ "folder": "F1", "text": "Plan" }),
    )
    .await
    .unwrap_err();
    let card = asked(&broker)[before].clone();
    assert!(
        card.why
            .unwrap()
            .contains("a reminder in a list that may be shared with others"),
        "into the person's own folder, after reading a shared list"
    );
}

/// A change that went ahead without asking because its place was the person's alone isn't
/// written into that place once it is shared: the plan made again right before writing is
/// not the one allowed.
#[tokio::test]
async fn a_place_shared_since_it_was_planned_is_not_written_unasked() {
    let mut l = library();
    for (place, guid, share) in ALONE {
        l.set_shares(*place, &[((*guid).to_string(), Some((*share).to_string()))])
            .unwrap();
    }
    let args = json!({ "list": "L1", "reminders": [{ "title": "Eggs" }] });
    let zone = jiff::tz::TimeZone::UTC;
    let plan = |l: &Library| {
        crate::writes::plan(
            l,
            "reminders_create",
            &crate::args::Args(&args),
            &zone,
            &|_: &str| "E".to_string(),
        )
        .unwrap()
    };
    let alone = plan(&l);
    assert!(alone.shared.is_none());
    l.set_shares(Place::ReminderList, &[("L1".into(), None)])
        .unwrap();
    let unknown = plan(&l);
    l.set_shares(Place::ReminderList, &[("L1".into(), Some("S-list".into()))])
        .unwrap();
    let reach = |l: &mut Library, s: Sharing| {
        l.put_shares(Place::ReminderList, &[("S-list".into(), s)], &[], false)
            .unwrap();
        plan(l)
    };
    let two = reach(&mut l, Sharing::people(Some(2)));
    let three = reach(&mut l, Sharing::people(Some(3)));
    let uncounted = reach(&mut l, Sharing::People { count: None });
    let public = reach(&mut l, Sharing::Public);
    // Allowed as the first, made again as the second: written only if it reaches no wider.
    for (allowed, now, same) in [
        (&alone, &unknown, false),
        (&alone, &two, false),
        (&unknown, &two, false),
        (&two, &three, false),
        (&three, &uncounted, false),
        (&uncounted, &public, false),
        (&unknown, &alone, true),
        (&three, &two, true),
        (&public, &two, true),
        (&two, &two, true),
    ] {
        assert_eq!(
            now.same_as(allowed),
            same,
            "{:?} allowed, now {:?}",
            allowed.shared,
            now.shared
        );
    }
}

/// Finding 5: "for a while" is per connection and per place, labelled for the time it lasts,
/// not for a chat Skykeep can't see; having read what others may have written, a change asks
/// again however recently adds were allowed, and says why — in a new channel too.
#[tokio::test]
async fn adds_allowed_for_a_while_stop_after_reading_what_others_may_have_written() {
    // Long enough that the answer always comes in time on a slow runner (300 ms didn't, in
    // CI's unoptimised build); the last ask, unanswered, is denied when it runs out.
    let (broker, key) = broker_with(&[("reminders", Level::Add)], Duration::from_secs(2)).await;
    let s = session(&broker, &key).await;
    answer_next(&broker, true, true);
    let one = json!({ "list": "L1", "reminders": [{ "title": "Eggs" }] });
    call(&broker, &s, "reminders_create", one.clone())
        .await
        .unwrap();
    // Another channel of the same AI app: the allowance is the connection's, not a chat's.
    let other = session(&broker, &key).await;
    call(&broker, &other, "reminders_create", one.clone())
        .await
        .unwrap();
    assert_eq!(asked(&broker).len(), 1, "asked once for both");

    call(&broker, &s, "reminders_list", json!({ "list": "L1" }))
        .await
        .unwrap();
    let err = call(&broker, &other, "reminders_create", one)
        .await
        .unwrap_err();
    assert_eq!(err.code, "denied", "asked again, and nobody answered");
    let card = asked(&broker)[1].clone();
    let why = card.why.unwrap();
    assert!(
        why.contains("a reminder in a list that may be shared with others"),
        "{why}"
    );
    assert!(
        card.allow_for_a_while.is_none(),
        "never offered after reading others' text"
    );
}

/// The card and Activity come in parts — a key and typed facts — for the window to say in its
/// reader's language: the change, each item's line, where it may be shared, the offer for a
/// while, what was read that others wrote, and each line of Activity. A card read back from
/// the library has the same parts as the one asked.
#[tokio::test]
async fn the_card_and_activity_come_in_parts() {
    use crate::words::{About, Act, Action, AllowFor, Line, Noun, Others, Shared, Source};
    let (broker, key) = broker_with(
        &[("reminders", Level::Add), ("notes", Level::Full)],
        Duration::from_secs(2),
    )
    .await;
    let s = session(&broker, &key).await;

    answer_next(&broker, true, false);
    call(
        &broker,
        &s,
        "reminders_create",
        json!({ "list": "L1", "reminders": [
            { "title": "Eggs", "due": "2026-12-15" },
            { "title": "Tea", "due": "2026-12-15T09:00:00+05:30" }
        ] }),
    )
    .await
    .unwrap();
    let card = asked(&broker)[0].clone();
    let add = Action {
        act: Act::ReminderAdd,
        service: "reminders".into(),
        verb: "create".into(),
        count: 2,
        title: None,
        place: Some("Groceries".into()),
    };
    assert_eq!(card.action.as_ref(), Some(&add));
    assert_eq!(
        card.items[0].about,
        Some(About::Due {
            at: 1_797_292_800,
            all_day: true
        }),
        "a day's reminder: that day's midnight UTC"
    );
    assert_eq!(
        card.items[1].about,
        Some(About::Due {
            at: 1_797_305_400,
            all_day: false
        })
    );
    assert_eq!(card.shared_in, Some(Shared::place("Groceries")));
    assert_eq!(
        card.allow_for,
        Some(AllowFor {
            place: "Groceries".into(),
            minutes: 30
        })
    );
    assert_eq!(card.others, None);
    let sent = serde_json::to_value(&card).unwrap();
    assert_eq!(
        sent["action"],
        json!({ "act": "reminderAdd", "service": "reminders", "verb": "create", "count": 2,
                "place": "Groceries" })
    );
    assert_eq!(sent["sharedIn"], json!({ "places": ["Groceries"] }));
    assert_eq!(
        sent["allowFor"],
        json!({ "place": "Groceries", "minutes": 30 })
    );
    assert_eq!(
        sent["items"][0]["about"],
        json!({ "key": "due", "at": 1_797_292_800, "allDay": true })
    );

    // Having read a note someone shares, an addition to a note asks, and says why in parts;
    // the note is the place that may be shared, named by its title.
    call(&broker, &s, "notes_search", json!({ "query": "Asha" }))
        .await
        .unwrap();
    let waiting = {
        let (b, s) = (Arc::clone(&broker), Arc::clone(&s));
        tokio::spawn(async move {
            call(
                &b,
                &s,
                "notes_append",
                json!({ "id": "N1", "text": "and eggs" }),
            )
            .await
        })
    };
    let card = until_asked(&broker, 2).await;
    assert_eq!(
        card.action,
        Some(Action {
            act: Act::NoteAppend,
            service: "notes".into(),
            verb: "edit".into(),
            count: 1,
            title: Some("Shopping".into()),
            place: None,
        })
    );
    assert_eq!(
        card.others,
        Some(Others {
            from: Source::NoteShared,
            title: "Shopping with Asha".into(),
            owner: Some("Asha".into()),
        })
    );
    assert_eq!(
        card.shared_in,
        Some(Shared {
            places: vec!["Shopping".into()],
            note: true,
            reach: None,
        })
    );
    assert!(matches!(
        card.items[0].about,
        Some(About::Adds { characters }) if characters >= 8
    ));
    assert_eq!(card.allow_for, None, "never offered for a change");
    let kept = broker.approvals().await.unwrap();
    let back = kept.iter().find(|a| a.id == card.id).unwrap();
    assert_eq!(
        (&back.action, &back.others, &back.shared_in, &back.items),
        (&card.action, &card.others, &card.shared_in, &card.items),
        "the card read back says the same"
    );
    broker.decide(card.id, false, false).await.unwrap();
    assert_eq!(waiting.await.unwrap().unwrap_err().code, "denied");

    // A read of a service it may not.
    call(&broker, &s, "calendar_events", json!({}))
        .await
        .unwrap_err();

    let lines = broker
        .host()
        .library()
        .lock()
        .await
        .activities(None, None, 10)
        .unwrap();
    let words: Vec<Line> = lines
        .iter()
        .map(|a| serde_json::from_str(a.words.as_deref().unwrap()).unwrap())
        .collect();
    assert!(words.contains(&Line::Did { action: add }), "{words:?}");
    assert!(words.contains(&Line::Read {
        noun: Some(Noun::Note),
        count: 1,
        title: None
    }));
    assert!(words.iter().any(|w| matches!(
        w,
        Line::Wanted { action } if action.act == Act::NoteAppend
    )));
    assert!(words.contains(&Line::TriedRead {
        service: "calendar".into()
    }));
    for (line, said) in lines.iter().zip(&words) {
        assert_eq!(
            line.sentence,
            said.english(),
            "the sentence kept is the parts'"
        );
    }
}

/// Reading a note someone shares makes changes ask, and the card says which note and whose.
#[tokio::test]
async fn reading_what_others_wrote_makes_changes_ask() {
    let (broker, key) = broker_with(&[("notes", Level::Full)], Duration::from_secs(2)).await;
    let s = session(&broker, &key).await;
    call(&broker, &s, "notes_search", json!({ "query": "Asha" }))
        .await
        .unwrap();
    answer_next(&broker, true, false);
    call(
        &broker,
        &s,
        "notes_create",
        json!({ "text": "Plan\nsecond" }),
    )
    .await
    .unwrap();
    let why = asked(&broker)[0].why.clone().unwrap();
    assert!(
        why.contains("“Shopping with Asha”, a note Asha shared with you"),
        "{why}"
    );
}

/// A retry with the same request id and the same arguments makes nothing twice and gets the
/// first answer.
#[tokio::test]
async fn a_retried_request_is_made_once() {
    let (broker, key) = broker_with(&[("reminders", Level::Full)], ANSWERED).await;
    let _yes = allow_everything(&broker);
    let s = session(&broker, &key).await;
    let ask = json!({ "reminders": [{ "title": "Once" }], "requestId": "abc" });
    let first = call(&broker, &s, "reminders_create", ask.clone())
        .await
        .unwrap();
    let again = call(&broker, &s, "reminders_create", ask).await.unwrap();
    assert_eq!(first, again);
    assert_eq!(
        pending(&*broker.host().library().lock().await, "reminders"),
        1
    );
}

/// Finding 3: a request id used again with different arguments is a new request, not the old
/// one's answer.
#[tokio::test]
async fn a_reused_request_id_with_new_arguments_is_a_new_request() {
    let (broker, key) = broker_with(&[("reminders", Level::Full)], ANSWERED).await;
    let _yes = allow_everything(&broker);
    let s = session(&broker, &key).await;
    let first = call(
        &broker,
        &s,
        "reminders_create",
        json!({ "reminders": [{ "title": "Eggs" }], "requestId": "r1" }),
    )
    .await
    .unwrap();
    let second = call(
        &broker,
        &s,
        "reminders_create",
        json!({ "reminders": [{ "title": "Milk" }], "requestId": "r1" }),
    )
    .await
    .unwrap();
    assert_ne!(first["items"][0]["id"], second["items"][0]["id"]);
    assert_eq!(second["items"][0]["title"], "Milk");
    assert_eq!(
        pending(&*broker.host().library().lock().await, "reminders"),
        2
    );
}

/// Finding 3: the same request sent twice at once (a retry while the first still waits for
/// the person) is made once: the second is told the first is under way.
#[tokio::test]
async fn the_same_request_asked_twice_at_once_is_made_once() {
    let (broker, key) = broker_with(&[("reminders", Level::Full)], Duration::from_secs(5)).await;
    let s = session(&broker, &key).await;
    let ask = json!({ "reminders": [{ "title": "Once" }], "requestId": "dup" });
    let first = {
        let (broker, s, ask) = (Arc::clone(&broker), Arc::clone(&s), ask.clone());
        tokio::spawn(async move { broker.call(&s, "reminders_create", &ask, &|_| {}).await })
    };
    let card = until_asked(&broker, 1).await;
    let second = call(&broker, &s, "reminders_create", ask)
        .await
        .unwrap_err();
    assert_eq!(second.code, "in_progress");
    broker.decide(card.id, true, false).await.unwrap();
    first.await.unwrap().unwrap();
    assert_eq!(asked(&broker).len(), 1, "asked once");
    assert_eq!(
        pending(&*broker.host().library().lock().await, "reminders"),
        1
    );
}

/// Finding 3: a change whose activity line can't be written is not made, and the program is
/// told it failed — never a change made with no record of it to undo.
#[tokio::test]
async fn a_change_that_cannot_be_recorded_is_not_made() {
    let (broker, key) = broker_with(&[("reminders", Level::Full)], ANSWERED).await;
    let _yes = allow_everything(&broker);
    broker
        .host()
        .library()
        .lock()
        .await
        .conn()
        .execute_batch(
            "CREATE TRIGGER full BEFORE INSERT ON connection_activity WHEN new.what = 'write'
             BEGIN SELECT RAISE(ABORT, 'database or disk is full'); END;",
        )
        .unwrap();
    let s = session(&broker, &key).await;
    let err = call(
        &broker,
        &s,
        "reminders_create",
        json!({ "reminders": [{ "title": "Lost" }] }),
    )
    .await
    .unwrap_err();
    assert_eq!(err.code, "not_saved");
    let l = broker.host().library().lock().await;
    assert_eq!(pending(&l, "reminders"), 0, "not queued");
    assert!(l
        .reminders_in("L1", true)
        .unwrap()
        .iter()
        .all(|r| r.title != "Lost"));
}

/// Finding 2: a change allowed by the person is checked again before it is made. Paused while
/// it waited: refused. Its access lowered: refused. The note locked meanwhile: refused, and the
/// note's text untouched.
#[tokio::test]
async fn a_change_is_checked_again_after_it_is_allowed() {
    for (what, expect) in [
        ("pause", "paused"),
        ("level", "not_allowed"),
        ("lock", "locked"),
    ] {
        let (broker, key) = broker_with(&[("notes", Level::Full)], Duration::from_secs(5)).await;
        let s = session(&broker, &key).await;
        let id = client_id(&broker).await;
        let asking = {
            let (broker, s) = (Arc::clone(&broker), Arc::clone(&s));
            tokio::spawn(async move {
                let args = json!({ "id": "N1", "text": "injected" });
                broker.call(&s, "notes_append", &args, &|_| {}).await
            })
        };
        let card = until_asked(&broker, 1).await;
        {
            let mut l = broker.host().library().lock().await;
            match what {
                "pause" => {
                    l.connection_pause(&id, Paused::You, NOW).unwrap();
                }
                "level" => l.connection_set_level(&id, "notes", Level::Read).unwrap(),
                _ => {
                    let mut n = l.note("N1").unwrap().unwrap();
                    n.locked = true;
                    l.put_notes(&[n]).unwrap();
                }
            }
        }
        broker.decide(card.id, true, false).await.unwrap();
        let err = asking.await.unwrap().unwrap_err();
        assert_eq!(err.code, expect, "{what}");
        let l = broker.host().library().lock().await;
        assert_eq!(pending(&l, "notes"), 0, "{what}: nothing queued");
        assert!(
            !l.note_body("N1")
                .unwrap()
                .unwrap_or_default()
                .contains("injected"),
            "{what}: the text untouched"
        );
    }
}

/// Finding 2: pausing a connection, changing its access, removing it, or signing out denies
/// whatever it was waiting on at once.
#[tokio::test]
async fn pausing_or_signing_out_denies_what_waits() {
    for signed_out in [false, true] {
        let (broker, key) =
            broker_with(&[("reminders", Level::Add)], Duration::from_secs(60)).await;
        let s = session(&broker, &key).await;
        let asking = {
            let (broker, s) = (Arc::clone(&broker), Arc::clone(&s));
            tokio::spawn(async move {
                let args = json!({ "reminders": [{ "title": "Never" }] });
                broker.call(&s, "reminders_create", &args, &|_| {}).await
            })
        };
        until_asked(&broker, 1).await;
        if signed_out {
            broker
                .host()
                .library()
                .lock()
                .await
                .forget_account()
                .unwrap();
            broker.deny_all_waiting().await;
        } else {
            broker.deny_waiting_for(&client_id(&broker).await).await;
        }
        let err = tokio::time::timeout(Duration::from_secs(5), asking)
            .await
            .expect("told at once, not after the wait")
            .unwrap()
            .unwrap_err();
        assert_eq!(err.code, "denied");
        assert_eq!(
            pending(&*broker.host().library().lock().await, "reminders"),
            0
        );
    }
}

/// What is never written: notes others share, locked notes, a bare local time; a tick of what
/// is already ticked changes nothing.
#[tokio::test]
async fn what_is_never_written() {
    let (broker, key) = broker_with(
        &[
            ("notes", Level::Full),
            ("reminders", Level::Full),
            ("calendar", Level::Full),
        ],
        ANSWERED,
    )
    .await;
    let _yes = allow_everything(&broker);
    let s = session(&broker, &key).await;
    let shared = quince_core::notes::shared_guid("asha@example.com", "zone", "N3");
    let err = call(
        &broker,
        &s,
        "notes_append",
        json!({ "id": shared, "text": "hi" }),
    )
    .await
    .unwrap_err();
    assert_eq!(err.code, "shared");
    let err = call(
        &broker,
        &s,
        "notes_append",
        json!({ "id": "N2", "text": "hi" }),
    )
    .await
    .unwrap_err();
    assert_eq!(err.code, "locked");
    let err = call(
        &broker,
        &s,
        "calendar_create_event",
        json!({ "title": "Dentist", "start": "2026-12-15T09:00:00" }),
    )
    .await
    .unwrap_err();
    assert!(err.message.contains("offset"), "{}", err.message);
    let event = call(
        &broker,
        &s,
        "calendar_create_event",
        json!({ "title": "Dentist", "start": "2026-12-15T09:00:00+05:30" }),
    )
    .await
    .unwrap();
    assert_eq!(event["status"], "queued");
    let id = event["items"][0]["id"].as_str().unwrap().to_string();
    let e = broker
        .host()
        .library()
        .lock()
        .await
        .event(&id)
        .unwrap()
        .unwrap();
    assert_eq!(e.ends_at - e.starts_at, 3600, "an hour without an end");
    let done = call(&broker, &s, "reminders_complete", json!({ "ids": ["R1"] }))
        .await
        .unwrap();
    assert_eq!(done["status"], "queued");
    let again = call(&broker, &s, "reminders_complete", json!({ "ids": ["R1"] }))
        .await
        .unwrap();
    assert_eq!(again["status"], "unchanged");
}

/// The card shows how much text a note change adds, and all of it when opened up — never
/// only its first 200 characters.
#[tokio::test]
async fn the_card_shows_the_whole_text() {
    let (broker, key) = broker_with(&[("notes", Level::Full)], Duration::from_millis(200)).await;
    let s = session(&broker, &key).await;
    let text = format!("Plan\n{}", "word ".repeat(2_480));
    let _ = call(
        &broker,
        &s,
        "notes_create",
        json!({ "text": text.trim_end() }),
    )
    .await;
    let item = asked(&broker)[0].items[0].clone();
    assert_eq!(item.detail.as_deref(), Some("adds 12,404 characters"));
    assert_eq!(item.full.as_deref(), Some(text.trim_end()));
}

/// Removed, a connection's key stops at once and the app hears of the old key's use; paused,
/// it says how to resume; a key Skykeep never made is refused.
#[tokio::test]
async fn removed_and_paused_connections_say_how_to_fix_it() {
    let (broker, key) = broker_with(&[("notes", Level::Read)], Duration::from_secs(1)).await;
    let s = session(&broker, &key).await;
    let id = client_id(&broker).await;
    broker
        .host()
        .library()
        .lock()
        .await
        .connection_pause(&id, Paused::You, NOW)
        .unwrap();
    let err = call(&broker, &s, "notes_search", json!({ "query": "x" }))
        .await
        .unwrap_err();
    assert_eq!(err.code, "paused");
    assert!(err.next_step.contains("Resume"));
    broker
        .host()
        .library()
        .lock()
        .await
        .connection_remove(&id, NOW)
        .unwrap();
    let err = call(&broker, &s, "notes_search", json!({ "query": "x" }))
        .await
        .unwrap_err();
    assert_eq!(err.code, "removed");
    assert!(err.next_step.contains("Settings › Connections"));
    assert_eq!(broker.hello(&key).await.unwrap_err().code, "removed");
    for _ in 0..100 {
        let at = broker
            .host()
            .library()
            .lock()
            .await
            .connection(&id)
            .unwrap()
            .unwrap()
            .old_key_at;
        if at.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(broker
        .host()
        .library()
        .lock()
        .await
        .connection(&id)
        .unwrap()
        .unwrap()
        .old_key_at
        .is_some());
    let (_, stranger) = new_key();
    assert_eq!(
        broker.hello(&stranger).await.unwrap_err().code,
        "unknown_key"
    );
    assert_eq!(broker.hello("nonsense").await.unwrap_err().code, "no_key");
}

/// More changes in ten minutes than the limit: the connection pauses itself, once, and says so.
#[tokio::test]
async fn too_many_changes_pause_the_connection() {
    let (broker, key) = broker_with(&[("reminders", Level::Full)], ANSWERED).await;
    let _yes = allow_everything(&broker);
    set_options(
        &broker,
        Options {
            change_limit: Some(3),
            ..Options::default()
        },
    )
    .await;
    let s = session(&broker, &key).await;
    let two = json!({ "reminders": [{ "title": "a" }, { "title": "b" }] });
    call(&broker, &s, "reminders_create", two.clone())
        .await
        .unwrap();
    let err = call(&broker, &s, "reminders_create", two)
        .await
        .unwrap_err();
    assert_eq!(err.code, "paused");
    assert_eq!(broker.host().told.lock().unwrap().paused.len(), 1);
    let id = client_id(&broker).await;
    let c = broker
        .host()
        .library()
        .lock()
        .await
        .connection(&id)
        .unwrap()
        .unwrap();
    assert_eq!(c.paused_why, Some(Paused::Limit));
}

/// Requests sent at once can't each find room under the limit: counted when checked, not once
/// made, only as many changes as the limit allows go through.
#[tokio::test]
async fn changes_sent_at_once_stay_under_the_limit() {
    let (broker, key) = broker_with(&[("reminders", Level::Full)], ANSWERED).await;
    let _yes = allow_everything(&broker);
    set_options(
        &broker,
        Options {
            change_limit: Some(3),
            ..Options::default()
        },
    )
    .await;
    let s = session(&broker, &key).await;
    let two = || json!({ "reminders": [{ "title": "a" }, { "title": "b" }] });
    let (a, b, c, d) = tokio::join!(
        call(&broker, &s, "reminders_create", two()),
        call(&broker, &s, "reminders_create", two()),
        call(&broker, &s, "reminders_create", two()),
        call(&broker, &s, "reminders_create", two()),
    );
    // The pair that went over paused the connection, which turns down what still waited.
    let made = [a, b, c, d].iter().filter(|r| r.is_ok()).count();
    assert!(
        made <= 1,
        "two changes fit under three; a second pair never does"
    );
    assert_eq!(broker.host().told.lock().unwrap().paused.len(), 1);
    let l = broker.host().library().lock().await;
    assert!(pending(&l, "reminders") <= 2, "no more made than the limit");
}

/// Allowed to add to a list for a while when it was shared with two: published since, the next
/// add asks again rather than going where more people read it.
#[tokio::test]
async fn an_allowance_ends_when_the_place_reaches_wider() {
    let (broker, key) = broker_with(&[("reminders", Level::Add)], ANSWERED).await;
    sharing(
        &broker,
        &[(Place::ReminderList, "L1", "s1")],
        &[(
            Place::ReminderList,
            "s1",
            Sharing::People { count: Some(2) },
        )],
    )
    .await;
    let s = session(&broker, &key).await;
    let one = |t: &str| json!({ "list": "L1", "reminders": [{ "title": t }] });
    answer_next(&broker, true, true);
    call(&broker, &s, "reminders_create", one("Eggs"))
        .await
        .unwrap();
    call(&broker, &s, "reminders_create", one("Jam"))
        .await
        .unwrap();
    assert_eq!(
        asked(&broker).len(),
        1,
        "allowed for a while: not asked again"
    );
    sharing(
        &broker,
        &[],
        &[(Place::ReminderList, "s1", Sharing::Public)],
    )
    .await;
    answer_next(&broker, false, false);
    let err = call(&broker, &s, "reminders_create", one("Tea"))
        .await
        .unwrap_err();
    assert_eq!(err.code, "denied");
    assert_eq!(asked(&broker).len(), 2, "asked again once it reaches wider");
}

/// Finding 6: a program asking again and again for what it isn't allowed is paused, once.
#[tokio::test]
async fn too_many_requests_turned_down_pause_the_connection() {
    let (broker, key) = broker_with(&[("notes", Level::Read)], Duration::from_secs(1)).await;
    let s = session(&broker, &key).await;
    for _ in 0..broker::TURNED_DOWN_LIMIT {
        let err = call(&broker, &s, "reminders_list", json!({}))
            .await
            .unwrap_err();
        assert_eq!(err.code, "not_allowed");
    }
    let err = call(&broker, &s, "notes_search", json!({ "query": "x" }))
        .await
        .unwrap_err();
    assert_eq!(err.code, "paused");
    assert_eq!(broker.host().told.lock().unwrap().paused.len(), 1);
}

/// Finding 6: at most three changes of one connection wait for the person at once.
#[tokio::test]
async fn too_many_changes_waiting_at_once_are_refused() {
    let (broker, key) = broker_with(&[("reminders", Level::Add)], Duration::from_secs(30)).await;
    let s = session(&broker, &key).await;
    let mut waiting = Vec::new();
    for n in 0..broker::WAITING_PER_CLIENT {
        let (b, s) = (Arc::clone(&broker), Arc::clone(&s));
        waiting.push(tokio::spawn(async move {
            let args = json!({ "reminders": [{ "title": format!("r{n}") }] });
            b.call(&s, "reminders_create", &args, &|_| {}).await
        }));
        until_asked(&broker, n + 1).await;
    }
    let err = call(
        &broker,
        &s,
        "reminders_create",
        json!({ "reminders": [{ "title": "more" }] }),
    )
    .await
    .unwrap_err();
    assert_eq!(err.code, "too_many_waiting");
    for w in waiting {
        w.abort();
    }
}

/// Undo before the change is sent drops it exactly (Apple never hears of it); after, the
/// opposite change is queued. Undone twice is said, not done twice.
#[tokio::test]
async fn undo_is_honest_about_what_it_does() {
    let (broker, key) = broker_with(
        &[("reminders", Level::Full), ("notes", Level::Full)],
        ANSWERED,
    )
    .await;
    let _yes = allow_everything(&broker);
    let s = session(&broker, &key).await;
    let made = call(
        &broker,
        &s,
        "reminders_create",
        json!({ "reminders": [{ "title": "Oops" }] }),
    )
    .await
    .unwrap();
    let activity = made["activity"].as_i64().unwrap();
    let id = made["items"][0]["id"].as_str().unwrap().to_string();
    let said = broker.undo(activity).await.unwrap();
    assert!(said.contains("never had it"), "{said}");
    {
        let l = broker.host().library().lock().await;
        assert!(l.reminder(&id).unwrap().is_none());
        assert_eq!(pending(&l, "reminders"), 0);
        assert_eq!(
            l.activity(activity).unwrap().unwrap().state(),
            Some("undone")
        );
    }
    assert_eq!(
        broker.undo(activity).await.unwrap_err().code,
        "nothing_to_undo"
    );

    let made = call(
        &broker,
        &s,
        "reminders_create",
        json!({ "reminders": [{ "title": "Sent" }] }),
    )
    .await
    .unwrap();
    {
        let mut l = broker.host().library().lock().await;
        let p = l.outbox_take("reminders").unwrap().unwrap();
        l.outbox_done(p.id).unwrap();
    }
    let status = call(&broker, &s, "skykeep_status", json!({}))
        .await
        .unwrap();
    assert_eq!(status["recentChanges"][0]["status"], "sent");
    let said = broker
        .undo(made["activity"].as_i64().unwrap())
        .await
        .unwrap();
    assert!(said.contains("opposite"), "{said}");
    {
        let l = broker.host().library().lock().await;
        let waiting = l.outbox_pending("reminders").unwrap();
        assert_eq!(waiting.len(), 1);
        assert_eq!(waiting[0].kind, "delete");
    }

    call(
        &broker,
        &s,
        "notes_append",
        json!({ "id": "N1", "text": "eggs" }),
    )
    .await
    .unwrap();
    let body = broker
        .host()
        .library()
        .lock()
        .await
        .note_body("N1")
        .unwrap()
        .unwrap();
    assert_eq!(body, "Shopping\nmilk and bread\neggs");
    let line = broker
        .host()
        .library()
        .lock()
        .await
        .activities(None, None, 1)
        .unwrap()[0]
        .id;
    broker.undo(line).await.unwrap();
    let l = broker.host().library().lock().await;
    assert_eq!(
        l.note_body("N1").unwrap().unwrap(),
        "Shopping\nmilk and bread"
    );
    assert_eq!(pending(&l, "notes"), 0, "the save taken back, not sent");
}

/// Finding 7: something made through a connection and changed since — before it was sent, or
/// after — is never deleted by Undo, which would take the later changes with it.
#[tokio::test]
async fn undo_never_deletes_what_was_changed_since() {
    for synced in [false, true] {
        let (broker, key) = broker_with(&[("reminders", Level::Full)], ANSWERED).await;
        let _yes = allow_everything(&broker);
        let s = session(&broker, &key).await;
        let made = call(
            &broker,
            &s,
            "reminders_create",
            json!({ "reminders": [{ "title": "Draft" }] }),
        )
        .await
        .unwrap();
        let id = made["items"][0]["id"].as_str().unwrap().to_string();
        {
            let mut l = broker.host().library().lock().await;
            if synced {
                let p = l.outbox_take("reminders").unwrap().unwrap();
                l.outbox_done(p.id).unwrap();
            }
            // The person renames it in Reminders.
            let r = l.reminder(&id).unwrap().unwrap();
            let edit = quince_icloud::reminders::ReminderEdit {
                title: Some("Draft, with my notes".into()),
                ..Default::default()
            };
            quince_sync::reminders::record_reminder_edit(&mut l, &r, &edit).unwrap();
        }
        let err = broker
            .undo(made["activity"].as_i64().unwrap())
            .await
            .unwrap_err();
        assert_eq!(err.code, "changed_since", "synced: {synced}");
        let l = broker.host().library().lock().await;
        assert_eq!(
            l.reminder(&id).unwrap().unwrap().title,
            "Draft, with my notes"
        );
        assert!(
            l.outbox_pending("reminders")
                .unwrap()
                .iter()
                .all(|p| p.kind != "delete"),
            "no delete queued"
        );
    }
}

/// Finding 6: reads are one line a minute per tool, with a count, not a line each.
#[tokio::test]
async fn repeated_reads_are_one_line() {
    let (broker, key) = broker_with(&[("reminders", Level::Read)], Duration::from_secs(1)).await;
    let s = session(&broker, &key).await;
    for _ in 0..5 {
        call(&broker, &s, "reminders_list", json!({ "list": "L1" }))
            .await
            .unwrap();
    }
    let lines = broker
        .host()
        .library()
        .lock()
        .await
        .activities(None, None, 10)
        .unwrap();
    let reads: Vec<_> = lines.iter().filter(|a| a.what == "read").collect();
    // One line, or two if the minute turned over between the reads.
    assert!(reads.len() <= 2, "{lines:?}");
    assert_eq!(reads.iter().map(|a| a.count).sum::<i64>(), 10);
    if reads.len() == 1 {
        assert_eq!(reads[0].sentence, "read 10 reminders");
    }
}

/// A broker listening on a real Unix socket in a temporary folder.
#[cfg(unix)]
async fn listening(
    broker: &Arc<Broker<TestHost>>,
) -> (crate::channel::Endpoint, tempfile::TempDir) {
    use crate::channel::{Endpoint, Listener};
    let dir = tempfile::tempdir().unwrap();
    let endpoint = Endpoint::at(dir.path().join("connections/channel.sock"));
    let listener = Listener::bind(&endpoint).unwrap();
    tokio::spawn(Arc::clone(broker).serve(listener));
    (endpoint, dir)
}

/// A channel opened and the key said, as `skykeep mcp` opens it.
#[cfg(unix)]
async fn said_hello(endpoint: &crate::channel::Endpoint, key: &str) -> crate::channel::Stream {
    use crate::protocol::{read_frame, write_frame, Answer, Call, Request, Response, VERSION};
    let mut s = crate::channel::connect(endpoint).await.unwrap();
    write_frame(
        &mut s,
        &Request {
            v: VERSION,
            id: 1,
            call: Call::Hello { key: key.into() },
        },
    )
    .await
    .unwrap();
    let r: Response = read_frame(&mut s).await.unwrap().unwrap();
    assert!(matches!(r.answer, Answer::Welcome { .. }), "{r:?}");
    s
}

/// Finding 1: the AI app's process ends (its channel closes) while its change waits for the
/// person: the change stops waiting, and allowing it afterwards makes nothing.
#[cfg(unix)]
#[tokio::test]
async fn closing_the_channel_while_a_change_waits_makes_nothing() {
    use crate::protocol::{write_frame, Call, Request, VERSION};
    let (broker, key) = broker_with(&[("reminders", Level::Add)], Duration::from_secs(60)).await;
    let (endpoint, _dir) = listening(&broker).await;
    let mut s = said_hello(&endpoint, &key).await;
    let args = json!({ "reminders": [{ "title": "After the chat" }] });
    write_frame(
        &mut s,
        &Request {
            v: VERSION,
            id: 2,
            call: Call::Tool {
                name: "reminders_create".into(),
                arguments: args,
            },
        },
    )
    .await
    .unwrap();
    let card = until_asked(&broker, 1).await;
    drop(s);
    until_settled(&broker, card.id).await;
    assert_eq!(
        broker.decide(card.id, true, false).await.unwrap_err().code,
        "not_waiting"
    );
    tokio::time::sleep(Duration::from_millis(100)).await;
    let l = broker.host().library().lock().await;
    assert_eq!(
        l.approval(card.id).unwrap().unwrap().decision.as_deref(),
        Some("expired")
    );
    assert_eq!(pending(&l, "reminders"), 0, "nothing made");
}

/// Finding 1: the AI app cancels a call that waits for the person: the change stops waiting,
/// the call is answered as cancelled, and the channel goes on for the next request.
#[cfg(unix)]
#[tokio::test]
async fn a_cancelled_request_stops_waiting() {
    use crate::protocol::{read_frame, write_frame, Answer, Call, Request, Response, VERSION};
    let (broker, key) = broker_with(
        &[("reminders", Level::Read), ("notes", Level::Full)],
        Duration::from_secs(60),
    )
    .await;
    let (endpoint, _dir) = listening(&broker).await;
    let mut s = said_hello(&endpoint, &key).await;
    let args = json!({ "id": "N1", "text": "later" });
    write_frame(
        &mut s,
        &Request {
            v: VERSION,
            id: 2,
            call: Call::Tool {
                name: "notes_append".into(),
                arguments: args,
            },
        },
    )
    .await
    .unwrap();
    let card = until_asked(&broker, 1).await;
    write_frame(
        &mut s,
        &Request {
            v: VERSION,
            id: 3,
            call: Call::Cancel { id: 2 },
        },
    )
    .await
    .unwrap();
    loop {
        let r: Response = read_frame(&mut s).await.unwrap().unwrap();
        if r.id == 2 && !matches!(r.answer, Answer::Waiting { .. }) {
            assert!(
                matches!(&r.answer, Answer::Failed { error } if error.code == "cancelled"),
                "{r:?}"
            );
            break;
        }
    }
    until_settled(&broker, card.id).await;
    assert_eq!(
        broker.decide(card.id, true, false).await.unwrap_err().code,
        "not_waiting"
    );
    write_frame(
        &mut s,
        &Request {
            v: VERSION,
            id: 4,
            call: Call::Tool {
                name: "reminders_list".into(),
                arguments: json!({}),
            },
        },
    )
    .await
    .unwrap();
    let r: Response = read_frame(&mut s).await.unwrap().unwrap();
    assert!(
        matches!(r.answer, Answer::Done { .. }),
        "the channel goes on: {r:?}"
    );
    assert_eq!(pending(&*broker.host().library().lock().await, "notes"), 0);
}

/// Finding 1, `skykeep mcp`'s side: a call the AI app cancels (or gives up on) tells the app
/// to stop it, so the change stops waiting.
#[cfg(unix)]
#[tokio::test]
async fn skykeep_mcp_stops_a_call_the_ai_app_cancelled() {
    use crate::mcp::Link;
    use crate::protocol::{Answer, Call};
    let (broker, key) = broker_with(&[("reminders", Level::Add)], Duration::from_secs(60)).await;
    let (endpoint, _dir) = listening(&broker).await;
    let link = Link::start(crate::channel::connect(&endpoint).await.unwrap());
    let never = tokio_util::sync::CancellationToken::new();
    let hello = link
        .request(
            Call::Hello { key },
            &|_| {},
            Duration::from_secs(5),
            &never,
            None,
        )
        .await
        .unwrap();
    assert!(matches!(hello, Answer::Welcome { .. }));
    let cancel = tokio_util::sync::CancellationToken::new();
    let calling = {
        let (link, cancel) = (Arc::clone(&link), cancel.clone());
        tokio::spawn(async move {
            let call = Call::Tool {
                name: "reminders_create".into(),
                arguments: json!({ "reminders": [{ "title": "Stopped" }] }),
            };
            link.request(call, &|_| {}, Duration::from_secs(60), &cancel, None)
                .await
        })
    };
    let card = until_asked(&broker, 1).await;
    cancel.cancel();
    assert_eq!(calling.await.unwrap().unwrap_err().code, "cancelled");
    until_settled(&broker, card.id).await;
    assert_eq!(
        broker.decide(card.id, true, false).await.unwrap_err().code,
        "not_waiting"
    );
}

/// Finding 6: a program that connects and says nothing is let go after a few seconds; one
/// connection open in more than four places at once is refused the fifth.
#[cfg(unix)]
#[tokio::test]
async fn the_channel_has_limits() {
    use crate::protocol::{read_frame, write_frame, Answer, Call, Request, Response, VERSION};
    let (broker, key) = broker_with(&[("notes", Level::Read)], Duration::from_secs(1)).await;
    let (endpoint, _dir) = listening(&broker).await;
    let mut silent = crate::channel::connect(&endpoint).await.unwrap();
    let ended = tokio::time::timeout(
        broker::HELLO_WITHIN + Duration::from_secs(2),
        read_frame::<_, Response>(&mut silent),
    )
    .await
    .expect("let go");
    assert!(ended.unwrap().is_none(), "closed without an answer");

    let mut open = Vec::new();
    for _ in 0..broker::SOCKETS_PER_CLIENT {
        open.push(said_hello(&endpoint, &key).await);
    }
    let mut fifth = crate::channel::connect(&endpoint).await.unwrap();
    write_frame(
        &mut fifth,
        &Request {
            v: VERSION,
            id: 1,
            call: Call::Hello { key: key.clone() },
        },
    )
    .await
    .unwrap();
    let r: Response = read_frame(&mut fifth).await.unwrap().unwrap();
    assert!(
        matches!(&r.answer, Answer::Failed { error } if error.code == "busy"),
        "{r:?}"
    );
    drop(open.pop());
    tokio::time::sleep(Duration::from_millis(100)).await;
    said_hello(&endpoint, &key).await;
}

/// `skykeep mcp` end to end: an MCP client over a pipe, `skykeep mcp`'s server, the private
/// channel (a real Unix socket), and the broker. Tools are listed with their hints and
/// schemas; a read answers structured content and the same JSON as text; a call with no key
/// says what to do.
#[cfg(unix)]
#[tokio::test]
async fn skykeep_mcp_end_to_end() {
    use crate::channel::{Endpoint, Listener};
    use crate::mcp::{self, Config};
    use rmcp::model::CallToolRequestParams;
    use rmcp::ServiceExt;

    let (broker, key) = broker_with(&[("notes", Level::Read)], Duration::from_secs(1)).await;
    let dir = tempfile::tempdir().unwrap();
    let endpoint = Endpoint::at(dir.path().join("connections/channel.sock"));
    let listener = Listener::bind(&endpoint).unwrap();
    tokio::spawn(Arc::clone(&broker).serve(listener));

    let connect = |key: Option<String>| {
        let endpoint = endpoint.clone();
        async move {
            let (server_io, client_io) = tokio::io::duplex(1 << 16);
            let config = Config {
                endpoint: Some(endpoint),
                key,
                launch: None,
                version: "0.0.0-test".into(),
            };
            tokio::spawn(async move { mcp::serve(config, server_io).await });
            ().serve(client_io).await.unwrap()
        }
    };

    let client = connect(Some(key)).await;
    let listed = client.list_tools(None).await.unwrap().tools;
    assert_eq!(listed.len(), tools::TOOLS.len());
    let search = listed.iter().find(|t| t.name == "notes_search").unwrap();
    let hints = search.annotations.as_ref().unwrap();
    assert_eq!(
        (
            hints.read_only_hint,
            hints.destructive_hint,
            hints.open_world_hint
        ),
        (Some(true), Some(false), Some(false))
    );
    assert!(search.output_schema.is_some());
    let create = listed.iter().find(|t| t.name == "notes_create").unwrap();
    assert_eq!(
        create.annotations.as_ref().unwrap().read_only_hint,
        Some(false)
    );

    let mut args = serde_json::Map::new();
    args.insert("query".into(), json!("shopping"));
    let result = client
        .call_tool(CallToolRequestParams::new("notes_search").with_arguments(args))
        .await
        .unwrap();
    assert_eq!(result.is_error, Some(false));
    let structured = result.structured_content.clone().unwrap();
    assert_eq!(structured["notes"].as_array().unwrap().len(), 2);
    let text = result.content[0].as_text().unwrap().text.clone();
    assert_eq!(serde_json::from_str::<Value>(&text).unwrap(), structured);

    let denied = client
        .call_tool(CallToolRequestParams::new("reminders_list"))
        .await
        .unwrap();
    assert_eq!(denied.is_error, Some(true));
    let said = &denied.content[0].as_text().unwrap().text;
    assert!(said.contains("Next step:"), "{said}");
    client.cancel().await.unwrap();

    let keyless = connect(None).await;
    let result = keyless
        .call_tool(CallToolRequestParams::new("skykeep_status"))
        .await
        .unwrap();
    assert_eq!(result.is_error, Some(true));
    assert!(result.content[0]
        .as_text()
        .unwrap()
        .text
        .contains("SKYKEEP_CONNECTION"));
    keyless.cancel().await.unwrap();
}

/// A side speaking another version of the channel's protocol is told so, with what to do,
/// and nothing else is answered.
#[cfg(unix)]
#[tokio::test]
async fn another_protocol_version_is_refused_with_words() {
    use crate::channel::{connect, Endpoint, Listener};
    use crate::protocol::{read_frame, write_frame, Answer, Call, Request, Response};
    let (broker, key) = broker_with(&[], Duration::from_secs(1)).await;
    let dir = tempfile::tempdir().unwrap();
    let endpoint = Endpoint::at(dir.path().join("c/channel.sock"));
    tokio::spawn(Arc::clone(&broker).serve(Listener::bind(&endpoint).unwrap()));
    let mut s = connect(&endpoint).await.unwrap();
    write_frame(
        &mut s,
        &Request {
            v: 99,
            id: 1,
            call: Call::Hello { key },
        },
    )
    .await
    .unwrap();
    let r: Response = read_frame(&mut s).await.unwrap().unwrap();
    match r.answer {
        Answer::Failed { error } => assert_eq!(error.code, "version"),
        other => panic!("{other:?}"),
    }
    assert!(
        read_frame::<_, Response>(&mut s).await.unwrap().is_none(),
        "closed after"
    );
}

/// A read answers while a sync pass holds the library (it goes to a reader beside it), and is
/// written to Activity once the pass is in, never making the AI app wait on it.
#[tokio::test]
async fn a_read_never_waits_behind_a_sync_pass() {
    let dir = tempfile::tempdir().unwrap();
    {
        let mut l = Library::open(dir.path()).unwrap();
        l.put_reminder_lists(&[quince_core::reminders::ReminderList {
            guid: "L1".into(),
            title: "Groceries".into(),
            enabled: true,
            ..Default::default()
        }])
        .unwrap();
    }
    let host = TestHost {
        library: LibraryLock::new(Library::open(dir.path()).unwrap(), Some(dir.path().into())),
        told: Mutex::new(Told::default()),
        asking: tokio::sync::Notify::new(),
    };
    let broker = Broker::with_wait(host, Duration::from_secs(1));
    let (id, key) = new_key();
    {
        let mut l = broker.host().library().lock().await;
        l.connection_add(&id, "Claude", Kind::Mcp, &key_hash(&key), NOW)
            .unwrap();
        l.connection_set_level(&id, "reminders", Level::Read)
            .unwrap();
    }
    let s = session(&broker, &key).await;
    let pass = broker.host().library().lock_for_pass().await;
    let answer = tokio::time::timeout(
        Duration::from_secs(2),
        broker.call(&s, "reminders_list", &json!({}), &|_| {}),
    )
    .await
    .expect("answered beside the pass")
    .unwrap();
    assert_eq!(answer["lists"][0]["title"], "Groceries");
    drop(pass);
    for _ in 0..200 {
        let lines = broker
            .host()
            .library()
            .lock()
            .await
            .activities(None, None, 5)
            .unwrap();
        if lines.iter().any(|a| a.what == "read") {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("the read was never written to Activity");
}
