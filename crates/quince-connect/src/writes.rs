//! The write tools: each checked against the library and turned into a plan (what it will
//! change, in words for the approval card), then made exactly as Skykeep's own windows make
//! the same change — the same `record_*` call, so it shows at once and reaches Apple through
//! the one outbox, in order, with or without a network. Each outbox entry a write makes is
//! recorded beside its activity line with what undoes it.
//!
//! What is never written: a note or folder someone shares with you (Skykeep doesn't write
//! those), a locked note, guests on an event (Apple would email them). Text written has its
//! hidden steering characters taken out, as text read does.
//!
//! What may still reach other people: a reminder list, a calendar, or one of your own notes or
//! folders can be shared out by you. The library keeps whom each reaches, as Apple last said
//! (quince-core sharing.rs). A write into a place known to be the person's alone follows the
//! level they chose; one into a place shared — or not known, never assumed private — is planned
//! with where it reaches ([`Plan::shared`]), and the broker asks the person before it, whatever
//! the connection's Ask First setting, the card saying whom it reaches.
//!
//! The plan is made twice: once to ask, and again under the library's lock right before it is
//! made, so nothing that changed while the person was deciding (a note locked, a list deleted,
//! the connection paused) is written over.

use crate::args::Args;
use crate::guard::visible;
use crate::policy::Verb;
use crate::protocol::ToolError;
use crate::reads::library_error;
use crate::times;
use crate::words::{About, Act, Action, Shared};
use jiff::tz::TimeZone;
use quince_core::sharing::{Place, Sharing};
use quince_core::Library;
use quince_sync::calendar::{EventSave, CALENDAR};
use quince_sync::notes::NOTES;
use quince_sync::reminders::REMINDERS;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

/// The `app_state` key holding the list a reminder was last added to: where one asked for
/// with no list goes, as Skykeep's quick capture and command line choose.
pub use quince_sync::reminders::LAST_LIST;

/// A write, checked and ready.
#[derive(Debug, Clone)]
pub struct Plan {
    pub service: &'static str,
    pub verb: Verb,
    /// Where it adds (a list, a folder, a calendar), by id and name: what "allow adding to
    /// Groceries for this chat" is scoped to.
    pub into: Option<(String, String)>,
    /// What it does, in parts (words.rs): the card's title and Activity's line, each said in
    /// the reader's language; [`Plan::wants`] and [`Plan::did`] say it in English.
    pub action: Action,
    /// Every item, as the approval card lists them.
    pub items: Vec<Item>,
    /// Where it writes, when that place is shared with other people or may be ("Groceries",
    /// shared with 2 people): the card says so, and the write always asks first. `None` when
    /// every place it writes into is known to be the person's alone.
    pub shared: Option<Shared>,
    steps: Vec<Step>,
}

impl Plan {
    /// No abbreviated titles or model-authored approval text. Quote data
    /// separately, including newlines, and never ask to accept a batch.
    pub(crate) fn confirm_reminder(&self) -> Option<String> {
        let [Step::CreateReminder(r, _)] = self.steps.as_slice() else {
            return None;
        };
        let [item] = self.items.as_slice() else {
            return None;
        };
        let (_, list) = self.into.as_ref()?;
        let message = format!("Skykeep — Queue one reminder locally?\nList: {:?}\nTitle: {:?}\n{}\nFlagged: {}\nNo delivery to iCloud yet. Allow once only. Expires in 3 minutes.",
            visible(list), r.title, item.detail.as_deref().unwrap_or("No due date"), r.flagged.unwrap_or(false));
        (message.chars().count() <= 1800).then_some(message)
    }

    /// Whether this plan, made again right before writing, is the same change as `allowed`,
    /// for what the person saw: and where it writes reaches no wider than when it was allowed
    /// — a change that went ahead without asking because its place was the person's alone, or
    /// one allowed for a list shared with 2, isn't written once it reaches more.
    #[must_use]
    pub fn same_as(&self, allowed: &Plan) -> bool {
        self.service == allowed.service
            && self.verb == allowed.verb
            && self.into == allowed.into
            && self.items == allowed.items
            && self.action == allowed.action
            && self.reach_rank() <= allowed.reach_rank()
    }

    /// How widely where it writes reaches, for comparing two plans of one change: the
    /// person's alone, then not known, then people (more is wider; uncounted widest of them),
    /// then anyone with the link.
    #[must_use]
    pub fn reach_rank(&self) -> u64 {
        match &self.shared {
            None => 0,
            Some(Shared { reach: None, .. }) => 1,
            Some(Shared {
                reach: Some(Sharing::People { count: Some(n) }),
                ..
            }) => 2 + u64::from(*n),
            Some(Shared {
                reach: Some(Sharing::People { count: None }),
                ..
            }) => u64::MAX - 1,
            Some(Shared {
                reach: Some(Sharing::Public),
                ..
            }) => u64::MAX,
            // Never planned: a place that is the person's alone is left out of `shared`.
            Some(Shared {
                reach: Some(Sharing::Private),
                ..
            }) => 1,
        }
    }

    /// What the program wants, in English, after "wants to": "add 3 reminders to Groceries".
    #[must_use]
    pub fn wants(&self) -> String {
        self.action.wants()
    }

    /// What it did, in English, for the program: "added “Milk” to Groceries".
    #[must_use]
    pub fn did(&self) -> String {
        self.action.did()
    }
}

