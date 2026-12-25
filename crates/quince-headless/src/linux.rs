use anyhow::{bail, ensure, Context, Result};
use quince_connect::{
    broker::{key_hash, new_key, ApprovalView, Broker, Host},
    channel::{Endpoint, Listener},
    mcp,
};
use quince_core::{
    connections::{Client, Kind, Level},
    sharing::{Place, Sharing},
    Library,
};
use quince_sync::{
    library_lock::{self, LibraryLock},
    pass, queue,
};
use std::{
    collections::HashMap,
    env, fs,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

mod cloud;

struct Headless(LibraryLock, HashMap<String, String>, tokio::sync::Notify);

impl Host for Headless {
    fn library(&self) -> &LibraryLock {
        &self.0
    }
    fn mcp_confirmations(&self, _: &str) -> bool {
        true
    }
    fn interactive_list(&self, client: &str) -> Option<&str> {
        self.1.get(client).map(String::as_str)
    }
    // No window and no implicit approval. The broker notifies the live
    // MCP call directly; wake the cloud worker after a local commit.
    fn changed(&self, _: &[&str]) {
        self.2.notify_one();
    }
    fn asked(&self, _: &ApprovalView) {}
    fn settled(&self, _: i64) {}
    fn using(&self, _: &Client, _: &str) {}
    fn activity(&self) {}
    fn paused(&self, _: &Client) {}
}

fn directory(dir: &Path) -> Result<PathBuf> {
    let meta =
        fs::symlink_metadata(dir).context("create a private state directory first (mode 0700)")?;
    ensure!(
        meta.is_dir()
            && meta.mode() & 0o077 == 0
            && meta.uid() == fs::metadata("/proc/self")?.uid(),
        "expected a private directory owned by this user"
    );
    Ok(dir.canonicalize()?)
}

fn endpoint(dir: &Path) -> Endpoint {
    Endpoint::at(dir.join("connections/headless.sock"))
}

fn reader(library: &mut Library) -> Result<String> {
    let (id, key) = new_key();
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)?
        .as_secs()
        .try_into()?;
    library.atomically(|db| -> quince_core::Result<()> {
        db.connection_add(&id, "Headless reader", Kind::Mcp, &key_hash(&key), now)?;
        db.connection_set_level(&id, pass::REMINDERS, Level::Read)
    })?;
    Ok(key)
}

fn scope_key(id: &str) -> String {
    format!("headless.private-list.{id}")
}

// A new connection, never an upgrade of a reader. Bind to a stable id rather
// than reselecting by name on restart. No fallback for unknown sharing.
fn interactive(library: &mut Library, title: &str) -> Result<String> {
    ensure!(!title.trim().is_empty(), "a list name is required");
    let lists: Vec<_> = library
        .reminder_lists()?
        .into_iter()
        .filter(|l| l.enabled && l.title == title)
        .collect();
    let [list] = lists.as_slice() else {
        bail!("expected one enabled list with that name");
    };
    ensure!(
        !list.guid.trim().is_empty()
            && !quince_core::dav::is_dav(&list.guid)
            && library.sharing(Place::ReminderList, &list.guid)? == Some(Sharing::Private),
        "list is not known private"
    );
    let (id, key) = new_key();
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)?
        .as_secs()
        .try_into()?;
    library.atomically(|db| -> quince_core::Result<()> {
        db.connection_add(&id, "Headless reminders", Kind::Mcp, &key_hash(&key), now)?;
        db.set_state(&scope_key(&id), &list.guid)?;
        db.connection_set_level(&id, pass::REMINDERS, Level::Add)
    })?;
    Ok(key)
}

const SERVICES: [&str; 4] = [pass::REMINDERS, pass::NOTES, "calendar", "contacts"];

