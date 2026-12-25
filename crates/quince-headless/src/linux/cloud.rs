//! The account-bound cloud worker. Only the online host starts it.
//! One worker serializes refresh and outbox dispatch; the MCP never holds
//! a library lock across a network call.
use super::*;
use quince_sync::{calendar, contacts, notes, reminders};
use std::time::Duration;
use tokio::sync::Mutex;

pub(super) async fn worker(broker: Arc<Broker<Headless>>, dir: PathBuf) {
    let host = broker.host();
    loop {
        match tokio::time::timeout(Duration::from_secs(300), cycle(host.library(), &dir)).await {
            Ok(Ok(())) => (),
            Ok(Err(_)) => {
                eprintln!("Skykeep: cloud sync incomplete; check session and service status")
            }
            Err(_) => eprintln!("Skykeep: cloud sync timed out"),
        }
        tokio::select! {
            () = host.2.notified() => (),
            () = tokio::time::sleep(Duration::from_secs(300)) => (),
        }
    }
}

async fn cycle(data: &LibraryLock, dir: &Path) -> Result<()> {
    let mut client = quince_auth::Client::new(&dir.join("headless-auth"))?;
    ensure!(
        client.has_stored_session() && client.resume().await? && client.unsaved().is_none(),
        "session unavailable"
    );
    let ctx = pass::Ctx::new(
        client.http().clone(),
        client.service_params(),
        client.session().service_url("ckdatabasews"),
        client.data_access_missing(),
        &pass::NoHooks,
    );
    let owner = ctx.account.as_deref().context("missing account")?;
    ensure!(
        pass::owned(&*data.lock().await, Some(owner)),
        "wrong account"
    );
    let lock = Mutex::new(());
    let mut ok = true;
    for service in SERVICES {
        let root = match service {
            "calendar" | "contacts" => client.session().service_url(service),
            _ => ctx.cloudkit.clone(),
        };
        let Some(root) = root.filter(|_| !ctx.waits(service)) else {
            eprintln!("Skykeep: {service} unavailable");
            ok = false;
            continue;
        };
        if service != "contacts" {
            let report = queue::drain_as(data, service, &lock, owner, |p| {
                let ctx = &ctx;
                let root = &root;
                async move {
                    let params = ctx.params.clone();
                    match service {
                        pass::REMINDERS => send_reminder(data, ctx, root, p).await,
                        pass::NOTES => notes::send(data, &ctx.http, root, params, p).await,
                        "calendar" => calendar::send(data, &ctx.http, root, params, &p)
                            .await
                            .map(|_| ()),
                        _ => unreachable!(),
                    }
                }
            })
            .await;
            if !report.outcome.is_clear() || !report.refused.is_empty() {
                ok = false;
                eprintln!(
                    "Skykeep: {service} outbox incomplete: {} refused",
                    report.refused.len()
                );
            } else if report.sent {
                eprintln!("Skykeep: {service} outbox sent");
            }
        }
        let report = match service {
            "calendar" => calendar_pass(data, &ctx, &root).await,
            "contacts" => contact_pass(data, &ctx, &root).await,
            _ => pass::run(service, &ctx, data, &lock).await,
        };
        eprintln!("Skykeep: {service} sync {:?}", report.outcome);
        ok &= report.outcome == pass::Outcome::Ok;
    }
    ensure!(ok, "incomplete sync");
    Ok(())
}

async fn calendar_pass(data: &LibraryLock, ctx: &pass::Ctx<'_>, root: &str) -> pass::Report {
    let zone = jiff::tz::TimeZone::system();
    let today = jiff::Timestamp::now().to_zoned(zone.clone()).date();
    let start = today
        .first_of_month()
        .checked_sub(jiff::Span::new().months(1))
        .unwrap_or(today);
    let end = today
        .checked_add(jiff::Span::new().months(3))
        .unwrap_or(today)
        .last_of_month();
    let fetched = quince_icloud::sync::fetch_calendar(
        &ctx.http,
        root,
        ctx.params.clone(),
        &start.to_string(),
        &end.to_string(),
        zone.iana_name().unwrap_or("UTC"),
    )
    .await;
    pass::store("calendar", data, ctx, fetched, |db, snapshot| {
        quince_icloud::sync::apply_calendar(db, snapshot)?;
        calendar::replay(db, "calendar")?;
        Ok("calendar".into())
    })
    .await
}