/// One item a write touches, for the person to read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Item {
    pub title: String,
    /// One line under the title, in English: a due date, a time, or how much text is added.
    pub detail: Option<String>,
    /// The same line in parts, for the window to say in its reader's language.
    pub about: Option<About>,
    /// The whole text added, for the card to show when opened up: never only its start.
    pub full: Option<String>,
}

/// How much text an item adds, in parts.
fn adds_about(text: &str) -> About {
    About::Adds {
        characters: i64::try_from(text.chars().count()).unwrap_or(i64::MAX),
    }
}

/// "adds 12,400 characters".
fn adds(text: &str) -> String {
    let n = text.chars().count();
    let mut digits = n.to_string();
    let mut grouped = String::new();
    while digits.len() > 3 {
        let tail = digits.split_off(digits.len() - 3);
        grouped = format!(",{tail}{grouped}");
    }
    if n == 1 {
        "adds 1 character".into()
    } else {
        format!("adds {digits}{grouped} characters")
    }
}

#[derive(Debug, Clone)]
enum Step {
    CreateReminder(quince_sync::reminders::Create, bool),
    Tick {
        guid: String,
        done: bool,
    },
    CreateNote {
        folder: Option<String>,
        text: String,
    },
    AppendNote {
        guid: String,
        appended: String,
    },
    CreateEvent(Box<quince_core::calendar::Event>),
}

/// What undoes one outbox entry a write made, kept beside it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Undo {
    ReminderCreate {
        made: ReminderMade,
    },
    Tick {
        done: bool,
        completed_at: Option<i64>,
        due_at: Option<i64>,
    },
    NoteCreate {
        body: String,
    },
    NoteAppend {
        appended: String,
    },
    EventCreate {
        made: EventMade,
    },
}

/// One thing a write made: the item, and the outbox entry it made or joined (none when there
/// was nothing to change, a reminder already ticked).
#[derive(Debug, Clone)]
pub struct Made {
    pub id: String,
    pub title: String,
    pub entry: Option<Entry>,
}

/// An outbox entry a write made or joined.
#[derive(Debug, Clone)]
pub struct Entry {
    pub outbox_id: i64,
    pub service: String,
    pub kind: String,
    pub payload: String,
    /// Made by this write, rather than joined to one already waiting (the person's own typing).
    pub own: bool,
    pub undo: Undo,
}

fn bad(code: &str, message: impl Into<String>, next: impl Into<String>) -> ToolError {
    ToolError::new(code, message, next)
}

/// Whom `guid`, a place of the kind `place`, reaches besides the person; `None` not known.
fn reach(library: &Library, place: Place, guid: &str) -> Result<Option<Sharing>, ToolError> {
    library.sharing(place, guid).map_err(|e| library_error(&e))
}

/// A title cut to what a card or a sentence can hold.
fn short(title: &str) -> String {
    let t: String = title
        .lines()
        .next()
        .unwrap_or("")
        .chars()
        .take(80)
        .collect();
    if t.trim().is_empty() {
        "Untitled".into()
    } else {
        t
    }
}

/// Check the write tool `tool` against `library` and plan it.
pub fn plan(
    library: &Library,
    tool: &str,
    args: &Args,
    zone: &TimeZone,
    new_event_id: &dyn Fn(&str) -> String,
) -> Result<Plan, ToolError> {
    match tool {
        "reminders_create" => reminders_create(library, args, zone),
        "reminders_complete" => reminders_complete(library, args),
        "notes_create" => notes_create(library, args),
        "notes_append" => notes_append(library, args),
        "calendar_create_event" => calendar_create_event(library, args, zone, new_event_id),
        other => Err(bad(
            "unknown_tool",
            format!("There is no write tool called {other}."),
            "List the tools again and use one of those.",
        )),
    }
}

/// The list a reminder asked for goes in: the one named, which must be in use; else the one
/// last added to, if still in use; else the first in use — as `--create-reminder` chooses.
fn list_for(library: &Library, asked: Option<&str>) -> Result<(String, String), ToolError> {
    let lists: Vec<_> = library
        .reminder_lists()
        .map_err(|e| library_error(&e))?
        .into_iter()
        .filter(|l| l.enabled)
        .collect();
    let named = |id: &str| lists.iter().find(|l| l.guid == id);
    let found = match asked {
        Some(id) => named(id).ok_or_else(|| {
            bad(
                "not_found",
                format!("No list in use has the id {id}."),
                "Call reminders_list to see the lists and their ids.",
            )
        })?,
        None => {
            let last = library.state(LAST_LIST).ok().flatten();
            last.as_deref()
                .and_then(named)
                .or_else(|| lists.first())
                .ok_or_else(|| {
                    bad(
                        "no_list",
                        "This iCloud account has no reminder lists yet.",
                        "Ask the person to make a list in Reminders first.",
                    )
                })?
        }
    };
    Ok((found.guid.clone(), visible(&found.title)))
}

