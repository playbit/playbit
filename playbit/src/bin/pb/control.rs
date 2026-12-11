//! Controls address a GUI owner, independently of account/data management.
use crate::usage_error;
use playbit::{
    engine::{Request, Result, reply::Reply, session_instance::LaunchOwner},
    store::Id,
    ui::app_control::{
        self, Exchange, Operation,
        sequence::{Input, Sequence},
    },
};
use std::{
    io::{Read, Write},
    path::{Path, PathBuf},
    time::Duration,
};

/// Room for `sequence::STEPS_MAX` short lines and their comments.
const SCRIPT_BYTES_MAX: usize = 64 * 1024;

enum Command {
    Single(Operation),
    Script(Script),
}

pub(super) fn run(
    args: &[String],
    profile: &Path,
    call: &impl Fn(Request) -> Result<Reply>,
    channel: playbit::release_channel::ReleaseChannel,
) -> Result<serde_json::Value> {
    let (args, selected) = selection(args)?;
    let session = crate::session_argument(crate::argument(args, 1)?, channel)?;
    let command = match args[0].as_str() {
        "frame" if args.len() == 2 => Command::Single(Operation::Frame),
        "screenshot" if args.len() == 3 => Command::Single(Operation::Screenshot),
        "stop" if args.len() == 2 => Command::Single(Operation::Quit),
        "input" if args.len() >= 4 => {
            input(&args[2..].iter().map(String::as_str).collect::<Vec<_>>())?
        }
        _ => return Err(usage_error("Expected an app control and SESSION [--instance ID]")),
    };
    let Reply::InstanceOwners(owners) = call(Request::InstanceList { session })? else {
        return Err("Unexpected session-instance list reply".into());
    };
    let owner = app_control::select(owners, selected)?;
    let operation = match command {
        Command::Single(operation) => operation,
        Command::Script(script) => return script.run(profile, &owner),
    };
    let reply = Exchange::connect(profile, &owner, operation)?.receive()?;
    if let app_control::Reply::Screenshot { instance, generation, png } = reply {
        let destination = std::path::absolute(&args[2])?;
        super::files::export(&destination, |file| file.write_all(&png).map_err(Into::into))?;
        return Ok(serde_json::json!({"instance": instance, "generation": generation,
            "path": destination, "bytes": png.len()}));
    }
    Ok(serde_json::to_value(reply)?)
}

const LOGS_USAGE: &str =
    "Expected pb logs SESSION [--instance ID] [--follow] [--grep TEXT] [--json]";
#[derive(Debug, Default, PartialEq, Eq)]
struct LogOptions {
    session: String,
    instance: Option<Id>,
    follow: bool,
    grep: Option<String>,
    json: bool,
}
impl LogOptions {
    fn parse(args: &[String]) -> Result<Self> {
        let mut options = Self::default();
        let mut args = args.iter();
        options.session = args.next().ok_or_else(|| usage_error(LOGS_USAGE))?.clone();
        while let Some(option) = args.next() {
            match option.as_str() {
                "--instance" if options.instance.is_none() => {
                    let id = args.next().ok_or_else(|| usage_error(LOGS_USAGE))?;
                    options.instance = Some(Id::parse(id).map_err(usage_error)?);
                }
                "--grep" if options.grep.is_none() => {
                    let text = args.next().ok_or_else(|| usage_error(LOGS_USAGE))?;
                    if text.is_empty() {
                        return Err(usage_error("--grep needs text to match"));
                    }
                    options.grep = Some(text.clone());
                }
                "--follow" if !options.follow => options.follow = true,
                "--json" if !options.json => options.json = true,
                _ => return Err(usage_error(LOGS_USAGE)),
            }
        }
        Ok(options)
    }
}

/// One `pb logs --follow` owns a log-delivery thread and connection per instance.
#[cfg(target_os = "macos")]
const FOLLOWED_INSTANCES_MAX: usize = 8;

