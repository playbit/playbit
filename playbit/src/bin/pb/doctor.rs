//! One report of why this account or a session is not synchronizing. It reads
//! the engine's state and runs the same synchronization as `pb sync`, which
//! sends queued work and replaces the engine's last recorded result. It changes
//! nothing else, and every sentence it prints states what was observed.
use super::*;
use playbit::engine::reply::{ApConnectionState, Status, TransferKind};
use playbit::store::{AutomaticVolumeSlot, AutomaticVolumeState, PendingKind, Volume};
use serde_json::{Value, json};

/// Engine replies about one session, collected before any conclusion is drawn.
pub(super) struct SessionFacts {
    /// The session's code, as every other `pb` command prints it.
    pub code: String,
    pub id: String,
    /// The volume other participants replicate: Shared when there is one, else World.
    pub replica: Id,
    /// Its volume slots, or why the engine could not list them.
    pub slots: std::result::Result<Vec<AutomaticVolumeSlot>, String>,
    /// How many of its instances run, or why the engine could not list them.
    pub running_instances: std::result::Result<usize, String>,
}

/// What this run's synchronization did.
pub(super) enum Attempt {
    Completed,
    Failed(String),
    Skipped(&'static str),
}

pub(super) fn run(
    args: &[String],
    call: &impl Fn(Request) -> Result<Reply>,
    channel: playbit::release_channel::ReleaseChannel,
) -> Result<Value> {
    let only = match args {
        [] => None,
        [session] => Some(crate::session_argument(session, channel)?),
        _ => return Err(usage_error("expected pb doctor [SESSION]")),
    };
    let status = || -> Result<Status> {
        match call(Request::Status)? {
            Reply::Status(status) => Ok(*status),
            _ => Err("unexpected status reply".into()),
        }
    };
    let before = status()?;
    if let Some(id) = &only
        && !before.sessions.iter().any(|session| &session.id == id)
    {
        return Err(usage_error("this profile has no such session; run pb session list"));
    }
    // The engine keeps one last result, such as a failed development update.
    // Read it before this run's synchronization replaces it.
    let earlier = match before.transfer.kind {
        TransferKind::Failed => before.transfer.message.clone(),
        _ => None,
    };
    // A failed synchronization is this report's main finding, never its failure.
    let sync = if !before.enrolled {
        Attempt::Skipped("not signed in")
    } else if before.ap_connection.state == ApConnectionState::OfflineMode {
        Attempt::Skipped("working offline")
    } else {
        match call(Request::Sync) {
            Ok(_) => Attempt::Completed,
            Err(error) => Attempt::Failed(playbit::engine::failure::cli_message(error.as_ref())),
        }
    };
    // The synchronization replaced the engine's earlier result. If the state
    // cannot be read now, the error still carries what this run learned.
    let status = status().map_err(|error| {
        let mut learned = String::new();
        if let Attempt::Failed(sync) = &sync {
            learned += &format!("\nSynchronization failed: {sync}");
        }
        if let Some(earlier) = &earlier {
            learned += &format!("\nThe engine had earlier recorded: {earlier}");
        }
        format!("Could not read the engine's state for the report: {error}{learned}")
    })?;
    let sessions = read_sessions(&status, call)?;
    Ok(report(&status, &sync, earlier.as_deref(), &sessions, only.as_deref()))
}

/// Every listed session is read: a failing volume is explained by all that use
/// it. A read that fails is kept as such and hides no other read. A stalled
/// engine therefore costs one timeout per read, not one in all.
fn read_sessions(
    status: &Status,
    call: &impl Fn(Request) -> Result<Reply>,
) -> Result<Vec<SessionFacts>> {
    let mut sessions = Vec::with_capacity(status.sessions.len());
    for session in &status.sessions {
        let slots = match call(Request::AutomaticVolumes { session: session.id.clone() }) {
            Ok(Reply::AutomaticVolumes { slots }) => Ok(slots),
            Ok(_) => Err("unexpected session volume reply".to_owned()),
            Err(error) => Err(error.to_string()),
        };
        let running_instances = match call(Request::InstanceList { session: session.id.clone() }) {
            Ok(Reply::InstanceOwners(owners)) => {
                Ok(owners.iter().filter(|owner| owner.process.is_some()).count())
            }
            Ok(_) => Err("unexpected session-instance list reply".to_owned()),
            Err(error) => Err(error.to_string()),
        };
        sessions.push(SessionFacts {
            code: session_code(status, &session.id)?,
            id: session.id.clone(),
            replica: session.replica_volume(),
            slots,
            running_instances,
        });
    }
    Ok(sessions)
}

fn session_code(status: &Status, id: &str) -> Result<String> {
    Ok(status.session_references.get(id).ok_or("a listed session has no code")?.clone())
}

/// `only` narrows the sessions listed, never the evidence about a volume.
fn report(
    status: &Status,
    sync: &Attempt,
    earlier: Option<&str>,
    sessions: &[SessionFacts],
    only: Option<&str>,
) -> Value {
    let live = status.ap_connection.state == ApConnectionState::Live;
    let mut problems = connection_problems(
        status.enrolled,
        status.ap_connection.state,
        &status.ap_connection.hostname,
    );
    let (sync_report, earlier) = failures(status, sync, earlier, sessions, &mut problems);
    let pending = pending_report(status);
    if !pending.is_empty() && live && matches!(sync, Attempt::Completed) {
        problems.push(format!(
            "{} operation(s) are still queued after a completed synchronization.",
            pending.len()
        ));
    }
    // A session that was not read is named beside a failing volume, so say
    // why for each one, listed or not.
    for facts in sessions {
        if let Err(error) = &facts.slots {
            let code = &facts.code;
            problems.push(format!("Session {code}: its volumes could not be read: {error}"));
        }
    }
    let listed = sessions.iter().filter(|facts| only.is_none_or(|id| id == facts.id));
    let listed = listed.map(|facts| session_report(status, facts, sessions, &mut problems));
    let listed = listed.collect::<Vec<_>>();
    json!({
        "account": {"id": status.account.id, "signed_in": status.enrolled},
        "connection": status.ap_connection,
        "availability": status.availability,
        "sync": sync_report,
        "earlier_failure": earlier,
        "pending": pending,
        "sessions": listed,
        "problems": problems,
    })
}

/// This run's synchronization result and the failure the engine had recorded
/// before it, each traced to the volume it names.
fn failures(
    status: &Status,
    sync: &Attempt,
    earlier: Option<&str>,
    sessions: &[SessionFacts],
    problems: &mut Vec<String>,
) -> (Value, Option<Value>) {
    let blocking = |error: &str| Blocking::find(status, error, sessions);
    let failure = |error: &str, volume: &Option<Blocking<'_>>| json!({"error": error, "volume": volume.as_ref().map(Blocking::json)});
    // The reply carries the start of the message Status keeps whole.
    let failed = match (sync, &status.transfer.message) {
        (Attempt::Failed(error), Some(whole)) if whole.starts_with(error.as_str()) => Some(whole),
        (Attempt::Failed(error), _) => Some(error),
        _ => None,
    };
    let sync_report = match (sync, failed) {
        (Attempt::Skipped(reason), _) => json!({"status": "skipped", "reason": reason}),
        (_, None) => json!({"status": "ok"}),
        (_, Some(error)) => {
            let volume = blocking(error);
            problems.push(format!("Synchronization {}", stopped(error, &volume)));
            let mut failed = failure(error, &volume);
            failed["status"] = json!("failed");
            failed
        }
    };
    let repeated = failed.zip(earlier).is_some_and(|(failed, earlier)| {
        earlier.starts_with(failed.as_str()) || failed.starts_with(earlier)
    });
    let earlier = earlier.filter(|_| !repeated).map(|error| {
        let volume = blocking(error);
        let when = match sync {
            Attempt::Skipped(_) => "The engine's last recorded operation",
            _ => "Before this report synchronized, the engine's last operation",
        };
        problems.push(format!("{when} {}", stopped(error, &volume)));
        failure(error, &volume)
    });
    (sync_report, earlier)
}

fn pending_report(status: &Status) -> Vec<Value> {
    let pending = status.pending.iter().map(|pending| match &pending.operation {
        PendingKind::RegisterVolume { volume } => {
            json!({"kind": "register_volume", "volume": volume.id, "name": volume.name})
        }
        PendingKind::RegisterSession { session, .. } => json!({
            "kind": "register_session",
            "session": status.session_references.get(&session.id),
        }),
        PendingKind::UploadBuild { build_id, .. } => {
            json!({"kind": "upload_build", "build": build_id})
        }
    });
    pending.collect()
}

fn connection_problems(enrolled: bool, state: ApConnectionState, hostname: &str) -> Vec<String> {
    if !enrolled {
        // Without an account there is no connection to wait for.
        return vec![
            "Not signed in: this device is not synchronizing. Sign in with pb sign-in.".into(),
        ];
    }
    match state {
        ApConnectionState::Live => Vec::new(),
        ApConnectionState::OfflineMode => {
            vec!["Working offline by request. Run pb offline off to reconnect.".into()]
        }
        ApConnectionState::Connecting | ApConnectionState::Offline => {
            vec![format!("Not connected to {hostname}: this device is not synchronizing now.")]
        }
    }
}

/// The rest of a sentence about a failed operation: where it stopped and why.
fn stopped(error: &str, volume: &Option<Blocking<'_>>) -> String {
    match volume {
        Some(volume) => {
            let cause = error.split_once('\n').map_or(error, |(_, cause)| cause);
            format!("stopped on {}: {cause}", volume.sentence())
        }
        None => format!("did not complete: {error}"),
    }
}

/// The volume a failure names, with whose it is and which of the listed
/// sessions use it. These are facts for the reader to act on. No command is
/// suggested: trashing a volume does not exclude it from synchronization.
struct Blocking<'a> {
    id: Id,
    /// The volume as this device lists it, and whether it is in the trash. A
    /// failure can name a volume that is in neither list.
    record: Option<(&'a Volume, bool)>,
    own: bool,
    /// Codes of the sessions that use it.
    sessions: Vec<&'a str>,
    /// Codes of the sessions whose volumes could not be read. They may use it.
    unread: Vec<&'a str>,
}
impl<'a> Blocking<'a> {
    fn find(status: &'a Status, error: &str, sessions: &'a [SessionFacts]) -> Option<Self> {
        Self::locate(status.account.id, &status.volumes, &status.trashed_volumes, error, sessions)
    }
    fn locate(
        account: Id,
        volumes: &'a [Volume],
        trashed: &'a [Volume],
        error: &str,
        sessions: &'a [SessionFacts],
    ) -> Option<Self> {
        let id = playbit::engine::remote::failed_volume(error)?;
        let live = volumes.iter().map(|volume| (volume, false));
        let record =
            live.chain(trashed.iter().map(|volume| (volume, true))).find(|(v, _)| v.id == id);
        let uses = |facts: &&SessionFacts| {
            facts.slots.as_ref().is_ok_and(|slots| slots.iter().any(|slot| slot.volume == id))
        };
        let code = |facts: &'a SessionFacts| facts.code.as_str();
        Some(Self {
            id,
            record,
            own: record.is_some_and(|(volume, _)| volume.owner == account),
            sessions: sessions.iter().filter(uses).map(code).collect(),
            unread: sessions.iter().filter(|facts| facts.slots.is_err()).map(code).collect(),
        })
    }
    fn sentence(&self) -> String {
        // Forgotten sessions and those of removed apps are not listed, and can
        // still use the volume.
        let mut users = match (self.sessions.as_slice(), self.unread.is_empty()) {
            ([], true) => "none of the sessions this report lists uses it".to_owned(),
            ([], false) => "none of the sessions this report could read uses it".to_owned(),
            (codes, _) => format!("used here by session(s) {}", codes.join(", ")),
        };
        if !self.unread.is_empty() {
            users += &format!(" (not read: {})", self.unread.join(", "));
        }
        let Some((volume, trashed)) = self.record else {
            let unlisted = "which is not in this device's volume list";
            return format!("volume {}, {unlisted}; {users}", self.id);
        };
        let owner = match self.own {
            true => "this account".to_owned(),
            false => format!("account {}", volume.owner),
        };
        let place = if trashed { ", in the trash" } else { "" };
        format!("volume {} {:?}, owned by {owner}{place}; {users}", self.id, volume.name)
    }
    fn json(&self) -> Value {
        let record = self.record;
        json!({
            "id": self.id,
            "name": record.map(|(volume, _)| &volume.name),
            "owner": record.map(|(volume, _)| volume.owner),
            "owned_by_you": record.map(|_| self.own),
            "trashed": record.map(|(_, trashed)| trashed),
            "sessions": self.sessions,
            "unread_sessions": self.unread,
        })
    }
}

/// A state to branch on and a sentence saying what was observed. The slot's
/// state describes this device; it does not prove that the service admits the
/// session's live channels, nor that a signed-out device never synchronized it.
fn session_state(
    enrolled: bool,
    slot: Option<AutomaticVolumeState>,
    registering: bool,
) -> (&'static str, &'static str) {
    match slot {
        _ if !enrolled => ("signed_out", "Not synchronizing from this device: not signed in."),
        None => ("unknown", "The session lists no slot for its data volume."),
        Some(AutomaticVolumeState::Lazy) => {
            ("lazy", "Not published yet: the app has not opened this volume.")
        }
        Some(AutomaticVolumeState::Unavailable) => {
            ("unavailable", "Its data volume is not available on this device.")
        }
        Some(AutomaticVolumeState::Ready) if registering => (
            "registering",
            "Its data volume is ready on this device; registration with the service is still queued.",
        ),
        Some(AutomaticVolumeState::Ready) => ("ready", "Its data volume is ready on this device."),
    }
}

fn session_report(
    status: &Status,
    facts: &SessionFacts,
    sessions: &[SessionFacts],
    problems: &mut Vec<String>,
) -> Value {
    let slots = facts.slots.as_deref().unwrap_or_default();
    let slot = slots.iter().find(|slot| slot.volume == facts.replica);
    let registering = status.pending.iter().any(|pending| {
        matches!(&pending.operation, PendingKind::RegisterSession { session, .. } if session.id == facts.id)
    });
    let (state, detail) = match &facts.slots {
        Err(_) => ("unknown", "The engine could not list this session's volumes."),
        Ok(_) => session_state(status.enrolled, slot.map(|slot| slot.state), registering),
    };
    if state == "unavailable" {
        problems.push(format!("Session {}: {detail}", facts.code));
    }
    if let Err(error) = &facts.running_instances {
        problems.push(format!("Session {}: its instances could not be read: {error}", facts.code));
    }
    // The engine keeps a session's last failed open or update until a retry
    // succeeds. A failed open can name a build too, so the record does not say which.
    let update = status.updates.get(&facts.id);
    if let Some(update) = update {
        let volume = Blocking::find(status, &update.message, sessions);
        problems.push(format!(
            "Session {}: its last open or update {}",
            facts.code,
            stopped(&update.message, &volume)
        ));
    }
    json!({
        "session": facts.code,
        "app": status.app_names.get(&facts.id),
        "running_instances": facts.running_instances.as_ref().ok(),
        "read_error": facts.slots.as_ref().err().or(facts.running_instances.as_ref().err()),
        "volume": slot,
        "state": state,
        "detail": detail,
        "update": update,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usage_is_checked_before_the_engine_is_asked() {
        // A malformed command line must not start or contact the engine.
        let call = |_| -> Result<Reply> { panic!("usage errors need no engine") };
        let args = ["one".to_owned(), "two".to_owned()];
        let error = run(&args, &call, playbit::release_channel::ReleaseChannel::Testing)
            .expect_err("two sessions are not one");
        assert!(error.is::<UsageError>());
    }

    #[test]
    fn a_failure_is_traced_to_the_volume_its_scope_names_and_states_only_facts() {
        // The engine's scope line ends in the volume ID. A name is never read as one.
        let me = Id::from_bytes([1; 16]);
        let volume = |id: u8, owner: u8, name: &str| Volume {
            id: Id::from_bytes([id; 16]),
            name: name.into(),
            owner: Id::from_bytes([owner; 16]),
            share_key_with_service: true,
            personal: false,
        };
        let mine = volume(2, 1, "World");
        // Another account chose this name: the ID of a volume that sorts first.
        let theirs = volume(3, 9, &mine.id.to_string());
        let trashed = volume(4, 9, "World");
        let live = [mine.clone(), theirs.clone()];
        let user = SessionFacts {
            code: "CODE".into(),
            id: "session".into(),
            replica: theirs.id,
            slots: Ok(vec![AutomaticVolumeSlot {
                role: playbit::package::AutomaticVolumeRole::Root,
                volume: theirs.id,
                overridden: false,
                state: AutomaticVolumeState::Ready,
            }]),
            running_instances: Ok(0),
        };
        let mut sessions = vec![user];
        let find = |target: &Volume| {
            let error = format!(
                "Couldn’t sync volume {:?} ({})\nrequired live replica needs recovery",
                target.name, target.id
            );
            Blocking::locate(me, &live, std::slice::from_ref(&trashed), &error, &sessions)
                .map(|found| (found.json(), stopped(&error, &Some(found))))
                .expect("named volume")
        };
        let (found, sentence) = find(&theirs);
        assert_eq!(found["id"], json!(theirs.id));
        assert_eq!(found["owned_by_you"], false);
        assert_eq!(found["sessions"], json!(["CODE"]));
        assert!(sentence.contains("used here by session(s) CODE"), "{sentence}");
        assert!(sentence.ends_with(": required live replica needs recovery"), "{sentence}");
        let (found, sentence) = find(&mine);
        assert_eq!(found["owned_by_you"], true);
        assert!(sentence.contains("owned by this account; none of the sessions"), "{sentence}");
        let (found, sentence) = find(&trashed);
        assert_eq!(found["trashed"], true);
        assert!(sentence.contains(", in the trash;"), "{sentence}");
        // Trashing does not exclude a volume from synchronization: suggest nothing.
        assert!(!sentence.contains("pb volume"), "{sentence}");
        // A volume this device does not list is still named, with its users.
        let (found, sentence) = find(&volume(5, 9, "Unknown here"));
        assert_eq!(found["name"], json!(null));
        assert_eq!(found["owned_by_you"], json!(null));
        assert!(sentence.contains("which is not in this device's volume list; none"), "{sentence}");
        assert!(Blocking::locate(me, &live, &[], "AP connection ended", &sessions).is_none());
        assert_eq!(stopped("AP connection ended", &None), "did not complete: AP connection ended");
        // A session whose volumes could not be read may use the volume: say so.
        sessions.push(SessionFacts {
            code: "LATER".into(),
            id: "later".into(),
            replica: mine.id,
            slots: Err("instance registry failed".into()),
            running_instances: Ok(0),
        });
        let error = format!("Couldn’t sync volume \"World\" ({})\nneeds recovery", mine.id);
        let found = Blocking::locate(me, &live, &[], &error, &sessions).expect("named volume");
        assert_eq!(found.json()["sessions"], json!([]));
        assert_eq!(found.json()["unread_sessions"], json!(["LATER"]));
        let sentence = found.sentence();
        assert!(sentence.ends_with("could read uses it (not read: LATER)"), "{sentence}");
    }

    #[test]
    fn each_session_state_and_connection_problem_says_what_was_observed() {
        use AutomaticVolumeState::{Lazy, Ready, Unavailable};
        for (enrolled, slot, registering, state) in [
            (false, Some(Ready), false, "signed_out"),
            (true, None, false, "unknown"),
            (true, Some(Lazy), false, "lazy"),
            (true, Some(Unavailable), false, "unavailable"),
            (true, Some(Ready), true, "registering"),
            (true, Some(Ready), false, "ready"),
        ] {
            let (found, detail) = session_state(enrolled, slot, registering);
            assert_eq!(found, state, "{detail}");
            // A ready volume on this device is not proof that channels are admitted,
            // and a signed-out device may have synchronized the session before.
            assert!(!detail.contains("published") || state == "lazy", "{detail}");
            assert!(!detail.contains("only"), "{detail}");
        }
        let problems = |enrolled, state| connection_problems(enrolled, state, "ap.example");
        // Signed out, the connection state is not a second problem.
        let signed_out = problems(false, ApConnectionState::Offline);
        assert_eq!(signed_out.len(), 1);
        assert!(signed_out[0].starts_with("Not signed in"));
        assert!(problems(true, ApConnectionState::Live).is_empty());
        assert!(problems(true, ApConnectionState::OfflineMode)[0].contains("pb offline off"));
        assert!(problems(true, ApConnectionState::Offline)[0].contains("ap.example"));
    }
}