async fn contact_pass(data: &LibraryLock, ctx: &pass::Ctx<'_>, root: &str) -> pass::Report {
    use quince_icloud::contacts::{self as book, Pass, Tokens};
    let since = pass::token(data, "contacts")
        .await
        .and_then(|s| Tokens::from_stored(&s));
    let full = since.is_none();
    let fetched = book::pass(&ctx.http, root, ctx.params.clone(), since).await;
    pass::store("contacts", data, ctx, fetched, move |db, snapshot| {
        let tokens = match snapshot {
            Pass::Read(cards, tokens) => {
                book::apply(db, cards)?;
                tokens
            }
            Pass::Unchanged(tokens) => tokens,
        };
        db.mark_synced("contacts", Some(&tokens.stored()))?;
        contacts::replay(db)?;
        if full {
            db.mark_full_sync("contacts")?;
        }
        Ok("contacts".into())
    })
    .await
}

// Scope timed creation to this host. Keep desktop/mobile edit semantics intact.
async fn send_reminder(
    data: &LibraryLock,
    ctx: &pass::Ctx<'_>,
    root: &str,
    p: quince_core::outbox::Pending,
) -> quince_icloud::Result<()> {
    use quince_icloud::reminders::set_alarm_cloudkit;
    let create: Option<reminders::Create> = (p.kind == "create")
        .then(|| serde_json::from_str(&p.payload).map_err(|e| queue::unreadable(&e)))
        .transpose()?;
    let record = p.record.clone();
    let mut schedule = create.as_ref().and_then(|c| timed(&record, c));
    if create.is_some()
        && serde_json::from_str::<serde_json::Value>(&p.payload)
            .map_err(|e| queue::unreadable(&e))?
            .get("urgent")
            == Some(&serde_json::Value::Bool(true))
    {
        let s = schedule
            .as_mut()
            .ok_or_else(|| quince_icloud::Error::Refused("Urgent alarm requires a time.".into()))?;
        s.urgent = true;
        require_private_list(&*data.lock().await, s.list)?;
        return s.create_urgent(&ctx.http, root, ctx.params.clone()).await;
    }
    if let Some(s) = schedule.as_ref().filter(|_| p.tries > 1) {
        match s.verify(&ctx.http, root, ctx.params.clone()).await {
            Ok(()) => return Ok(()),
            Err(quince_icloud::Error::Conflict) => (),
            Err(e) => return Err(e),
        }
    }
    reminders::send(data, &ctx.http, root, ctx.params.clone(), p).await?;
    if let Some(s) = schedule {
        let tz = jiff::tz::TimeZone::system();
        set_alarm_cloudkit(
            &ctx.http,
            root,
            ctx.params.clone(),
            s.record,
            Some(s.due),
            tz.iana_name().unwrap_or("UTC"),
        )
        .await?;
        s.verify(&ctx.http, root, ctx.params.clone()).await?;
    }
    Ok(())
}

fn require_private_list(db: &Library, list: &str) -> quince_icloud::Result<()> {
    if db.sharing(Place::ReminderList, list)? != Some(Sharing::Private)
        || !db
            .reminder_lists()?
            .iter()
            .any(|l| l.guid == list && l.enabled)
    {
        return Err(quince_icloud::Error::Refused(
            "Urgent alarm requires a private list.".into(),
        ));
    }
    Ok(())
}

fn timed<'a>(
    record: &'a str,
    c: &'a reminders::Create,
) -> Option<quince_icloud::reminders::scheduled::Scheduled<'a>> {
    Some(quince_icloud::reminders::scheduled::Scheduled {
        record,
        list: &c.list_guid,
        title: &c.title,
        due: c.due_at.filter(|_| c.all_day == Some(false))?,
        urgent: false,
        flagged: c.flagged.unwrap_or(false),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn timed_only_for_explicit_clock_time() {
        let mut c = reminders::Create {
            list_guid: "L2".into(),
            title: "Visit".into(),
            due_at: None,
            all_day: Some(false),
            flagged: Some(true),
        };
        assert!(timed("R", &c).is_none());
        c.due_at = Some(1925035200);
        for all in [Some(true), None] {
            c.all_day = all;
            assert!(timed("R", &c).is_none());
        }
        c.all_day = Some(false);
        let s = timed("R", &c).unwrap();
        assert_eq!(
            (s.record, s.list, s.due, s.urgent, s.flagged),
            ("R", "L2", 1925035200, false, true)
        );
    }

    #[test]
    fn retry_keeps_the_same_creation_and_record() -> Result<()> {
        let mut db = Library::in_memory()?;
        let c = reminders::Create {
            list_guid: "L2".into(),
            title: "Visit".into(),
            due_at: Some(1925035200),
            all_day: Some(false),
            flagged: Some(false),
        };
        let id = reminders::record_reminder_create(&mut db, &c)?;
        for n in 1..=2 {
            let p = db.outbox_take(pass::REMINDERS)?.unwrap();
            assert_eq!(p.tries, n);
            assert_eq!(p.record, id);
            assert_eq!(serde_json::from_str::<reminders::Create>(&p.payload)?, c);
        }
        Ok(())
    }
}