/// One output form per entry: the guest's text, or with --json one object.
/// Several instances are told apart by their ID, which --instance accepts.
#[derive(Clone)]
pub(super) struct LogPrinter {
    instance: Id,
    labelled: bool,
    grep: Option<String>,
    json: bool,
}
impl LogPrinter {
    /// An entry can span lines, such as a crash report. Every line of it carries
    /// the instance, so no entry can pass for another instance's output.
    fn text(&self, entry: &app_control::LogEntry) -> Result<Option<String>> {
        if self.grep.as_ref().is_some_and(|text| !entry.message.contains(text.as_str())) {
            return Ok(None);
        }
        Ok(Some(if self.json {
            serde_json::to_string(&serde_json::json!({
                "instance": self.instance,
                "timestamp_micros": entry.timestamp_micros,
                "severity": entry.severity,
                "message": entry.message,
            }))?
        } else if self.labelled {
            let lines = entry.message.split('\n');
            lines.map(|line| format!("[{}] {line}", self.instance)).collect::<Vec<_>>().join("\n")
        } else {
            entry.message.clone()
        }))
    }
    /// Names the followed app in diagnostics as `pb run` does, plus its instance
    /// when several are read at once.
    #[cfg(any(target_os = "macos", test))]
    pub(super) fn subject(&self) -> String {
        if self.labelled { format!("App instance {}", self.instance) } else { "App".into() }
    }
    pub(super) fn print(&self, batch: &app_control::LogBatch) -> Result<()> {
        if batch.dropped != 0 {
            playbit::diagnostic!(
                "App log buffer of instance {} overwrote {} lines.",
                self.instance,
                batch.dropped
            );
        }
        let mut text = String::new();
        for entry in &batch.lines {
            if let Some(entry) = self.text(entry)? {
                text.push_str(&entry);
                text.push('\n');
            }
        }
        let mut output = std::io::stdout().lock();
        match output.write_all(text.as_bytes()).and_then(|()| output.flush()) {
            // The reader closed stdout, as in `pb logs SESSION | head`: nothing is left to do.
            Err(error) if error.kind() == std::io::ErrorKind::BrokenPipe => std::process::exit(0),
            result => Ok(result?),
        }
    }
}

/// Without --instance, read every running instance of the session.
pub(super) fn logs(
    args: &[String],
    profile: &Path,
    call: &impl Fn(Request) -> Result<Reply>,
    channel: playbit::release_channel::ReleaseChannel,
) -> Result<()> {
    let options = LogOptions::parse(&args[1..])?;
    if options.follow && !cfg!(target_os = "macos") {
        return Err(usage_error("pb logs --follow is available on macOS"));
    }
    let session = crate::session_argument(&options.session, channel)?;
    let Reply::InstanceOwners(owners) = call(Request::InstanceList { session })? else {
        return Err("Unexpected session-instance list reply".into());
    };
    let owners = match options.instance {
        Some(id) => vec![app_control::select(owners, Some(id))?],
        None => owners.into_iter().filter(|owner| owner.process.is_some()).collect(),
    };
    if owners.is_empty() {
        return Err("This session has no verified live app owner".into());
    }
    let labelled = owners.len() > 1;
    let printer = |owner: &LaunchOwner| LogPrinter {
        instance: owner.instance.id,
        labelled,
        grep: options.grep.clone(),
        json: options.json,
    };
    #[cfg(target_os = "macos")]
    if options.follow {
        return follow_all(profile, &owners, &printer);
    }
    read_once(profile, &owners, &printer)
}
/// An instance can exit after it was listed; the others are still read.
fn read_once(
    profile: &Path,
    owners: &[LaunchOwner],
    printer: &impl Fn(&LaunchOwner) -> LogPrinter,
) -> Result<()> {
    let mut unread = 0_usize;
    for owner in owners {
        let read = || -> Result<()> {
            let reply =
                Exchange::connect(profile, owner, Operation::Logs { after: None })?.receive()?;
            let app_control::Reply::Logs(batch) = reply else {
                return Err("Unexpected app log reply".into());
            };
            printer(owner).print(&batch)
        };
        if let Err(error) = read() {
            if owners.len() == 1 {
                return Err(error);
            }
            playbit::diagnostic!("Could not read instance {}: {error}", owner.instance.id);
            unread += 1;
        }
    }
    match unread {
        0 => Ok(()),
        _ => {
            Err(format!("Could not read the logs of {unread} of {} instances", owners.len()).into())
        }
    }
}
/// One bounded consumer per instance; each ends when its app exits. An instance
/// can exit after it was listed; the others are still followed.
#[cfg(target_os = "macos")]
fn follow_all(
    profile: &Path,
    owners: &[LaunchOwner],
    printer: &impl Fn(&LaunchOwner) -> LogPrinter,
) -> Result<()> {
    if owners.len() > FOLLOWED_INSTANCES_MAX {
        return Err(usage_error(format!(
            "This session has {} running instances and pb logs --follow reads at most \
             {FOLLOWED_INSTANCES_MAX} at once; add --instance ID",
            owners.len()
        )));
    }
    let mut follows = Vec::with_capacity(owners.len());
    let mut stopped = 0_usize;
    for owner in owners {
        match crate::logs::Follow::start_with(profile, owner, Some(printer(owner))) {
            Ok(follow) => follows.push(follow),
            Err(error) if owners.len() == 1 => return Err(error),
            Err(error) => {
                playbit::diagnostic!("Could not follow instance {}: {error}", owner.instance.id);
                stopped += 1;
            }
        }
    }
    let exits = follows.into_iter().map(crate::logs::Follow::wait_exit);
    stopped += exits.filter(|exited| !exited).count();
    match stopped {
        0 => Ok(()),
        // Covers an instance that had exited before it could be attached.
        _ => Err(format!(
            "{stopped} of {} instances could not be followed until their app exited",
            owners.len()
        )
        .into()),
    }
}

