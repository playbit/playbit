//! Live UI controls go directly to the selected, engine-verified GUI owner.
use base64::{Engine as _, engine::general_purpose::STANDARD};
use playbit::{
    engine::{self, Request, Result, reply::Reply, session_instance::LaunchOwner},
    store::Id,
    ui::app_control::{
        self, Exchange, Operation,
        sequence::{self, Input, Sequence},
    },
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{process::Child, time::Duration};

/// GUI requests contain only short control metadata, never images or scene
/// bytes. The longest sequence step is under 120 bytes of JSON.
const ARGUMENTS_BYTES_MAX: usize = 32 * 1024;
const _: () = assert!(ARGUMENTS_BYTES_MAX >= 1024 + sequence::STEPS_MAX * 120);

pub(super) fn schema() -> Value {
    json!({
        "name":"playbit_gui",
        "description":"Inspect live Playbit instances, send window input, or capture a selected window as a PNG image. Input acknowledges queue admission; do not repeat an input after a lost response. Use separate key-down and key-up calls, including for simultaneous keys. For timing that matters, such as holding a key for 450 ms or tapping one key while holding another, send one input-sequence: its steps are key-input, pointer-input, wait {ms} and screenshot, run in order against one instance, with each wait relative to the previous step. A sequence is validated before its first step, blocks until its last, stops at the first failed step without releasing held keys, and allows 256 steps, 60 s per wait, 300 s in total and 8 screenshots. Pointer coordinates are local logical canvas units, and a move with button primary drags.",
        "inputSchema":{
            "type":"object",
            "properties":{
                "op":{"enum":["instance-list","key-input","pointer-input","screenshot","input-sequence"]},
                "session":{"type":"string","description":"Session join code, invitation link or retained session ID."},
                "instance":{"type":"string","description":"Instance ID from instance-list. Required for control when several instances are running."},
                "target":{"type":"integer","minimum":1,"maximum":u32::MAX},
                "key":{"type":"string","description":"A Playbit key name, such as Left, A, Space, or F12."},
                "pressed":{"type":"boolean","description":"True for key-down, false for key-up."},
                "phase":{"enum":["move","down","up","cancel"]},
                "x":{"type":"integer","minimum":0,"maximum":u32::MAX},
                "y":{"type":"integer","minimum":0,"maximum":u32::MAX},
                "button":{"enum":["none","primary"],"description":"Current button state. Defaults to primary for down and none otherwise."},
                "steps":{"type":"array","minItems":1,"maxItems":sequence::STEPS_MAX,
                    "description":"Ordered input-sequence steps. Key and pointer steps take the fields of their single calls.",
                    "items":{"type":"object","required":["op"],"oneOf":[
                        // The top-level field types do not apply inside an item.
                        {"properties":{"op":{"const":"key-input"},
                            "target":{"type":"integer","minimum":1,"maximum":u32::MAX},
                            "key":{"type":"string"},"pressed":{"type":"boolean"}},
                            "required":["key","pressed"],"additionalProperties":false},
                        {"properties":{"op":{"const":"pointer-input"},
                            "target":{"type":"integer","minimum":1,"maximum":u32::MAX},
                            "phase":{"enum":["move","down","up","cancel"]},
                            "x":{"type":"integer","minimum":0,"maximum":u32::MAX},
                            "y":{"type":"integer","minimum":0,"maximum":u32::MAX},
                            "button":{"enum":["none","primary"]}},
                            "required":["target","phase","x","y"],"additionalProperties":false},
                        {"properties":{"op":{"const":"wait"},
                            "ms":{"type":"integer","minimum":0,"maximum":sequence::WAIT_MAX.as_secs() * 1000,
                                "description":"Delay after the previous step, before the next one."}},
                            "required":["ms"],"additionalProperties":false},
                        {"properties":{"op":{"const":"screenshot"}},"additionalProperties":false}
                    ]}}
            },
            "required":["op","session"],
            "oneOf":[
                {"properties":{"op":{"const":"instance-list"},"session":{}},
                    "additionalProperties":false},
                {"properties":{"op":{"const":"screenshot"},"session":{},"instance":{}},
                    "additionalProperties":false},
                {"properties":{"op":{"const":"key-input"},"session":{},"instance":{},
                    "target":{},"key":{},"pressed":{}},
                    "required":["key","pressed"],"additionalProperties":false},
                {"properties":{"op":{"const":"pointer-input"},"session":{},"instance":{},
                    "target":{},"phase":{},"x":{},"y":{},"button":{}},
                    "required":["target","phase","x","y"],"additionalProperties":false},
                {"properties":{"op":{"const":"input-sequence"},"session":{},"instance":{},
                    "steps":{}},
                    "required":["steps"],"additionalProperties":false}
            ],
            "additionalProperties":false
        }
    })
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "kebab-case", deny_unknown_fields)]
enum Arguments {
    InstanceList {
        session: String,
    },
    Screenshot {
        session: String,
        instance: Option<Id>,
    },
    KeyInput {
        session: String,
        instance: Option<Id>,
        target: Option<u32>,
        key: String,
        pressed: bool,
    },
    PointerInput {
        session: String,
        instance: Option<Id>,
        target: u32,
        x: u32,
        y: u32,
        phase: String,
        button: Option<String>,
    },
    InputSequence {
        session: String,
        instance: Option<Id>,
        /// Decoded one by one, so a malformed step is reported by its number.
        steps: Vec<Value>,
    },
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "kebab-case", deny_unknown_fields)]
enum Step {
    KeyInput { target: Option<u32>, key: String, pressed: bool },
    PointerInput { target: u32, x: u32, y: u32, phase: String, button: Option<String> },
    Wait { ms: u64 },
    Screenshot {},
}