fn reminders_create(library: &Library, args: &Args, zone: &TimeZone) -> Result<Plan, ToolError> {
    let (list, list_title) = list_for(library, args.opt_text("list")?.as_deref())?;
    let wanted = args.list("reminders", 1, 25, |v| {
        let one = Args(v);
        let title = visible(one.text("title")?.trim());
        if title.is_empty() || title.chars().count() > 1000 {
            return Err(bad(
                "bad_argument",
                "Each reminder needs a title of 1 to 1,000 characters.",
                "Give every reminder a short title.",
            ));
        }
        let (due_at, all_day) = match one.opt_text("due")? {
            None => (None, None),
            Some(due) => match times::parse_day(&due) {
                // A day's reminder is kept at that day's midnight UTC, as Apple keeps it.
                Some(day) => (
                    Some(times::midnight(day, &TimeZone::UTC).map_err(|e| {
                        bad("bad_argument", e, "Give due as a date like 2026-12-15.")
                    })?),
                    Some(true),
                ),
                None => (
                    Some(times::parse_instant(&due, "due").map_err(|e| {
                        bad("bad_argument", e, "Call again with due in that form.")
                    })?),
                    Some(false),
                ),
            },
        };
        let urgent = one.flag("urgent")?.unwrap_or(false);
        if urgent
            && (all_day != Some(false)
                || due_at
                    .is_none_or(|due| due <= jiff::Timestamp::now().as_second() || due % 60 != 0))
        {
            return Err(bad(
                "bad_argument",
                "An urgent alarm needs a future date and time.",
                "Include a time with zero seconds and a UTC offset in due.",
            ));
        }
        Ok((
            title,
            due_at,
            all_day,
            one.flag("flagged")?.unwrap_or(false),
            urgent,
        ))
    })?;
    let items = wanted
        .iter()
        .map(|(title, due, all_day, _, urgent)| Item {
            title: title.clone(),
            detail: due.map(|d| {
                if *all_day == Some(true) {
                    format!("Due {}", times::day_in(d, &TimeZone::UTC))
                } else {
                    format!(
                        "{}Due {}",
                        if *urgent { "URGENT alarm — " } else { "" },
                        times::instant_in(d, zone)
                    )
                }
            }),
            about: due.map(|at| About::Due {
                at,
                all_day: *all_day == Some(true),
            }),
            full: None,
        })
        .collect::<Vec<_>>();
    let action = Action {
        act: Act::ReminderAdd,
        service: REMINDERS.into(),
        verb: Verb::Create.as_str().into(),
        count: i64::try_from(wanted.len()).unwrap_or(i64::MAX),
        title: (wanted.len() == 1).then(|| short(&wanted[0].0)),
        place: Some(list_title.clone()),
    };
    let reaches = reach(library, Place::ReminderList, &list)?;
    if wanted.iter().any(|w| w.4)
        && (reaches != Some(Sharing::Private) || quince_core::dav::is_dav(&list))
    {
        return Err(bad(
            "not_supported",
            "Urgent alarms require a private iCloud list.",
            "Use a known private iCloud list.",
        ));
    }
    Ok(Plan {
        service: REMINDERS,
        verb: Verb::Create,
        shared: Shared::of(vec![(list_title.clone(), reaches)], false),
        into: Some((list.clone(), list_title)),
        action,
        items,
        steps: wanted
            .into_iter()
            .map(|(title, due_at, all_day, flagged, urgent)| {
                Step::CreateReminder(
                    quince_sync::reminders::Create {
                        list_guid: list.clone(),
                        title,
                        due_at,
                        all_day,
                        flagged: Some(flagged),
                    },
                    urgent,
                )
            })
            .collect(),
    })
}

fn reminders_complete(library: &Library, args: &Args) -> Result<Plan, ToolError> {
    let done = args.flag("done")?.unwrap_or(true);
    let ids = args.list("ids", 1, 50, |v| {
        v.as_str()
            .filter(|s| !s.trim().is_empty())
            .map(str::to_string)
            .ok_or_else(|| {
                bad(
                    "bad_argument",
                    "ids takes reminder ids.",
                    "Use ids from reminders_list.",
                )
            })
    })?;
    let mut steps = Vec::new();
    let mut items = Vec::new();
    // Each list a reminder is in, once, by id and name.
    let mut lists: Vec<(String, String)> = Vec::new();
    // Lists in use only: a reminder in a list turned off is not there for a connection, as
    // for reading it or adding to its list.
    let titles: Vec<(String, String)> = library
        .reminder_lists()
        .map_err(|e| library_error(&e))?
        .into_iter()
        .filter(|l| l.enabled)
        .map(|l| (l.guid, visible(&l.title)))
        .collect();
    for id in ids {
        let r = library
            .reminder(&id)
            .map_err(|e| library_error(&e))?
            .filter(|r| titles.iter().any(|(g, _)| *g == r.list_guid))
            .ok_or_else(|| {
                bad(
                    "not_found",
                    format!("No reminder has the id {id}."),
                    "Call reminders_list and use the ids it gives.",
                )
            })?;
        if steps
            .iter()
            .any(|s| matches!(s, Step::Tick { guid, .. } if *guid == id))
        {
            continue;
        }
        let list = titles
            .iter()
            .find(|(g, _)| *g == r.list_guid)
            .map_or_else(|| "Reminders".to_string(), |(_, t)| t.clone());
        if !lists.iter().any(|(id, _)| *id == r.list_guid) {
            lists.push((r.list_guid.clone(), list.clone()));
        }
        items.push(Item {
            title: visible(&r.title),
            about: Some(About::InList {
                place: list.clone(),
            }),
            detail: Some(list),
            full: None,
        });
        steps.push(Step::Tick { guid: id, done });
    }
    let action = Action {
        act: if done {
            Act::ReminderComplete
        } else {
            Act::ReminderUncomplete
        },
        service: REMINDERS.into(),
        verb: Verb::Complete.as_str().into(),
        count: i64::try_from(items.len()).unwrap_or(i64::MAX),
        title: (items.len() == 1).then(|| short(&items[0].title)),
        place: None,
    };
    let places = lists
        .into_iter()
        .map(|(id, title)| Ok((title, reach(library, Place::ReminderList, &id)?)))
        .collect::<Result<Vec<_>, ToolError>>()?;
    Ok(Plan {
        service: REMINDERS,
        verb: Verb::Complete,
        shared: Shared::of(places, false),
        into: None,
        action,
        items,
        steps,
    })
}