/// `args` follows `pb input SESSION`. Everything is validated here, before
/// the owner lookup and before the first event is sent.
fn input(args: &[&str]) -> Result<Command> {
    match args {
        ["script", source] => Ok(Command::Script(Script::parse(&read_script(source)?)?)),
        ["key", event @ .., "--hold", hold] => {
            Ok(Command::Script(Script::hold(event, hold).map_err(usage_error)?))
        }
        _ => Ok(Command::Single(
            input_event(args).and_then(|input| input.operation()).map_err(usage_error)?,
        )),
    }
}

/// The one-event grammar shared by `pb input SESSION` and script lines.
fn input_event(args: &[&str]) -> Result<Input> {
    match args {
        ["click", target] => Ok(Input::Click { target: target.parse()? }),
        ["submit", target, text] => {
            Ok(Input::Submit { target: target.parse()?, text: (*text).into() })
        }
        ["key", event @ .., transition] => {
            let pressed = match *transition {
                "down" => true,
                "up" => false,
                _ => return Err("Expected key transition down or up".into()),
            };
            key_input(event, pressed)
        }
        ["pointer", target, phase, x, y, button @ ..] if button.len() <= 1 => Ok(Input::Pointer {
            target: target.parse()?,
            phase: (*phase).into(),
            x: x.parse()?,
            y: y.parse()?,
            button: button.first().map(|button| (*button).into()),
        }),
        _ => Err("Expected click, submit, key or pointer arguments (see pb help input)".into()),
    }
}

/// `event` is `[TARGET] KEY`.
fn key_input(event: &[&str], pressed: bool) -> Result<Input> {
    let (target, key) = match event {
        [key] => (None, key),
        [target, key] => (Some(target.parse()?), key),
        _ => return Err("Expected key KEY (see pb help input)".into()),
    };
    Ok(Input::Key { target, key: (*key).into(), pressed })
}

/// `450ms` or `2s`: a whole number directly followed by its unit.
fn duration(text: &str) -> Result<Duration> {
    let digits = text.find(|character: char| !character.is_ascii_digit()).unwrap_or(text.len());
    let (number, unit) = text.split_at(digits);
    match (number.parse(), unit) {
        (Ok(number), "ms") => Ok(Duration::from_millis(number)),
        (Ok(number), "s") => Ok(Duration::from_secs(number)),
        _ => Err("Expected a duration such as 450ms or 1s".into()),
    }
}