enum Control {
    Single(Operation),
    Sequence(Sequence),
}

/// Validate every step before the first one is sent. Step numbers in errors
/// and results count from one.
fn plan(steps: Vec<Value>) -> Result<Sequence> {
    let mut sequence = Sequence::default();
    for (index, step) in steps.into_iter().enumerate() {
        let number = index + 1;
        let planned = match serde_json::from_value(step) {
            Ok(Step::KeyInput { target, key, pressed }) => {
                sequence.input(number, Input::Key { target, key, pressed })
            }
            Ok(Step::PointerInput { target, x, y, phase, button }) => {
                sequence.input(number, Input::Pointer { target, phase, x, y, button })
            }
            Ok(Step::Wait { ms }) => sequence.wait(Duration::from_millis(ms)),
            Ok(Step::Screenshot {}) => sequence.screenshot(number),
            Err(error) => Err(error.into()),
        };
        planned.map_err(|error| format!("step {number}: {error}"))?;
    }
    if sequence.steps() == 0 {
        return Err("An input sequence needs at least one step".into());
    }
    Ok(sequence)
}

/// Screenshots are returned as images in step order, followed by one summary.
fn run_sequence(
    sequence: &Sequence,
    owner: &LaunchOwner,
    send: impl FnMut(Operation) -> Result<app_control::Reply>,
) -> Result<Value> {
    let mut content = Vec::new();
    let mut screenshots = Vec::new();
    let outcome = sequence.execute("step", send, |step, png| {
        screenshots.push(json!({"step":step, "bytes":png.len()}));
        content.push(json!({"type":"image","mimeType":"image/png","data":STANDARD.encode(png)}));
        Ok(())
    })?;
    let info = json!({"instance":owner.instance.id, "generation":owner.instance.owner_generation,
        "steps":sequence.steps(), "elapsed_ms":outcome.elapsed_ms,
        "late_ms_max":outcome.late_ms_max, "screenshots":screenshots});
    content.push(json!({"type":"text","text":serde_json::to_string(&info)?}));
    Ok(json!({"content":content}))
}