/// The folder a note asked for goes in: one this library holds, not Recently Deleted and not
/// one someone shares; none named, Notes' default folder.
fn folder_for(
    library: &Library,
    asked: Option<&str>,
) -> Result<(Option<String>, String), ToolError> {
    let folders = library.note_folders().map_err(|e| library_error(&e))?;
    match asked {
        None | Some(quince_icloud::notes::DEFAULT_FOLDER) => Ok((None, "Notes".into())),
        Some(quince_core::notes::TRASH_FOLDER) => Err(bad(
            "bad_argument",
            "A note can't be made in Recently Deleted.",
            "Leave folder out, or use a folder id from skykeep_status.",
        )),
        Some(id) if quince_core::notes::is_shared(id) => Err(bad(
            "shared",
            "That folder is shared with you by someone else, and Skykeep doesn't write into notes others share.",
            "Leave folder out to add the note to the person's own Notes.",
        )),
        Some(id) => folders
            .iter()
            .find(|f| f.guid == id)
            .map(|f| (Some(id.to_string()), visible(&f.title)))
            .ok_or_else(|| {
                bad(
                    "not_found",
                    format!("No Notes folder has the id {id}."),
                    "Call skykeep_status to see the folders and their ids.",
                )
            }),
    }
}

fn notes_create(library: &Library, args: &Args) -> Result<Plan, ToolError> {
    let text = visible(&args.text("text")?);
    if text.chars().count() > 100_000 {
        return Err(bad(
            "too_long",
            "A note added this way can hold up to 100,000 characters.",
            "Split the text into several notes.",
        ));
    }
    let (folder, folder_title) = folder_for(library, args.opt_text("folder")?.as_deref())?;
    let (title, _) = quince_icloud::notes::title_and_snippet(&text);
    let title = short(&title);
    let folder_id = folder
        .clone()
        .unwrap_or_else(|| quince_icloud::notes::DEFAULT_FOLDER.into());
    let reaches = reach(library, Place::NoteFolder, &folder_id)?;
    Ok(Plan {
        service: NOTES,
        verb: Verb::Create,
        shared: Shared::of(vec![(folder_title.clone(), reaches)], false),
        into: Some((folder_id, folder_title.clone())),
        action: Action {
            act: Act::NoteAdd,
            service: NOTES.into(),
            verb: Verb::Create.as_str().into(),
            count: 1,
            title: Some(title.clone()),
            place: Some(folder_title.clone()),
        },
        items: vec![Item {
            title,
            detail: Some(adds(&text)),
            about: Some(adds_about(&text)),
            full: Some(text.clone()),
        }],
        steps: vec![Step::CreateNote { folder, text }],
    })
}

fn notes_append(library: &Library, args: &Args) -> Result<Plan, ToolError> {
    let id = args.text("id")?;
    let text = visible(&args.text("text")?);
    let note = library
        .note(&id)
        .map_err(|e| library_error(&e))?
        .filter(|n| n.folder_guid.as_deref() != Some(quince_core::notes::TRASH_FOLDER))
        .ok_or_else(|| {
            bad(
                "not_found",
                format!("No note has the id {id}."),
                "Find the note with notes_search and use the id it gives.",
            )
        })?;
    if note.locked {
        return Err(bad(
            "locked",
            "This note is locked, and Skykeep never changes a locked note for another app.",
            "Ask the person to add the text in Notes themselves.",
        ));
    }
    if quince_core::notes::is_shared(&id) || note.shared_by.is_some() {
        return Err(bad(
            "shared",
            "Someone else shares this note with the person, and Skykeep doesn't write into notes others share: what is written there reaches them.",
            "Add a new note with notes_create instead.",
        ));
    }
    if !note.editable {
        return Err(bad(
            "read_only",
            "This note holds formatting Skykeep can't rewrite safely, so it stays read-only.",
            "Add a new note with notes_create instead.",
        ));
    }
    let body = library
        .note_body(&id)
        .map_err(|e| library_error(&e))?
        .unwrap_or_default();
    if body.chars().count() + text.chars().count() > 1_000_000 {
        return Err(bad(
            "too_long",
            "The note would be too long.",
            "Add a new note instead.",
        ));
    }
    let appended = if body.is_empty() || body.ends_with('\n') {
        text.clone()
    } else {
        format!("\n{text}")
    };
    let title = short(&visible(&note.title));
    let reaches = reach(library, Place::Note, &id)?;
    Ok(Plan {
        service: NOTES,
        verb: Verb::Edit,
        shared: Shared::of(vec![(title.clone(), reaches)], true),
        into: None,
        action: Action {
            act: Act::NoteAppend,
            service: NOTES.into(),
            verb: Verb::Edit.as_str().into(),
            count: 1,
            title: Some(title.clone()),
            place: None,
        },
        items: vec![Item {
            title,
            detail: Some(adds(&text)),
            about: Some(adds_about(&text)),
            full: Some(text.clone()),
        }],
        steps: vec![Step::AppendNote { guid: id, appended }],
    })
}