fn read_script(source: &str) -> Result<String> {
    let input: Box<dyn Read> = if source == "-" {
        Box::new(std::io::stdin().lock())
    } else {
        Box::new(
            std::fs::File::open(source)
                .map_err(|error| format!("Cannot open the input script {source}: {error}"))?,
        )
    };
    let mut text = String::new();
    input.take(SCRIPT_BYTES_MAX as u64 + 1).read_to_string(&mut text)?;
    if text.len() > SCRIPT_BYTES_MAX {
        return Err(usage_error("The input script exceeds 64 KiB"));
    }
    Ok(text)
}

/// A validated sequence and the files its screenshots are written to.
struct Script {
    /// Names a step in errors: a script line, or a step of a held key.
    unit: &'static str,
    sequence: Sequence,
    /// One destination per screenshot step, in step order.
    destinations: Vec<PathBuf>,
}

impl Script {
    /// Key down, wait, key up.
    fn hold(event: &[&str], hold: &str) -> Result<Self> {
        let mut sequence = Sequence::default();
        sequence.input(1, key_input(event, true)?)?;
        sequence.wait(duration(hold)?)?;
        sequence.input(3, key_input(event, false)?)?;
        Ok(Self { unit: "step", sequence, destinations: vec![] })
    }

    fn parse(text: &str) -> Result<Self> {
        let mut script = Self { unit: "line", sequence: Sequence::default(), destinations: vec![] };
        for (index, line) in text.lines().enumerate() {
            let number = index + 1;
            script
                .line(number, line.trim())
                .map_err(|error| usage_error(format!("line {number}: {error}")))?;
        }
        if script.sequence.steps() == 0 {
            return Err(usage_error("The input script has no steps"));
        }
        Ok(script)
    }

    fn line(&mut self, number: usize, line: &str) -> Result<()> {
        if line.is_empty() || line.starts_with('#') {
            return Ok(());
        }
        let (command, rest) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
        let rest = rest.trim_start();
        match command {
            "wait" => self.sequence.wait(duration(rest)?),
            "screenshot" => {
                if rest.is_empty() || rest.ends_with('/') {
                    return Err("Expected screenshot FILE.png".into());
                }
                // These checks report a mistaken destination before any input
                // is sent. They do not prove the file can be written: files are
                // written after the last step, so a write error never stops the
                // input midway. A script is a file that can be shared, so it
                // writes PNG files only.
                let destination = std::path::absolute(rest)?;
                let png = |extension: &std::ffi::OsStr| extension.eq_ignore_ascii_case("png");
                if !destination.extension().is_some_and(png) {
                    return Err("Expected screenshot FILE.png".into());
                }
                if destination.is_dir() {
                    return Err("The screenshot's destination is a directory".into());
                }
                if !destination.parent().is_some_and(Path::is_dir) {
                    return Err("The screenshot's directory does not exist".into());
                }
                if self.destinations.contains(&destination) {
                    return Err("An earlier screenshot already writes this file".into());
                }
                self.sequence.screenshot(number)?;
                self.destinations.push(destination);
                Ok(())
            }
            // TEXT is the rest of the line, so it can contain spaces.
            "submit" => {
                let (target, text) =
                    rest.split_once(char::is_whitespace).ok_or("Expected submit TARGET TEXT")?;
                self.sequence.input(number, input_event(&["submit", target, text.trim_start()])?)
            }
            "click" | "key" | "pointer" => self
                .sequence
                .input(number, input_event(&line.split_whitespace().collect::<Vec<_>>())?),
            _ => Err("Expected key, click, submit, pointer, wait or screenshot".into()),
        }
    }

    fn run(&self, profile: &Path, owner: &LaunchOwner) -> Result<serde_json::Value> {
        // At most SCREENSHOTS_MAX captures are held until the input has ended.
        let mut captures = Vec::new();
        let outcome = self.sequence.execute(
            self.unit,
            |operation| Exchange::connect(profile, owner, operation)?.receive(),
            |line, png| {
                captures.push((line, png));
                Ok(())
            },
        );
        // Those taken before a failed step are still written.
        let (screenshots, unwritten) = write_captures(&captures, &self.destinations);
        let outcome = match (outcome, unwritten.is_empty()) {
            (outcome, true) => outcome?,
            // Say that the input ran, so the caller does not send it again.
            (Ok(_), false) => {
                let written = screenshots.len();
                return Err(format!(
                    "Every step ran and {written} of {} screenshots were written. {}",
                    captures.len(),
                    unwritten.join(" ")
                )
                .into());
            }
            (Err(error), false) => return Err(format!("{error} {}", unwritten.join(" ")).into()),
        };
        Ok(serde_json::json!({
            "instance": owner.instance.id,
            "generation": owner.instance.owner_generation,
            "steps": self.sequence.steps(),
            "elapsed_ms": outcome.elapsed_ms,
            "late_ms_max": outcome.late_ms_max,
            "screenshots": screenshots,
        }))
    }
}

