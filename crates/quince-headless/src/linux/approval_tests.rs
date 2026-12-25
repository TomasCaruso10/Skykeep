//! Drive the real stdio handler over a duplex pipe and the real private socket.
//! All approvals are for disposable libraries; no account or cloud is involved.
use super::*;
use quince_core::reminders::ReminderList;
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream};

fn fixture() -> Result<(Library, String)> {
    let mut db = Library::in_memory()?;
    db.put_reminder_lists(
        &[("L1", "Private"), ("L2", "Sibling")].map(|(guid, title)| ReminderList {
            guid: guid.into(),
            title: title.into(),
            enabled: true,
            ..Default::default()
        }),
    )?;
    db.set_shares(
        Place::ReminderList,
        &["L1", "L2"].map(|guid| (guid.to_owned(), Some(String::new()))),
    )?;
    let key = interactive(&mut db, "Private")?;
    Ok((db, key))
}

struct Wire {
    stream: BufReader<DuplexStream>,
    host: Arc<Broker<Headless>>,
    _dir: tempfile::TempDir,
}

impl Wire {
    async fn new(wait: u64) -> Result<Self> {
        let (db, key) = fixture()?;
        Self::start(wait, db, key).await
    }
    async fn start(wait: u64, db: Library, key: String) -> Result<Self> {
        let dir = tempfile::tempdir()?;
        let lists = scopes(&db)?;
        let host = Broker::with_wait(
            Headless(
                LibraryLock::new(db, Some(dir.path().into())),
                lists,
                Default::default(),
            ),
            std::time::Duration::from_secs(wait),
        );
        let endpoint = endpoint(dir.path());
        tokio::spawn(host.clone().serve(Listener::bind(&endpoint)?));
        let (server, client) = tokio::io::duplex(65_536);
        tokio::spawn(mcp::serve(
            mcp::Config {
                endpoint: Some(endpoint),
                key: Some(key),
                launch: None,
                version: "test".into(),
            },
            server,
        ));
        Ok(Self {
            stream: BufReader::new(client),
            host,
            _dir: dir,
        })
    }
    async fn send(&mut self, mut data: Value) {
        data["jsonrpc"] = json!("2.0");
        self.stream
            .get_mut()
            .write_all(format!("{data}\n").as_bytes())
            .await
            .unwrap();
    }
    async fn recv(&mut self) -> Value {
        let mut line = String::new();
        let n = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            self.stream.read_line(&mut line),
        )
        .await
        .unwrap()
        .unwrap();
        assert_ne!(n, 0, "MCP closed");
        serde_json::from_str(&line).unwrap()
    }
    async fn legacy(&mut self, caps: Value) {
        self.send(json!({"id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","clientInfo":{"name":"test","version":"1"},"capabilities":caps}})).await;
        assert_eq!(self.recv().await["id"], 1);
        self.send(json!({"method":"notifications/initialized"}))
            .await;
    }
    async fn call(&mut self, id: u64, params: Value) -> Value {
        self.send(json!({"id":id,"method":"tools/call","params":params}))
            .await;
        self.recv().await
    }
    async fn count(&self) -> usize {
        self.host
            .host()
            .library()
            .lock()
            .await
            .outbox_all_pending()
            .unwrap()
            .len()
    }
}

fn create() -> Value {
    json!({"name":"reminders_create","arguments":{"requestId":"unique","reminders":[{"title":"Call Pat","due":"2031-01-02T12:30:00Z"}]}})
}

fn modern() -> Value {
    let mut params = create();
    params["_meta"] = json!({"io.modelcontextprotocol/protocolVersion":"2026-07-28","io.modelcontextprotocol/clientInfo":{"name":"test","version":"1"},"io.modelcontextprotocol/clientCapabilities":{"elicitation":{"form":{}}}});
    params
}

#[tokio::test]
async fn private_reads_exclude_siblings_and_never_fall_back_to_today() -> Result<()> {
    let mut w = Wire::new(3).await?;
    w.legacy(json!({})).await;
    let read = w.call(2, json!({"name":"reminders_list"})).await;
    assert_eq!(
        read["result"]["structuredContent"]["lists"],
        json!([{"id":"L1","title":"Private"}]),
        "{read}"
    );
    assert!(!read.to_string().contains("Sibling"));
    for params in [
        json!({"name":"reminders_list","arguments":{"list":"L2"}}),
        json!({"name":"reminders_create","arguments":{"list":"L2","reminders":[{"title":"No"}]}}),
        json!({"name":"reminders_create","arguments":{"reminders":[{"title":"A"},{"title":"B"}]}}),
        json!({"name":"reminders_complete","arguments":{}}),
        json!({"name":"notes_search","arguments":{}}),
        json!({"name":"calendar_events","arguments":{}}),
    ] {
        let result = w.call(3, params).await;
        assert_eq!(result["result"]["isError"], true, "{result}");
    }
    assert_eq!(w.count().await, 0);
    Ok(())
}