fn calendar_create_event(
    library: &Library,
    args: &Args,
    zone: &TimeZone,
    new_event_id: &dyn Fn(&str) -> String,
) -> Result<Plan, ToolError> {
    let title = visible(args.text("title")?.trim());
    if title.is_empty() || title.chars().count() > 1000 {
        return Err(bad(
            "bad_argument",
            "An event needs a title of 1 to 1,000 characters.",
            "Give the event a short title.",
        ));
    }
    let calendars = library.calendars().map_err(|e| library_error(&e))?;
    let writable = || calendars.iter().filter(|c| c.writable);
    let calendar = match args.opt_text("calendar")? {
        Some(id) => writable().find(|c| c.guid == id).ok_or_else(|| {
            bad(
                "not_found",
                format!("No calendar you can add to has the id {id}."),
                "Call calendar_events to see the calendars; use one with writable true.",
            )
        })?,
        None => writable()
            .find(|c| c.is_default)
            .or_else(|| writable().next())
            .ok_or_else(|| {
                bad(
                    "no_calendar",
                    "This iCloud account has no calendar that takes new events.",
                    "Ask the person to make a calendar in Calendar first.",
                )
            })?,
    };
    let all_day = args.flag("allDay")?.unwrap_or(false);
    let start = args.text("start")?;
    let end = args.opt_text("end")?;
    let (starts_at, ends_at, when) = if all_day {
        let day = |s: &str, field: &str| {
            times::parse_day(s).ok_or_else(|| {
                bad(
                    "bad_argument",
                    format!("With allDay, {field} is a date like 2026-12-15, not \"{s}\"."),
                    format!("Call again with {field} as a plain date."),
                )
            })
        };
        let first = day(&start, "start")?;
        let last = match &end {
            Some(e) => day(e, "end")?,
            None => first,
        };
        if last < first {
            return Err(bad(
                "bad_argument",
                "An event can't end before it starts.",
                "Give an end on or after the start.",
            ));
        }
        let after = last
            .tomorrow()
            .map_err(|e| bad("bad_argument", e.to_string(), "Use a nearer date."))?;
        let at =
            |d| times::midnight(d, zone).map_err(|e| bad("bad_argument", e, "Use another date."));
        (at(first)?, at(after)?, format!("{first}"))
    } else {
        let parse = |s: &str, field: &str| {
            times::parse_instant(s, field)
                .map_err(|e| bad("bad_argument", e, "Call again with the time in that form."))
        };
        let starts_at = parse(&start, "start")?;
        let ends_at = match &end {
            Some(e) => parse(e, "end")?,
            None => starts_at + 3600,
        };
        if ends_at < starts_at {
            return Err(bad(
                "bad_argument",
                "An event can't end before it starts.",
                "Give an end after the start.",
            ));
        }
        (starts_at, ends_at, times::instant_in(starts_at, zone))
    };
    let calendar_title = visible(&calendar.title);
    let event = quince_core::calendar::Event {
        guid: new_event_id(&calendar.guid),
        calendar_guid: calendar.guid.clone(),
        title: title.clone(),
        location: None,
        starts_at,
        ends_at,
        all_day,
        timezone: Some(zone.iana_name().unwrap_or("UTC").to_string()),
        url: None,
        notes: None,
        etag: None,
    };
    let reaches = reach(library, Place::Calendar, &calendar.guid)?;
    Ok(Plan {
        service: CALENDAR,
        verb: Verb::Create,
        shared: Shared::of(vec![(calendar_title.clone(), reaches)], false),
        into: Some((calendar.guid.clone(), calendar_title.clone())),
        action: Action {
            act: Act::EventAdd,
            service: CALENDAR.into(),
            verb: Verb::Create.as_str().into(),
            count: 1,
            title: Some(short(&title)),
            place: Some(calendar_title.clone()),
        },
        items: vec![Item {
            title: short(&title),
            detail: Some(when),
            about: Some(About::When {
                start: starts_at,
                end: ends_at,
                all_day,
            }),
            full: None,
        }],
        steps: vec![Step::CreateEvent(Box::new(event))],
    })
}

/// Why a plan could not be made: the library failed, or something it writes into is no longer
/// as planned (refused, with the next step).
#[derive(Debug)]
pub enum Failure {
    Library(quince_core::Error),
    Refused(ToolError),
}

impl From<quince_core::Error> for Failure {
    fn from(e: quince_core::Error) -> Self {
        Failure::Library(e)
    }
}

impl Failure {
    #[must_use]
    pub fn into_error(self) -> ToolError {
        match self {
            Failure::Refused(e) => e,
            Failure::Library(e) => bad(
                "not_saved",
                format!("Skykeep couldn't save this change: {e}"),
                "Nothing was changed. Try again in a moment.",
            ),
        }
    }
}