/// Writes each capture to its destination, in step order. Returns the files
/// written and one sentence for each that could not be: a file that fails
/// does not keep the later ones from being written.
fn write_captures(
    captures: &[(usize, Vec<u8>)],
    destinations: &[PathBuf],
) -> (Vec<serde_json::Value>, Vec<String>) {
    assert!(captures.len() <= destinations.len(), "every capture has a destination");
    let (mut written, mut unwritten) = (Vec::new(), Vec::new());
    for ((line, png), destination) in captures.iter().zip(destinations) {
        match super::files::export(destination, |file| file.write_all(png).map_err(Into::into)) {
            Ok(()) => written
                .push(serde_json::json!({"line": line, "path": destination, "bytes": png.len()})),
            Err(error) => unwritten
                .push(format!("line {line}: Could not write {}: {error}.", destination.display())),
        }
    }
    (written, unwritten)
}

fn selection(args: &[String]) -> Result<(&[String], Option<Id>)> {
    let length = args.len();
    if length >= 2 && args[length - 2] == "--instance" {
        return Ok((&args[..length - 2], Some(Id::parse(&args[length - 1]).map_err(usage_error)?)));
    }
    if args.iter().any(|arg| arg == "--instance") {
        return Err(usage_error("Place --instance ID after the app control arguments"));
    }
    Ok((args, None))
}

/// Launch claim readiness is an engine lifecycle notification, not a timer or
/// another launch intent. Keep the original instance throughout this wait.
#[cfg(target_os = "macos")]
pub(super) fn wait_owner(
    session: &str,
    instance: Id,
    call: &impl Fn(Request) -> Result<Reply>,
) -> Result<LaunchOwner> {
    let Reply::Changes(mut token) = call(Request::WaitChanges { after: None })? else {
        return Err("Unexpected launch readiness cursor".into());
    };
    loop {
        let Reply::InstanceOwners(owners) =
            call(Request::InstanceList { session: session.into() })?
        else {
            return Err("Unexpected launch owner reply".into());
        };
        let owner = owners.into_iter().find(|owner| owner.instance.id == instance).ok_or(
            "The original launch reservation is no longer live; inspect it before launching again",
        )?;
        if owner.process.is_some() {
            return Ok(owner);
        }
        let Reply::Changes(changed) = call(Request::WaitChanges { after: Some(token) })? else {
            return Err("Unexpected owner claim wake".into());
        };
        token = changed;
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "Tests assert exact tool selection syntax.")]
mod tests {
    use super::*;
    #[test]
    fn canvas_and_window_keys_reach_the_owner_lookup() {
        // Stop both published command forms after parsing and before resolving any live owner.
        for keys in [vec!["7", "up", "down"], vec!["F12", "up"], vec!["space", "--hold", "300ms"]] {
            let args = ["input", "123456789ABCDEFGHJKLMN", "key"]
                .into_iter()
                .chain(keys)
                .map(String::from)
                .collect::<Vec<_>>();
            let result = run(
                &args,
                Path::new("."),
                &|request| {
                    assert!(matches!(request, Request::InstanceList { .. }));
                    Err("parsed key input".into())
                },
                playbit::release_channel::ReleaseChannel::Testing,
            );
            assert_eq!(result.unwrap_err().to_string(), "parsed key input");
        }
    }