fn full(library: &mut Library) -> Result<String> {
    let (id, key) = new_key();
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)?
        .as_secs()
        .try_into()?;
    library.atomically(|db| -> quince_core::Result<()> {
        db.connection_add(&id, "Skykeep MCP", Kind::Mcp, &key_hash(&key), now)?;
        for service in SERVICES {
            db.connection_set_level(
                &id,
                service,
                if service == "contacts" {
                    Level::Read
                } else {
                    Level::Full
                },
            )?;
        }
        db.set_state(&format!("headless.full.{id}"), "1")
    })?;
    Ok(key)
}

fn scopes(library: &Library) -> Result<HashMap<String, String>> {
    let mut scopes = HashMap::new();
    for client in library.connections()? {
        if client.removed_at.is_some() {
            continue;
        }
        if library
            .state(&format!("headless.full.{}", client.id))?
            .as_deref()
            == Some("1")
        {
            ensure!(
                client.ask_changes && library.state(&scope_key(&client.id))?.is_none(),
                "invalid full connection options"
            );
            continue;
        }
        ensure!(
            client
                .access
                .iter()
                .all(|(service, level)| *level == Level::Off
                    || (service == pass::REMINDERS && matches!(level, Level::Read | Level::Add))),
            "unexpected grants; use a dedicated headless profile"
        );
        let scope = library.state(&scope_key(&client.id))?;
        if client.level(pass::REMINDERS) == Level::Add || scope.is_some() {
            let list = scope.context("unscoped writer")?;
            ensure!(
                client.ask_changes
                    && !quince_core::dav::is_dav(&list)
                    && client.level(pass::REMINDERS) == Level::Add
                    && library.sharing(Place::ReminderList, &list)? == Some(Sharing::Private)
                    && library
                        .reminder_lists()?
                        .iter()
                        .any(|l| l.enabled && l.guid == list),
                "interactive connections require a private list and confirmation"
            );
            scopes.insert(client.id, list);
        }
    }
    Ok(scopes)
}

fn broker(mut library: Library, dir: &Path) -> Result<Arc<Broker<Headless>>> {
    let scopes = scopes(&library)?;
    // No request survives the operator's exclusive instance lock.
    library.approvals_expire_all(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)?
            .as_secs()
            .try_into()?,
    )?;
    let data = LibraryLock::new(library, Some(dir.to_owned()));
    Ok(Broker::new(Headless(data, scopes, Default::default())))
}

// Operator diagnostics only: never print a DSID, account tag, list, title or file URL.
fn snapshot(library: &Library) -> Result<String> {
    let bound = library.state(queue::ACCOUNT_KEY)?.is_some();
    let synced = library.last_synced(pass::REMINDERS)?;
    let mut private = 0;
    for list in library.reminder_lists()?.into_iter().filter(|l| l.enabled) {
        if library.sharing(Place::ReminderList, &list.guid)? == Some(Sharing::Private) {
            private += 1;
        }
    }
    let pending = library.outbox_pending(pass::REMINDERS)?.len();
    Ok(format!(
        "profile_bound={bound} last_sync_unix={} private_lists={private} pending={pending}",
        synced.map_or_else(|| "none".to_owned(), |s| s.to_string())
    ))
}