/// Make `plan` in `l`, which the caller holds in one transaction with whatever it records
/// beside it: all of it or none. Each place written into is checked again first.
pub fn apply(l: &mut Library, plan: &Plan, now: i64) -> Result<Vec<Made>, Failure> {
    let mut made = Vec::new();
    for step in &plan.steps {
        check_step(l, step)?;
        made.push(apply_step(l, step, now)?);
    }
    Ok(made)
}

/// The place a step writes into, as it is now: still there, still writable by Skykeep.
fn check_step(l: &Library, step: &Step) -> Result<(), Failure> {
    let refused = |code: &str, why: &str| {
        Err(Failure::Refused(bad(
            code,
            why.to_string(),
            "Nothing was changed. Check what changed, and ask again if it is still wanted.",
        )))
    };
    match step {
        Step::CreateReminder(c, _) => {
            if !l
                .reminder_lists()?
                .iter()
                .any(|x| x.enabled && x.guid == c.list_guid)
            {
                return refused("not_found", "The list is no longer there.");
            }
        }
        Step::Tick { guid, .. } => {
            let lists = l.reminder_lists()?;
            let in_use = l
                .reminder(guid)?
                .is_some_and(|r| lists.iter().any(|x| x.enabled && x.guid == r.list_guid));
            if !in_use {
                return refused("not_found", "The reminder is no longer there.");
            }
        }
        Step::CreateNote { folder, .. } => {
            if let Some(f) = folder {
                if quince_core::notes::is_shared(f)
                    || !l.note_folders()?.iter().any(|x| x.guid == *f)
                {
                    return refused("not_found", "The folder is no longer there.");
                }
            }
        }
        Step::AppendNote { guid, .. } => {
            let Some(n) = l.note(guid)? else {
                return refused("not_found", "The note is no longer there.");
            };
            if n.locked {
                return refused(
                    "locked",
                    "The note was locked; Skykeep never changes a locked note for another app.",
                );
            }
            if quince_core::notes::is_shared(guid) || n.shared_by.is_some() {
                return refused(
                    "shared",
                    "The note is shared with the person by someone else.",
                );
            }
            if !n.editable || n.folder_guid.as_deref() == Some(quince_core::notes::TRASH_FOLDER) {
                return refused("read_only", "The note can't be changed safely any more.");
            }
        }
        Step::CreateEvent(e) => {
            if !l
                .calendars()?
                .iter()
                .any(|c| c.writable && c.guid == e.calendar_guid)
            {
                return refused(
                    "not_found",
                    "The calendar is no longer there, or no longer takes new events.",
                );
            }
        }
    }
    Ok(())
}

/// A reminder as it was made, to tell later whether anyone changed it since.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReminderMade {
    title: String,
    notes: Option<String>,
    due_at: Option<i64>,
    flagged: bool,
    completed: bool,
    list: String,
    priority: i64,
}

impl ReminderMade {
    fn of(r: &quince_core::reminders::Reminder) -> Self {
        Self {
            title: r.title.clone(),
            notes: r.notes.clone().filter(|n| !n.is_empty()),
            due_at: r.due_at,
            flagged: r.flagged,
            completed: r.completed_at.is_some(),
            list: r.list_guid.clone(),
            priority: r.priority,
        }
    }
}

/// An event as it was made.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventMade {
    title: String,
    calendar: String,
    starts_at: i64,
    ends_at: i64,
    all_day: bool,
    location: Option<String>,
    notes: Option<String>,
}

impl EventMade {
    fn of(e: &quince_core::calendar::Event) -> Self {
        Self {
            title: e.title.clone(),
            calendar: e.calendar_guid.clone(),
            starts_at: e.starts_at,
            ends_at: e.ends_at,
            all_day: e.all_day,
            location: e.location.clone().filter(|x| !x.is_empty()),
            notes: e.notes.clone().filter(|x| !x.is_empty()),
        }
    }
}