#[tokio::test]
async fn legacy_decisions_are_explicit_and_retries_do_not_duplicate() -> Result<()> {
    for (reply, allowed) in [
        (json!({"action":"accept","content":{}}), true),
        (json!({"action":"decline"}), false),
        (json!({"action":"cancel"}), false),
        (json!({"action":"accept"}), false),
        (json!({"action":"accept","content":{"allow":false}}), false),
    ] {
        let mut w = Wire::new(3).await?;
        w.legacy(json!({"elicitation":{"form":{}}})).await;
        let prompt = w.call(2, create()).await;
        assert_eq!(prompt["method"], "elicitation/create", "{prompt}");
        assert!(prompt["params"]["message"]
            .as_str()
            .unwrap()
            .contains("Call Pat"));
        assert_eq!(prompt["params"]["requestedSchema"]["properties"], json!({}));
        assert_eq!(w.count().await, 0);
        w.send(json!({"id":prompt["id"],"result":reply})).await;
        let result = w.recv().await;
        assert_eq!(result["result"]["isError"], !allowed, "{result}");
        assert_eq!(w.count().await, usize::from(allowed));
        if allowed {
            assert_eq!(result["result"]["structuredContent"]["status"], "queued");
            assert!(result["result"]["structuredContent"]["message"]
                .as_str()
                .unwrap()
                .contains("Queued locally"));
            let retry = w.call(3, create()).await;
            assert_eq!(retry["result"]["isError"], false, "{retry}");
            assert_eq!(w.count().await, 1);
        }
    }
    Ok(())
}

#[tokio::test]
async fn missing_capability_and_url_only_do_not_write() -> Result<()> {
    for caps in [json!({}), json!({"elicitation":{"url":{}}})] {
        let mut w = Wire::new(3).await?;
        w.legacy(caps).await;
        let result = w.call(2, create()).await;
        assert_eq!(result["result"]["isError"], true, "{result}");
        assert_eq!(w.count().await, 0);
    }
    Ok(())
}

#[tokio::test]
async fn sharing_change_while_awaiting_the_person_prevents_commit() -> Result<()> {
    let mut w = Wire::new(3).await?;
    w.legacy(json!({"elicitation":{}})).await;
    let prompt = w.call(2, create()).await;
    assert_eq!(prompt["method"], "elicitation/create", "{prompt}");
    w.host.host().library().lock().await.set_shares(
        Place::ReminderList,
        &[("L1".into(), Some("new-share".into()))],
    )?;
    w.send(json!({"id":prompt["id"],"result":{"action":"accept","content":{}}}))
        .await;
    assert_eq!(w.recv().await["result"]["isError"], true);
    assert_eq!(w.count().await, 0);
    Ok(())
}

#[tokio::test]
async fn expired_prompt_does_not_allow_a_late_reply() -> Result<()> {
    let mut w = Wire::new(1).await?;
    w.legacy(json!({"elicitation":{}})).await;
    let prompt = w.call(2, create()).await;
    assert_eq!(prompt["method"], "elicitation/create", "{prompt}");
    let result = w.recv().await;
    assert_eq!(result["result"]["isError"], true, "{result}");
    w.send(json!({"id":prompt["id"],"result":{"action":"accept","content":{}}}))
        .await;
    let read = w.call(3, json!({"name":"reminders_list"})).await;
    assert_eq!(read["result"]["isError"], false, "{read}");
    assert_eq!(w.count().await, 0);
    Ok(())
}

#[tokio::test]
async fn modern_confirmation_is_bound_to_arguments_and_consumed_once() -> Result<()> {
    for (changed, action) in [(false, "accept"), (true, "accept"), (false, "decline")] {
        let mut w = Wire::new(3).await?;
        let mut p = modern();
        let question = w.call(1, p.clone()).await;
        assert_eq!(
            question["result"]["resultType"], "input_required",
            "{question}"
        );
        assert_eq!(
            question["result"]["inputRequests"]["confirm"]["method"],
            "elicitation/create"
        );
        assert_eq!(w.count().await, 0);
        p["requestState"] = question["result"]["requestState"].clone();
        p["inputResponses"] = json!({"confirm":{"action":action,"content":{}}});
        if changed {
            p["arguments"]["reminders"][0]["title"] = json!("Other");
        }
        let result = w.call(2, p.clone()).await;
        let allowed = !changed && action == "accept";
        assert_eq!(result["result"]["isError"], !allowed, "{result}");
        assert_eq!(w.call(3, p).await["result"]["isError"], true);
        assert_eq!(w.count().await, usize::from(allowed));
    }
    Ok(())
}