pub fn run() -> Result<()> {
    let usage =
        "usage: skykeep-headless <login|sync|status|connect|connect-add|connect-full|serve|online|mcp> <private-state-directory> [list name for connect-add]";
    let args = env::args_os().skip(1).collect::<Vec<_>>();
    ensure!(args.len() >= 2, usage);
    let command = args[0].to_str().context(usage)?;
    ensure!(
        args.len() == if command == "connect-add" { 3 } else { 2 },
        usage
    );
    let dir = directory(Path::new(&args[1]))?;
    if command == "mcp" {
        let key = match env::var(mcp::KEY_VARIABLE) {
            Ok(key) => key,
            Err(_) => {
                let path = dir.join("connection.key");
                let meta = fs::symlink_metadata(&path)?;
                ensure!(
                    meta.is_file()
                        && meta.mode() & 0o077 == 0
                        && meta.uid() == fs::metadata("/proc/self")?.uid(),
                    "expected private connection key"
                );
                fs::read_to_string(path)?.trim().to_owned()
            }
        };
        let code = mcp::run(mcp::Config {
            endpoint: Some(endpoint(&dir)),
            key: Some(key),
            launch: None,
            version: env!("CARGO_PKG_VERSION").into(),
        });
        ensure!(code == 0, "MCP transport failed");
        return Ok(());
    }
    ensure!(
        matches!(
            command,
            "login"
                | "sync"
                | "status"
                | "connect"
                | "connect-add"
                | "connect-full"
                | "serve"
                | "online"
        ),
        usage
    );
    let _lock = library_lock::hold(&dir)?.context("profile is already in use")?;
    if command == "status" {
        ensure!(dir.join("library.db").is_file(), "uninitialized profile");
        println!("{}", snapshot(&Library::open(&dir)?)?);
        return Ok(());
    }
    let mut library = Library::open(&dir)?;
    if command == "connect-add" {
        println!(
            "{}",
            interactive(&mut library, args[2].to_str().context(usage)?)?
        );
        return Ok(());
    }
    if command == "connect-full" {
        println!("{}", full(&mut library)?);
        return Ok(());
    }
    if command == "connect" {
        println!("{}", reader(&mut library)?);
        return Ok(());
    }
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?
        .block_on(async {
            match command {
                "serve" | "online" => {
                    let broker = broker(library, &dir)?;
                    if command == "online" {
                        tokio::spawn(cloud::worker(broker.clone(), dir.clone()));
                    }
                    broker.serve(Listener::bind(&endpoint(&dir))?).await;
                    bail!("private listener stopped")
                }
                "login" | "sync" => account(command, &dir, library).await,
                _ => unreachable!(),
            }
        })
}

fn claim(library: &mut Library, account: &str) -> Result<()> {
    match library.state(queue::ACCOUNT_KEY)? {
        Some(owner) => ensure!(owner == account, "another account owns this profile"),
        None => {
            ensure!(
                !library.holds_account()?,
                "refusing to claim a non-empty library"
            );
            library.set_state(queue::ACCOUNT_KEY, account)?;
        }
    }
    Ok(())
}