fn apply_step(l: &mut Library, step: &Step, now: i64) -> Result<Made, Failure> {
    let before = l.outbox_last_id()?;
    let (id, title, undo) = match step {
        Step::CreateReminder(create, urgent) => {
            let guid = quince_sync::reminders::record_reminder_create(l, create)?;
            if *urgent {
                // Still inside the broker transaction, before this new row can be taken.
                let mut payload = json!(create);
                payload["urgent"] = json!(true);
                let waiting = l.outbox_waiting(REMINDERS, &guid, "create")?;
                if waiting.len() != 1 || !l.outbox_amend(waiting[0].id, &payload.to_string())? {
                    return Err(Failure::Refused(bad(
                        "not_saved",
                        "Urgency could not be queued.",
                        "Try again.",
                    )));
                }
            }
            // Remembered, as the window remembers it: the next one asked with no list goes here.
            l.set_state(LAST_LIST, &create.list_guid)?;
            let made = l
                .reminder(&guid)?
                .map(|r| ReminderMade::of(&r))
                .ok_or_else(|| {
                    Failure::Refused(bad(
                        "not_saved",
                        "The reminder could not be made.",
                        "Try again.",
                    ))
                })?;
            (guid, create.title.clone(), Undo::ReminderCreate { made })
        }
        Step::Tick { guid, done } => {
            let Some(r) = l.reminder(guid)? else {
                return Ok(Made {
                    id: guid.clone(),
                    title: String::new(),
                    entry: None,
                });
            };
            let title = visible(&r.title);
            if r.completed_at.is_some() == *done {
                // Already as asked: nothing to change, nothing queued.
                return Ok(Made {
                    id: guid.clone(),
                    title,
                    entry: None,
                });
            }
            let undo = Undo::Tick {
                done: *done,
                completed_at: r.completed_at,
                due_at: r.due_at,
            };
            quince_sync::reminders::record_reminder_tick(l, &r, *done, now)?;
            (guid.clone(), title, undo)
        }
        Step::CreateNote { folder, text } => {
            let guid = quince_sync::notes::record_note_create(l, folder.clone(), text)?;
            let (title, _) = quince_icloud::notes::title_and_snippet(text);
            (guid, title, Undo::NoteCreate { body: text.clone() })
        }
        Step::AppendNote { guid, appended } => {
            let body = l.note_body(guid)?.unwrap_or_default();
            let title = l.note(guid)?.map(|n| visible(&n.title)).unwrap_or_default();
            quince_sync::notes::record_note_save(
                l,
                guid,
                &format!("{body}{appended}"),
                None,
                None,
                None,
            )?;
            (
                guid.clone(),
                title,
                Undo::NoteAppend {
                    appended: appended.clone(),
                },
            )
        }
        Step::CreateEvent(event) => {
            let base = quince_sync::calendar::save_base(&event.guid, None, l.event(&event.guid)?);
            quince_sync::calendar::record_event_save(
                l,
                EventSave {
                    event: (**event).clone(),
                    base,
                    create: true,
                    alerts: None,
                    repeat_changed: false,
                    repeat: None,
                    scope: None,
                    free: None,
                },
            )?;
            let made = l
                .event(&event.guid)?
                .map_or_else(|| EventMade::of(event), |e| EventMade::of(&e));
            (
                event.guid.clone(),
                event.title.clone(),
                Undo::EventCreate { made },
            )
        }
    };
    // The entry this step made; or, where it joined one already waiting (more typing in a
    // note the person is editing), that one — never taken back whole by Undo.
    let made = l.outbox_made_since(before, &id)?;
    let entry = match made.into_iter().last() {
        Some(p) => Some((p, true)),
        None => l
            .outbox_all_pending()?
            .into_iter()
            .rfind(|p| p.record == id)
            .map(|p| (p, false)),
    };
    Ok(Made {
        id,
        title,
        entry: entry.map(|(p, own)| Entry {
            outbox_id: p.id,
            service: p.service,
            kind: p.kind,
            payload: p.payload,
            own,
            undo,
        }),
    })
}

/// What Undo did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Undone {
    /// Taken off the outbox before it was sent: Apple never heard of it.
    Dropped,
    /// The opposite change queued behind it.
    Reversed,
}

/// Undo one recorded change. Still waiting and exactly as this write queued it: dropped from
/// the outbox and taken off the library, as if never made. Sent (or joined to the person's own
/// change, or being sent now): the opposite change is queued, as Skykeep's own windows would
/// make it. Refused or replaced: there is nothing in iCloud to undo, and it says so.
///
/// Something made here and changed since — by the person, on another device, or by anyone — is
/// never deleted by Undo: that would take their later edits with it.
pub fn undo(
    l: &mut Library,
    change: &quince_core::connections::Change,
    now: i64,
) -> Result<Undone, ToolError> {
    let gone = |what: &str| {
        bad(
            "nothing_to_undo",
            what.to_string(),
            "Nothing needs undoing.",
        )
    };
    match change.state.as_str() {
        "refused" => {
            return Err(gone(
                "Apple refused this change, so nothing changed in iCloud.",
            ))
        }
        "replaced" => {
            return Err(gone(
                "A later change to the same item took this one's place before it was sent.",
            ))
        }
        "undone" => return Err(gone("This change is already undone.")),
        _ => {}
    }
    let op: Undo = serde_json::from_str(&change.undo).map_err(|_| {
        bad(
            "cannot_undo",
            "Skykeep can't tell how to undo this change.",
            "Change it back in Skykeep's own window.",
        )
    })?;
    let failed = |e: quince_core::Error| {
        bad(
            "not_saved",
            format!("Skykeep couldn't undo this: {e}"),
            "Try again in a moment.",
        )
    };
    l.atomically(|l| {
        if !unchanged_since_made(l, &op, change)? {
            return Ok(Err(bad(
                "changed_since",
                "This was changed after it was added, so Undo won't delete it: that would take the later changes with it.",
                "Delete it in Skykeep's own window if it should go.",
            )));
        }
        let entry = match change.outbox_id {
            Some(id) => l.outbox_entry(id)?,
            None => None,
        };
        let untouched = matches!(&entry, Some((0, false, payload)) if *payload == change.payload);
        // Notes' own save already takes a waiting change back when the text returns to what it
        // was typed over; the opposite change does that, and never drops the person's typing.
        let droppable = change.own_entry && untouched && !matches!(op, Undo::NoteAppend { .. });
        let outcome = if droppable && l.outbox_withdraw(change.outbox_id.unwrap_or(-1))? {
            unlay(l, &op, &change.record)?;
            Ok(Undone::Dropped)
        } else {
            reverse(l, &op, &change.record, now)?
        };
        if outcome.is_ok() {
            l.activity_change_state(change.id, "undone")?;
        }
        Ok::<_, quince_core::Error>(outcome)
    })
    .map_err(failed)?
}