#[tokio::test]
async fn simultaneous_prompts_can_be_answered_out_of_order() -> Result<()> {
    let mut w = Wire::new(10).await?;
    w.legacy(json!({"elicitation":{"form":{}}})).await;
    let first = w.call(2, create()).await;
    let mut other = create();
    other["arguments"]["reminders"][0]["title"] = json!("Second");
    other["arguments"]["requestId"] = json!("second");
    let second = w.call(3, other).await;
    assert_ne!(first["id"], second["id"]);
    assert_eq!(w.count().await, 0);
    w.send(json!({"id":second["id"],"result":{"action":"accept","content":{}}}))
        .await;
    let accepted = w.recv().await;
    assert_eq!(accepted["id"], 3);
    assert_eq!(accepted["result"]["isError"], false, "{accepted}");
    w.send(json!({"id":first["id"],"result":{"action":"decline"}}))
        .await;
    let refused = w.recv().await;
    assert_eq!(refused["id"], 2);
    assert_eq!(refused["result"]["isError"], true);
    let db = w.host.host().library().lock().await;
    let items = db.reminders_in("L1", true)?;
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].title, "Second");
    Ok(())
}

#[tokio::test]
async fn closing_the_client_abandons_the_request() -> Result<()> {
    let mut w = Wire::new(30).await?;
    w.legacy(json!({"elicitation":{"form":{}}})).await;
    assert_eq!(w.call(2, create()).await["method"], "elicitation/create");
    let host = w.host.clone();
    assert_eq!(host.approvals().await.unwrap().len(), 1);
    drop(w.stream);
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        while !host.approvals().await.unwrap().is_empty() {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await?;
    assert!(host
        .host()
        .library()
        .lock()
        .await
        .outbox_all_pending()?
        .is_empty());
    Ok(())
}

#[test]
fn scoped_grant_survives_restart_but_not_disabled_approval_or_new_sharing() -> Result<()> {
    use quince_core::connections::Options;
    let dir = tempfile::tempdir()?;
    let mut db = Library::open(dir.path())?;
    db.put_reminder_lists(&[ReminderList {
        guid: "L1".into(),
        title: "Personal".into(),
        enabled: true,
        ..Default::default()
    }])?;
    assert!(interactive(&mut db, "Personal").is_err());
    db.set_shares(Place::ReminderList, &[("L1".into(), Some(String::new()))])?;
    interactive(&mut db, "Personal")?;
    let id = db.connections()?[0].id.clone();
    drop(db);
    let mut db = Library::open(dir.path())?;
    assert_eq!(scopes(&db)?[&id], "L1");
    db.connection_set_options(
        &id,
        &Options {
            ask_changes: Some(false),
            ..Default::default()
        },
    )?;
    assert!(scopes(&db).is_err());
    db.connection_set_options(
        &id,
        &Options {
            ask_changes: Some(true),
            ..Default::default()
        },
    )?;
    db.set_shares(Place::ReminderList, &[("L1".into(), Some("shared".into()))])?;
    assert!(scopes(&db).is_err());
    Ok(())
}

#[tokio::test]
async fn decision_on_another_socket_with_the_same_key_is_ignored() -> Result<()> {
    use quince_connect::{
        channel::connect,
        protocol::{self, read_frame, write_frame, Answer, Call, Request, Response},
    };
    let dir = tempfile::tempdir()?;
    let (db, key) = fixture()?;
    let host = broker(db, dir.path())?;
    let endpoint = endpoint(dir.path());
    tokio::spawn(host.clone().serve(Listener::bind(&endpoint)?));
    let frame = |id, call| Request {
        v: protocol::VERSION,
        id,
        call,
    };
    let mut first = connect(&endpoint).await?;
    let mut other = connect(&endpoint).await?;
    for s in [&mut first, &mut other] {
        write_frame(s, &frame(1, Call::Hello { key: key.clone() })).await?;
        let welcome: Response = read_frame(s).await?.unwrap();
        assert!(matches!(welcome.answer, Answer::Welcome { .. }));
    }
    write_frame(
        &mut first,
        &frame(
            2,
            Call::Tool {
                name: "reminders_create".into(),
                arguments: create()["arguments"].clone(),
            },
        ),
    )
    .await?;
    let response: Response = read_frame(&mut first).await?.unwrap();
    let Answer::Confirm { challenge, .. } = response.answer else {
        panic!("missing prompt");
    };
    write_frame(
        &mut other,
        &frame(
            2,
            Call::Decision {
                challenge: challenge.clone(),
                allow: true,
            },
        ),
    )
    .await?;
    write_frame(
        &mut other,
        &frame(
            3,
            Call::Tool {
                name: "reminders_list".into(),
                arguments: json!({}),
            },
        ),
    )
    .await?;
    let result: Response = read_frame(&mut other).await?.unwrap();
    assert!(matches!(result.answer, Answer::Done { .. }));
    assert_eq!(host.approvals().await.unwrap().len(), 1);
    write_frame(
        &mut first,
        &frame(
            3,
            Call::Decision {
                challenge,
                allow: false,
            },
        ),
    )
    .await?;
    let result: Response = read_frame(&mut first).await?.unwrap();
    let result = if matches!(result.answer, Answer::Waiting { .. }) {
        read_frame(&mut first).await?.unwrap()
    } else {
        result
    };
    assert!(matches!(result.answer, Answer::Failed { .. }));
    assert!(host
        .host()
        .library()
        .lock()
        .await
        .outbox_all_pending()?
        .is_empty());
    Ok(())
}

#[tokio::test]
async fn urgent_confirmation_keeps_intent_in_one_outbox_row() -> Result<()> {
    let mut w = Wire::new(5).await?;
    w.legacy(json!({"elicitation":{"form":{}}})).await;
    let mut p = create();
    p["arguments"]["reminders"][0]["urgent"] = json!(true);
    let prompt = w.call(2, p.clone()).await;
    assert!(prompt["params"]["message"]
        .as_str()
        .unwrap()
        .contains("URGENT"));
    w.send(json!({"id":prompt["id"],"result":{"action":"accept","content":{}}}))
        .await;
    let result = w.recv().await;
    assert_eq!(
        result["result"]["structuredContent"]["status"], "queued",
        "{result}"
    );
    assert_eq!(w.call(3, p).await["result"]["isError"], false);
    let pending = w.host.host().library().lock().await.outbox_all_pending()?;
    assert_eq!(pending.len(), 1);
    assert_eq!(
        serde_json::from_str::<Value>(&pending[0].payload)?["urgent"],
        true
    );
    Ok(())
}
#[tokio::test]
async fn unsupported_urgency_is_not_a_normal_reminder() -> Result<()> {
    let mut w = Wire::new(5).await?;
    w.legacy(json!({"elicitation":{"form":{}}})).await;
    let mut p = create();
    p["arguments"]["reminders"][0]["urgent"] = json!(true);
    p["arguments"]["reminders"][0]["due"] = json!("2031-01-02");
    let result = w.call(2, p).await;
    assert_eq!(result["result"]["isError"], true, "{result}");
    let mut misplaced = create();
    misplaced["arguments"]["urgent"] = json!(true);
    assert_eq!(w.call(3, misplaced).await["result"]["isError"], true);
    assert_eq!(w.count().await, 0);
    Ok(())
}

#[tokio::test]
async fn cancelled_request_cannot_accept_a_late_answer() -> Result<()> {
    let mut w = Wire::new(30).await?;
    w.legacy(json!({"elicitation":{"form":{}}})).await;
    let prompt = w.call(2, create()).await;
    assert_eq!(prompt["method"], "elicitation/create");
    w.send(json!({"method":"notifications/cancelled","params":{"requestId":2,"reason":"user stopped"}})).await;
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        while !w.host.approvals().await.unwrap().is_empty() {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await?;
    w.send(json!({"id":prompt["id"],"result":{"action":"accept","content":{}}}))
        .await;
    w.send(json!({"id":3,"method":"tools/call","params":{"name":"reminders_list"}}))
        .await;
    loop {
        let result = w.recv().await;
        if result["id"] == 3 {
            assert_eq!(result["result"]["isError"], false);
            break;
        }
    }
    assert_eq!(w.count().await, 0);
    Ok(())
}

#[tokio::test]
async fn full_connection_runs_original_catalogue_and_confirms_each_change() -> Result<()> {
    use quince_core::{
        calendar::Calendar,
        notes::{Note, NoteFolder},
        reminders::Reminder,
    };
    let (mut db, _) = fixture()?;
    db.put_reminders(&[Reminder {
        guid: "R1".into(),
        list_guid: "L2".into(),
        title: "Milk".into(),
        ..Default::default()
    }])?;
    db.put_note_folders(&[NoteFolder {
        guid: "F1".into(),
        title: "Trips".into(),
        parent_guid: None,
        sort_order: 0,
        shared_by: None,
    }])?;
    db.put_notes(&[Note {
        guid: "N1".into(),
        folder_guid: Some("F1".into()),
        title: "Travel".into(),
        snippet: Some("Plans".into()),
        body: Some("Travel\nPlans".into()),
        locked: false,
        pinned: false,
        created_at: Some(1795000000),
        modified_at: Some(1795000000),
        editable: true,
        etag: None,
        runs: None,
        shared_by: None,
    }])?;
    db.put_calendars(&[Calendar {
        guid: "C1".into(),
        title: "Home".into(),
        enabled: true,
        writable: true,
        is_default: true,
        ..Default::default()
    }])?;
    let key = full(&mut db)?;
    let mut w = Wire::start(5, db, key).await?;
    w.legacy(json!({"elicitation":{"form":{}}})).await;
    w.send(json!({"id":2,"method":"tools/list","params":{}}))
        .await;
    assert_eq!(
        w.recv().await["result"]["tools"].as_array().unwrap().len(),
        11
    );
    for (i, (name, arguments)) in [
        ("skykeep_status", json!({})),
        ("reminders_list", json!({"list":"L2"})),
        ("notes_search", json!({"query":"Travel"})),
        ("notes_get", json!({"id":"N1"})),
        ("calendar_events", json!({})),
        ("contacts_search", json!({"query":"Pat"})),
    ]
    .into_iter()
    .enumerate()
    {
        let r = w
            .call(3 + i as u64, json!({"name":name,"arguments":arguments}))
            .await;
        assert_eq!(r["result"]["isError"], false, "{name}: {r}");
    }
    for (i, (name, mut arguments)) in [
        (
            "reminders_create",
            json!({"list":"L2","reminders":[{"title":"Dentist"}]}),
        ),
        ("reminders_complete", json!({"ids":["R1"]})),
        ("notes_append", json!({"id":"N1","text":"Packing"})),
        ("notes_create", json!({"folder":"F1","text":"Shopping"})),
        (
            "calendar_create_event",
            json!({"title":"Lunch","start":"2031-01-02T12:30:00Z"}),
        ),
    ]
    .into_iter()
    .enumerate()
    {
        arguments["requestId"] = json!(format!("change-{i}"));
        let prompt = w
            .call(20 + i as u64, json!({"name":name,"arguments":arguments}))
            .await;
        assert_eq!(prompt["method"], "elicitation/create", "{name}: {prompt}");
        assert_eq!(w.count().await, i);
        w.send(json!({"id":prompt["id"],"result":{"action":"accept","content":{}}}))
            .await;
        let result = w.recv().await;
        assert_eq!(result["result"]["isError"], false, "{name}: {result}");
        assert_eq!(w.count().await, i + 1);
    }
    Ok(())
}

#[tokio::test]
async fn full_access_preserves_urgent_confirmation_and_private_scope() -> Result<()> {
    let (mut db, _) = fixture()?;
    let key = full(&mut db)?;
    let mut w = Wire::start(5, db, key).await?;
    w.legacy(json!({"elicitation":{"form":{}}})).await;
    w.send(json!({"id":2,"method":"tools/list","params":{}}))
        .await;
    let catalog = w.recv().await;
    let tools = catalog["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 11);
    let tool = tools
        .iter()
        .find(|t| t["name"] == "reminders_create")
        .unwrap();
    assert_eq!(
        tool["inputSchema"]["properties"]["reminders"]["items"]["properties"]["urgent"]["type"],
        "boolean"
    );
    let mut p = create();
    p["arguments"]["list"] = json!("L2");
    p["arguments"]["reminders"][0]["urgent"] = json!(true);
    for due in [
        json!("2020-01-01T01:00:00Z"),
        json!("2031-01-01T01:00:15Z"),
        json!("2031-01-01"),
        Value::Null,
    ] {
        let mut bad = p.clone();
        bad["arguments"]["reminders"][0]["due"] = due;
        assert_eq!(w.call(3, bad).await["result"]["isError"], true);
    }
    let prompt = w.call(4, p).await;
    assert!(
        prompt["params"]["message"]
            .as_str()
            .unwrap()
            .contains("URGENT"),
        "{prompt}"
    );
    w.host
        .host()
        .library()
        .lock()
        .await
        .set_shares(Place::ReminderList, &[("L2".into(), Some("shared".into()))])?;
    w.send(json!({"id":prompt["id"],"result":{"action":"accept","content":{}}}))
        .await;
    assert_eq!(w.recv().await["result"]["isError"], true);
    assert_eq!(w.count().await, 0);
    Ok(())
}