// Authentication only happens at the operator's terminal, never over MCP.
async fn account(command: &str, dir: &Path, mut library: Library) -> Result<()> {
    use quince_auth::{Client, SignInOutcome};
    use rpassword::prompt_password;
    use zeroize::Zeroizing;

    let mut client = Client::new(&dir.join("headless-auth"))?;
    if command == "login" {
        ensure!(
            library.state(queue::ACCOUNT_KEY)?.is_some() || !library.holds_account()?,
            "use a dedicated profile"
        );
        let id = prompt_password("Apple Account: ")?;
        let password = Zeroizing::new(prompt_password("Password: ")?);
        let outcome = client
            .sign_in(id.trim(), &password)
            .await
            .map_err(|_| anyhow::anyhow!("sign-in failed"))?;
        drop(password);
        if outcome == SignInOutcome::NeedsTwoFactor {
            let code = Zeroizing::new(prompt_password("Verification code: ")?);
            client
                .submit_two_factor(code.trim())
                .await
                .map_err(|_| anyhow::anyhow!("verification failed"))?;
        }
    } else {
        ensure!(
            client.has_stored_session()
                && client
                    .resume()
                    .await
                    .map_err(|_| anyhow::anyhow!("session check failed"))?,
            "sign in first"
        );
    }
    ensure!(
        client.unsaved().is_none(),
        "session not saved; check the system keyring"
    );
    let ctx = pass::Ctx::new(
        client.http().clone(),
        client.service_params(),
        client.session().service_url("ckdatabasews"),
        client.data_access_missing(),
        &pass::NoHooks,
    );
    let owner = ctx.account.as_deref().context("session has no account")?;
    claim(&mut library, owner)?;
    if command == "sync" {
        let data = LibraryLock::new(library, Some(dir.to_owned()));
        let report = pass::run(pass::REMINDERS, &ctx, &data, &tokio::sync::Mutex::new(())).await;
        ensure!(
            report.outcome == pass::Outcome::Ok,
            "reminders sync: {:?}",
            report.outcome
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use quince_core::reminders::ReminderList;
    use serde_json::json;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn status_does_not_leak_identifiers_or_assume_unknown_lists_are_private() -> Result<()> {
        let mut db = Library::in_memory()?;
        claim(&mut db, "sensitive-account")?;
        db.put_reminder_lists(&[ReminderList {
            guid: "sensitive-id".into(),
            title: "sensitive-title".into(),
            enabled: true,
            ..Default::default()
        }])?;
        assert_eq!(
            snapshot(&db)?,
            "profile_bound=true last_sync_unix=none private_lists=0 pending=0"
        );
        db.set_shares(
            Place::ReminderList,
            &[("sensitive-id".into(), Some("share-id".into()))],
        )?;
        assert!(snapshot(&db)?.contains("private_lists=0"));
        db.set_shares(
            Place::ReminderList,
            &[("sensitive-id".into(), Some(String::new()))],
        )?;
        assert_eq!(
            snapshot(&db)?,
            "profile_bound=true last_sync_unix=none private_lists=1 pending=0"
        );
        Ok(())
    }

    #[test]
    fn directory_and_instance_are_private() -> Result<()> {
        let temp = tempfile::tempdir()?;
        fs::set_permissions(temp.path(), fs::Permissions::from_mode(0o755))?;
        assert!(directory(temp.path()).is_err());
        fs::set_permissions(temp.path(), fs::Permissions::from_mode(0o700))?;
        let dir = directory(temp.path())?;
        let first = library_lock::hold(&dir)?.unwrap();
        assert!(library_lock::hold(&dir)?.is_none());
        drop(first);
        assert!(library_lock::hold(&dir)?.is_some());
        Ok(())
    }

    #[test]
    fn account_boundary_survives_restart() -> Result<()> {
        let temp = tempfile::tempdir()?;
        claim(&mut Library::open(temp.path())?, "first")?;
        let mut db = Library::open(temp.path())?;
        claim(&mut db, "first")?;
        assert!(claim(&mut db, "second").is_err());
        assert!(pass::owned(&db, Some("first")));
        Ok(())
    }

    #[test]
    fn refuses_existing_write_grants() -> Result<()> {
        let mut library = Library::in_memory()?;
        reader(&mut library)?;
        let id = library.connections()?[0].id.clone();
        library.connection_set_level(&id, pass::REMINDERS, Level::Add)?;
        assert!(scopes(&library).is_err());
        Ok(())
    }

    #[tokio::test]
    async fn reader_can_list_but_not_create_after_restart() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let key = {
            let mut db = Library::open(temp.path())?;
            db.put_reminder_lists(&[ReminderList {
                guid: "L1".into(),
                title: "Local".into(),
                enabled: true,
                ..Default::default()
            }])?;
            reader(&mut db)?
        };
        let broker = broker(Library::open(temp.path())?, temp.path())?;
        assert!(broker.hello("not-a-key").await.is_err());
        let (session, _) = broker.hello(&key).await.unwrap();
        broker
            .call(&session, "reminders_list", &json!({"list":"L1"}), &|_| {})
            .await
            .unwrap();
        let denied = broker
            .call(
                &session,
                "reminders_create",
                &json!({"list":"L1","reminders":[{"title":"Forbidden"}]}),
                &|_| {},
            )
            .await
            .unwrap_err();
        assert_eq!(denied.code, "not_allowed");
        assert!(broker
            .host()
            .library()
            .lock()
            .await
            .reminders_in("L1", true)?
            .is_empty());
        Ok(())
    }
}

#[cfg(test)]
mod approval_tests;