/// Whether something this write made is still exactly as it was made, with nothing else
/// waiting to change it: only then may Undo take it away.
fn unchanged_since_made(
    l: &Library,
    op: &Undo,
    change: &quince_core::connections::Change,
) -> quince_core::Result<bool> {
    let record = change.record.as_str();
    // Anything else of anyone's still on its way for the same item is a change since.
    let others = l
        .outbox_all_pending()?
        .into_iter()
        .any(|p| p.record == record && Some(p.id) != change.outbox_id);
    Ok(match op {
        Undo::ReminderCreate { made } => {
            !others
                && l.reminder(record)?
                    .is_none_or(|r| ReminderMade::of(&r) == *made)
        }
        Undo::NoteCreate { body } => !others && l.note_body(record)?.is_none_or(|b| b == *body),
        Undo::EventCreate { made } => {
            !others && l.event(record)?.is_none_or(|e| EventMade::of(&e) == *made)
        }
        // A tick is put back, and added text taken off, only as made: each checks its own.
        Undo::Tick { .. } | Undo::NoteAppend { .. } => true,
    })
}

/// A change taken off the outbox before it was sent, taken off the library too.
fn unlay(l: &mut Library, op: &Undo, record: &str) -> quince_core::Result<()> {
    match op {
        Undo::ReminderCreate { .. } => l.forget_reminders(&[record.to_string()], &[]),
        Undo::Tick {
            completed_at,
            due_at,
            ..
        } => {
            let Some(mut r) = l.reminder(record)? else {
                return Ok(());
            };
            r.completed_at = *completed_at;
            r.due_at = *due_at;
            l.put_reminder_local(&r)
        }
        Undo::NoteCreate { .. } => l.forget_notes(&[record.to_string()]),
        Undo::EventCreate { .. } => l.forget_events(&[record.to_string()]),
        // Never dropped (see `undo`).
        Undo::NoteAppend { .. } => Ok(()),
    }
}

/// The opposite change, queued as Skykeep's own windows queue it.
fn reverse(
    l: &mut Library,
    op: &Undo,
    record: &str,
    now: i64,
) -> quince_core::Result<Result<Undone, ToolError>> {
    match op {
        Undo::ReminderCreate { .. } => {
            if let Some(r) = l.reminder(record)? {
                quince_sync::reminders::record_reminder_delete(l, &r)?;
            }
        }
        Undo::Tick { done, due_at, .. } => {
            let Some(r) = l.reminder(record)? else {
                return Ok(Ok(Undone::Reversed));
            };
            if r.due_at != *due_at {
                return Ok(Err(bad(
                    "cannot_undo",
                    "This repeating reminder has moved on to its next date, and that can't be taken back from here.",
                    "Change its date in Reminders if it needs to go back.",
                )));
            }
            if (r.completed_at.is_some()) == *done {
                quince_sync::reminders::record_reminder_tick(l, &r, !done, now)?;
            }
        }
        Undo::NoteCreate { .. } => {
            if let Some(n) = l.note(record)? {
                quince_sync::notes::record_note_delete(l, &n)?;
            }
        }
        Undo::NoteAppend { appended } => {
            let body = l.note_body(record)?.unwrap_or_default();
            let Some(before) = body.strip_suffix(appended.as_str()) else {
                return Ok(Err(bad(
                    "cannot_undo",
                    "The note has changed since, and the added text is no longer at its end.",
                    "Remove the added text in Notes.",
                )));
            };
            quince_sync::notes::record_note_save(l, record, before, None, None, None)?;
        }
        Undo::EventCreate { .. } => {
            if let Some(e) = l.event(record)? {
                quince_sync::calendar::record_event_delete(l, &e, None)?;
            }
        }
    }
    Ok(Ok(Undone::Reversed))
}

/// The answer a write gives, from its activity line as it stands now: a retry with the same
/// request id gets it again, with where each change stands by then.
#[must_use]
pub fn answer(activity: &quince_core::connections::Activity, message: &str) -> Value {
    let items: Vec<(String, String)> = serde_json::from_str::<Vec<Value>>(&activity.items)
        .unwrap_or_default()
        .iter()
        .map(|i| {
            (
                i["id"].as_str().unwrap_or_default().to_string(),
                i["title"].as_str().unwrap_or_default().to_string(),
            )
        })
        .collect();
    let item_status = |id: &str| {
        activity
            .changes
            .iter()
            .rfind(|c| c.record == id)
            .map_or("unchanged", |c| status_word(&c.state))
    };
    let status = activity.state().map_or("unchanged", status_word);
    json!({
        "status": status,
        "activity": activity.id,
        "message": message,
        "items": items.iter().map(|(id, title)| json!({
            "id": id, "title": title, "status": item_status(id),
        })).collect::<Vec<_>>(),
    })
}

/// The outbox's state in the words a program reads: queued, sent, refused, replaced, undone.
#[must_use]
pub fn status_word(state: &str) -> &'static str {
    match state {
        "waiting" => "queued",
        "synced" => "sent",
        "refused" => "refused",
        "replaced" => "replaced",
        "undone" => "undone",
        _ => "unchanged",
    }
}