    #[test]
    fn instance_selection_is_explicit_and_preserves_input_payloads() {
        let args: Vec<String> = [
            "input",
            "session",
            "submit",
            "100",
            "--instance",
            "--instance",
            &playbit::identifier::encode(&[0x01; 16]),
        ]
        .into_iter()
        .map(String::from)
        .collect();
        let (payload, instance) = selection(&args).unwrap();
        assert_eq!(payload[4], "--instance");
        assert_eq!(instance, Some(Id::from_bytes([1; 16])));
        assert!(selection(&["frame".into(), "--instance".into()]).is_err());
    }

    #[test]
    fn log_options_combine_in_any_order_and_lines_have_one_form() {
        let instance = Id::from_bytes([1; 16]);
        let parse = |args: &[&str]| {
            LogOptions::parse(&args.iter().map(|arg| (*arg).to_owned()).collect::<Vec<_>>())
        };
        let id = instance.to_string();
        let options =
            parse(&["session", "--grep", "net", "--follow", "--instance", &id, "--json"]).unwrap();
        assert_eq!(
            options,
            LogOptions {
                session: "session".into(),
                instance: Some(instance),
                follow: true,
                grep: Some("net".into()),
                json: true,
            }
        );
        for invalid in [
            &[][..],
            &["session", "--follow", "--follow"],
            &["session", "--grep"],
            &["session", "--grep", ""],
            &["session", "extra"],
            &["session", "--bogus"],
            &["session", "--json", "--json"],
            &["session", "--grep", "a", "--grep", "b"],
            &["session", "--instance", &id, "--instance", &id],
        ] {
            assert!(parse(invalid).is_err(), "{invalid:?}");
        }

        let entry = |message: &str| {
            app_control::LogEntry::recorded(message.into(), app_control::LogSeverity::Info)
        };
        let mut printer =
            LogPrinter { instance, labelled: false, grep: Some("net".into()), json: false };
        assert_eq!(printer.text(&entry("net ready")).unwrap().as_deref(), Some("net ready"));
        assert_eq!(printer.text(&entry("frame 7")).unwrap(), None);
        assert_eq!(printer.subject(), "App");
        printer.labelled = true;
        assert_eq!(printer.subject(), format!("App instance {id}"));
        // A multi-line entry, such as a crash report, is one match and stays attributed.
        assert_eq!(
            printer.text(&entry("net down\n[other] frame")).unwrap(),
            Some(format!("[{id}] net down\n[{id}] [other] frame"))
        );
        printer.json = true;
        let line: serde_json::Value =
            serde_json::from_str(&printer.text(&entry("net ready\nagain")).unwrap().unwrap())
                .unwrap();
        assert_eq!(line["instance"], id);
        assert_eq!(line["message"], "net ready\nagain");
    }

    #[test]
    fn durations_are_a_whole_number_with_a_unit() {
        // Parse both units, then every malformed shape the grammar excludes.
        assert_eq!(duration("450ms").unwrap(), Duration::from_millis(450));
        assert_eq!(duration("2s").unwrap(), Duration::from_secs(2));
        assert_eq!(duration("0ms").unwrap(), Duration::ZERO);
        for text in ["", "450", "ms", "1.5s", "-1s", "1 s", "1m", "1sec", "99999999999999999999s"] {
            assert!(duration(text).is_err(), "{text:?}");
        }
    }

    #[test]
    fn a_script_plans_every_step_with_the_single_event_grammar() {
        // Parse one line of each kind, then read the plan and the held-key shorthand.
        let directory = tempfile::tempdir().unwrap();
        let text = format!(
            "# Hold right while tapping space.\n\n  key right down\nwait 450ms\n\
             key 7 space down\nclick 100\nsubmit 100 two words\n\
             pointer 1 move 140 90 primary\nwait 1s\nscreenshot {}/after jump.png\n\
             key right up\n",
            directory.path().display()
        );
        let script = Script::parse(&text).unwrap();
        assert_eq!(script.sequence.steps(), 9);
        assert_eq!(script.sequence.duration(), Duration::from_millis(1450));
        assert_eq!(script.destinations, [directory.path().join("after jump.png")]);

        let hold = Script::hold(&["7", "space"], "300ms").unwrap();
        assert_eq!((hold.sequence.steps(), hold.sequence.duration().as_millis()), (3, 300));
        assert!(Script::hold(&["space"], "61s").is_err());
        assert!(Script::hold(&["unknown"], "1s").is_err());
    }