pub(super) fn run(arguments: &str, launched: &mut Option<Child>) -> Result<Value> {
    // Bound the typed deserializer before admitting work to either owner.
    if arguments.len() > ARGUMENTS_BYTES_MAX {
        return Err("GUI control arguments exceed 32 KiB".into());
    }
    let (session, instance, control) = match serde_json::from_str(arguments)? {
        Arguments::InstanceList { session } => (session, None, None),
        Arguments::Screenshot { session, instance } => {
            (session, instance, Some(Control::Single(Operation::Screenshot)))
        }
        Arguments::KeyInput { session, instance, target, key, pressed } => {
            (session, instance, Some(Control::Single(Operation::key(target, &key, pressed)?)))
        }
        Arguments::PointerInput { session, instance, target, phase, x, y, button } => {
            let operation = Operation::pointer(target, &phase, x, y, button.as_deref())?;
            (session, instance, Some(Control::Single(operation)))
        }
        Arguments::InputSequence { session, instance, steps } => {
            (session, instance, Some(Control::Sequence(plan(steps)?)))
        }
    };

    let (profile, channel) = engine::profile::resolve_environment()?;
    let session = if playbit::identifier::valid(&session, 32) {
        session
    } else {
        engine::session_presentation::session_argument(&session, channel)?
    };
    // Bind both the engine lookup and the GUI socket to the same profile,
    // including when a long-running MCP client spans a settings change.
    engine::profile::initialize_selected(&profile, channel)?;
    let Reply::InstanceOwners(owners) =
        super::runtime_call(Request::InstanceList { session }, launched)?
    else {
        return Err("Unexpected session-instance list reply".into());
    };
    let Some(control) = control else {
        let live: Vec<_> = owners
            .into_iter()
            .filter(|owner| owner.process.is_some())
            .map(|owner| {
                json!({"instance":owner.instance.id, "generation":owner.instance.owner_generation,
                "build":owner.instance.build})
            })
            .collect();
        return Ok(json!({"content":[{"type":"text","text":serde_json::to_string(&live)?}]}));
    };
    let owner = app_control::select(owners, instance)?;
    let send = |operation| Exchange::connect(&profile, &owner, operation)?.receive();
    let operation = match control {
        Control::Single(operation) => operation,
        Control::Sequence(sequence) => return run_sequence(&sequence, &owner, send),
    };
    let reply = send(operation)?;
    match reply {
        app_control::Reply::Screenshot { instance, generation, png } => {
            let info = json!({"instance":instance, "generation":generation, "bytes":png.len()});
            Ok(
                json!({"content":[{"type":"image","mimeType":"image/png","data":STANDARD.encode(png)},
                {"type":"text","text":serde_json::to_string(&info)?}]}),
            )
        }
        app_control::Reply::Accepted { .. } => {
            Ok(json!({"content":[{"type":"text","text":serde_json::to_string(&reply)?}]}))
        }
        _ => Err("Unexpected GUI control reply".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_input_accepts_an_optional_canvas_target() {
        // Parse v0.1.3 canvas input and the new window form through the actual MCP argument type.
        for target in [Some(7u32), None] {
            let mut value = json!({"op":"key-input","session":"SESSION","key":"up","pressed":true});
            if let Some(id) = target {
                value["target"] = json!(id);
            }
            let Arguments::KeyInput { target: parsed, .. } =
                serde_json::from_value(value).expect("published key-input arguments")
            else {
                panic!("expected key-input")
            };
            assert_eq!(parsed, target);
        }
    }

    #[test]
    fn malformed_gestures_do_not_start_the_engine() {
        let mut child = None;
        for arguments in [
            r#"{"op":"key-input","session":"s","key":"up"}"#,
            r#"{"op":"key-input","session":"s","key":"unknown","pressed":true}"#,
            r#"{"op":"pointer-input","session":"s","target":1,"phase":"move","x":-1,"y":0}"#,
            r#"{"op":"screenshot","session":"s","instance":"bad-id"}"#,
        ] {
            assert!(run(arguments, &mut child).is_err());
            assert!(child.is_none());
        }
        // A well-formed session ID leaves the steps as the only fault, and the
        // error says which step, also when it does not decode at all.
        let session = playbit::identifier::encode(&[7; 32]);
        for (steps, expected) in [
            (json!([]), "An input sequence needs at least one step"),
            (json!([{"op":"wait","ms":1}, {"op":"wait","ms":60001}]), "step 2: A wait is at most"),
            (json!([{"op":"screenshot","path":"a.png"}]), "step 1: unknown field `path`"),
            (json!([{"op":"wait","ms":1}, {"op":"instance-list"}]), "step 2: unknown variant"),
            (json!([{"op":"key-input","key":"space"}]), "step 1: missing field `pressed`"),
        ] {
            let arguments = json!({"op":"input-sequence","session":session,"steps":steps});
            let error = run(&arguments.to_string(), &mut child).expect_err("malformed steps");
            assert!(error.to_string().starts_with(expected), "{error}");
            assert!(child.is_none());
        }
    }

    #[test]
    fn an_input_sequence_is_planned_whole_and_names_its_failing_step() {
        // Decode the published step forms, then make the third step invalid.
        let steps = |last: Value| {
            let arguments = json!({"op":"input-sequence","session":"SESSION","steps":[
                {"op":"key-input","key":"right","pressed":true},
                {"op":"wait","ms":450},
                last,
                {"op":"pointer-input","target":1,"phase":"down","x":120,"y":80},
                {"op":"screenshot"},
                {"op":"wait","ms":50},
                {"op":"key-input","key":"right","pressed":false}
            ]});
            let Arguments::InputSequence { steps, .. } =
                serde_json::from_value(arguments).expect("published input-sequence arguments")
            else {
                panic!("expected input-sequence")
            };
            plan(steps)
        };
        let sequence = steps(json!({"op":"key-input","target":1,"key":"space","pressed":true}))
            .expect("valid steps");
        assert_eq!((sequence.steps(), sequence.duration()), (7, Duration::from_millis(500)));
        let Err(error) = steps(json!({"op":"key-input","key":"unknown","pressed":true})) else {
            panic!("an unknown key was planned")
        };
        assert_eq!(error.to_string(), "step 3: Unknown Playbit key name");
    }
}