    #[test]
    fn a_screenshot_that_cannot_be_written_is_named_and_the_others_are_written() {
        let directory = tempfile::tempdir().unwrap();
        let (first, last) = (directory.path().join("a.png"), directory.path().join("c.png"));
        // The directory is checked when the script is read and can be gone by now.
        let gone = directory.path().join("gone/b.png");
        let captures = [(2, b"one".to_vec()), (4, b"two".to_vec()), (6, b"three".to_vec())];
        let (written, unwritten) =
            write_captures(&captures, &[first.clone(), gone.clone(), last.clone()]);
        assert_eq!(std::fs::read(&first).unwrap(), b"one");
        assert_eq!(std::fs::read(&last).unwrap(), b"three");
        assert_eq!(written.len(), 2);
        assert_eq!(written[1], serde_json::json!({"line": 6, "path": last, "bytes": 5}));
        assert_eq!(unwritten.len(), 1);
        let expected = format!("line 4: Could not write {}: ", gone.display());
        assert!(unwritten[0].starts_with(&expected), "{}", unwritten[0]);
    }

    #[test]
    fn an_invalid_script_names_its_line_and_never_reaches_the_owner_lookup() {
        // Put each fault on line 3 of a file and run the published command form.
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("input.pbinput");
        let taken = directory.path().join("taken.png");
        std::fs::create_dir(&taken).unwrap();
        let (taken, shot) =
            (taken.display(), directory.path().join("shot.png").display().to_string());
        let steps = playbit::ui::app_control::sequence::STEPS_MAX;
        for (line, expected) in [
            ("key unknown down", "line 3: Unknown Playbit key name"),
            ("key space sideways", "line 3: Expected key transition down or up"),
            ("key space --hold 1s", "line 3: Expected key transition down or up"),
            ("key 7 enter down", "line 3: Expected canvas key left, right, up, down or space"),
            ("pointer 1 up 1 1 primary", "line 3: Expected primary for down"),
            ("pointer 1 down x 1", "line 3: invalid digit found in string"),
            ("submit 100", "line 3: Expected submit TARGET TEXT"),
            ("wait 450", "line 3: Expected a duration such as 450ms or 1s"),
            ("wait 61s", "line 3: A wait is at most 60 s"),
            ("screenshot", "line 3: Expected screenshot FILE.png"),
            ("screenshot missing/shot.png", "line 3: The screenshot's directory does not exist"),
            ("screenshot shot.txt", "line 3: Expected screenshot FILE.png"),
            ("screenshot /tmp", "line 3: Expected screenshot FILE.png"),
            ("screenshot shot.png/", "line 3: Expected screenshot FILE.png"),
            (&format!("screenshot {taken}"), "line 3: The screenshot's destination is a directory"),
            (
                &format!("screenshot {shot}\nscreenshot {shot}"),
                "line 4: An earlier screenshot already writes this file",
            ),
            ("stop", "line 3: Expected key, click, submit, pointer, wait or screenshot"),
            (&"click 1\n".repeat(steps), &format!("line {}: A sequence has at most", steps + 2)),
            (&"wait 60s\n".repeat(6), "line 8: A sequence lasts at most 300 s"),
            (&"#\n".repeat(SCRIPT_BYTES_MAX), "The input script exceeds 64 KiB"),
        ] {
            std::fs::write(&path, format!("key space down\n# comment\n{line}\n")).unwrap();
            let args = ["input", "123456789ABCDEFGHJKLMN", "script", path.to_str().unwrap()]
                .map(String::from);
            let error = run(
                &args,
                Path::new("."),
                &|_| panic!("an invalid script reached the owner lookup"),
                playbit::release_channel::ReleaseChannel::Testing,
            )
            .unwrap_err();
            assert!(error.to_string().starts_with(expected), "{line:?}: {error}");
            assert!(error.is::<playbit::engine::failure::UsageError>());
        }
        std::fs::write(&path, "# Only a comment.\n").unwrap();
        assert!(Script::parse(&read_script(path.to_str().unwrap()).unwrap()).is_err());
    }
}
