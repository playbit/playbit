# Games and realtime

A game is an ordinary Playbit app whose scene is one canvas redrawn from display
frames. Read the installed SDK for signatures before writing code:
`../../playbit-api/src/ui/mod.rs` (canvas items and limits), `src/abi/syscall.rs`
(event kinds, frames), `src/abi/input.rs` (window input) and
`src/context/audio.rs`. Every limit below is a named constant in those files.
Check the installed copy before relying on a number.

`pb init --template canvas` scaffolds the loop below: a viewport canvas, a
fixed-step simulation, key and pointer input and a pixel buffer drawn at a
whole-number scale. `--template multiplayer` adds a room and draws its canvas
over the whole window.

## Canvas loop

`ViewEncoder::viewport_canvas(id, width, height, CanvasFrames::Continuous, &items)`
draws a canvas over the padded content area. It is the scene root, with no
column around it. Its nonzero `id` is the target of its pointer and frame events.
`ViewEncoder::canvas` is the inline form for a canvas inside a column or row.

To cover the whole window, as the multiplayer starter does, call
`canvas_with_options` with `CanvasOptions { extent: CanvasExtent::Window,
clear_color: Some(color), .. }`. Before the root, set
`window_style(WindowStyle::STANDARD | WindowStyle::TRANSPARENT_TITLEBAR |
WindowStyle::THEME_DARK)` and a `ThemeColor::WindowBackground` override of the
same color so resizing shows no seam. `SurfaceChanged` then reports the whole
window, up to `MAX_WINDOW_CANVAS_EDGE`. The titlebar covers the top 32 points:
presses there move the window and its buttons hide what is drawn, so keep text
and play below it.

The host reports the available area through `EventKind::SurfaceChanged` (target
zero). Decode it with `Surface::decode(event.data)` and keep `width`, `height`,
`pixel_scale` and `inputs`. Draw at a default size until the first one arrives.
Clamp both edges to 1–4,096 (`MAX_CANVAS_EDGE`) before encoding. A zero
dimension means no visible area: release held keys and pointers.

While a `Continuous` canvas is visible the host sends `EventKind::Frame` to the
canvas ID. `FrameInput::decode(event.data)` gives `elapsed_us`, the display time
since the previous frame in microseconds, from 1 through 100,000. Pauses are
clamped to 100 ms and at most one frame is pending, so frames never arrive as a
backlog. Accumulate the elapsed time and advance a fixed-step simulation:

```rust
EventKind::Frame if event.target == CANVAS => {
    if let Ok(frame) = FrameInput::decode(event.data) {
        app.time = (app.time + frame.elapsed_us as f32 / 1_000_000.).min(0.12);
        while app.time >= 1. / HZ as f32 {
            app.step();
            app.time -= 1. / HZ as f32;
        }
        dirty = true;
    }
}
```

Handle every event of the turn first, then submit one scene, and only when
something changed. `CanvasFrames::Static` keeps input without frame events; use
it for screens that do not animate.

Frames stop while the window is not visible, which includes a window that
other windows cover completely. For work that must continue, such
as an authoritative simulation or a network heartbeat, call
`context.wake_after(delay_ms)`. It queues one `EventKind::Wake`. The delay is
1,000–86,400,000 ms (`MIN_WAKE_DELAY_MS`, `MAX_WAKE_DELAY_MS`). Each call
replaces the instance's single pending wake, and delivery can be late. Arm it at
startup and again in the Wake handler. One second is the floor, so a wake is a
background heartbeat, never an animation timer. Record whether a Frame arrived
since the previous Wake and catch up in bounded fixed steps only when none did.

## Input

Read keys and pointers as **window input**. It provides the full keyboard,
modifiers, hover, scroll, gestures and gamepads. Declare `ui.input.v1` and call
`view.window_input(input::POINTER | input::KEYBOARD)` before the root on every
submission. The families are `POINTER`, `KEYBOARD`, `SCROLL`, `GESTURE` and
`GAMEPAD`. A scene that omits the call gets no raw input at all. Frame events
do not depend on it. Decode with `event.input()`:

```rust
EventKind::WindowKeyboard => {
    if let Ok((_, Input::Keyboard(key))) = event.input() {
        match key.device_key {
            Key::Left | Key::A => game.left = key.pressed,
            Key::Right | Key::D => game.right = key.pressed,
            _ => {}
        }
    }
}
```

`WindowKeyboard` has target zero and belongs to the active app window.
`device_key` is the physical key and `key` the logical one; `repeat` marks
auto-repeat and `text` carries the characters produced. The `Key` enum lists all
129 codes. `WindowPointer` targets the canvas under the pointer, or the one a
held drag began on, and zero elsewhere. It adds float `canvas_x`/`canvas_y`,
enter and leave phases, a `PRIMARY` flag and a button mask. Moves arrive without
a held button, so check the mask before treating one as a drag. The encoder
accepts `window_input` before any root, including a viewport canvas, and hosts
gate it on `ui.input.v1` alone. The canvas starter shows that pairing.

`Surface::inputs` holds `Surface::POINTER`, `KEYBOARD` and `TOUCH` bits. Use
them to choose control hints. Clear held state on up, cancel and a zero surface.

## Pixels and HUD

`CanvasItem::Pixels(CanvasPixels { bounds, source_width, source_height, rgba })`
draws a software-rendered buffer and needs `ui.canvas.pixels.v1`. The buffer is
tightly packed, row-major, straight-alpha sRGB RGBA8 of exactly
`source_width * source_height * 4` bytes. Each source edge is 1–4,096 and
`bounds.color` must be `Color(0)`. The destination `bounds` scale the source
independently per axis with nearest-neighbor sampling; source pixels are never
interpolated (see `CanvasPixels` in `src/ui/mod.rs`). Render at a small fixed
resolution and let the host enlarge it. A non-integer scale gives uneven pixel
sizes. Canvas units are logical; `Surface::pixel_scale` is physical pixels per
unit.

All canvases in one scene share `MAX_CANVAS_PIXEL_BYTES` (32 MiB),
`MAX_CANVAS_ITEMS` (4,096) and `MAX_CANVAS_TEXT_BYTES` (64 KiB). Every submit
copies the buffer into the scene, so a large buffer costs that much per frame; a
312×173 buffer is about 211 KiB. `context.host_limit(HostLimit::ViewBytes)`
returns this host's byte ceiling for one whole scene, which can be lower.

Items paint in order. Put `Pixels` first and overlay `CanvasItem::Rect` and
`CanvasItem::Text` for the HUD. Their colors are Display P3 `0xRRGGBBAA`.
`CanvasText` is one clipped line in the host UI font at the top left of its
`bounds`, colored by `bounds.color`, with `font_size` 1–96 and at most 4,096
bytes without control characters. Glyph metrics differ between hosts; leave
slack. The encoder panics on an item with a zero edge or one extending outside
the canvas, on a buffer of the wrong length and on scene totals over the limits.
Scale the layout from the current surface and drop empty rectangles before
encoding, especially after a resize.

## Audio

1. `context.begin_open_audio(preferred_sample_rate)` returns an operation handle.
   Zero selects 48,000 Hz; otherwise use 8,000–192,000.
2. On `EventKind::DataReady` whose `event.operation()` equals that handle, call
   `context.take_open_audio(handle)`. `Completion::Ready(audio)` is the output,
   `Completion::Pending` waits for the next event and an error ends the attempt.
3. `context.sound_open_pcm(audio, channel_count, sample_rate, pcm16_le)` returns
   a `Sound` at once. Supply signed 16-bit little-endian PCM with one or two
   channels, stereo interleaved left then right, at a source rate of
   8,000–192,000 Hz. The length is a nonzero multiple of `channel_count * 2`.
4. `context.sound_play(SoundInstance { sound, instance }, Gain(65_536),
   Timestamp(0), Timestamp(length_ns), flags)` starts playback.

The length is explicit, in nanoseconds of source sound. Zero is rejected and so
is a segment extending past the sound. For a whole sound use
`frames * 1_000_000_000 / sample_rate`, rounded up. `flags` is 0 or `SOUND_LOOP`.
`Gain` is fixed point; `UNITY_GAIN` (65,536) is the original amplitude and the
maximum. There is no file decoder: synthesize or decode into PCM in the app.

An execution holds at most 16 sounds (`MAX_SOUNDS`) and 1 MiB of PCM across them
(`MAX_SOUND_BYTES`, about 10.9 s of 48 kHz mono), eight playback instances
(`MAX_PLAYBACK_INSTANCES`) and 32 queued commands (`MAX_COMMANDS`). `instance` is
a caller-chosen `u32`. Playing the same sound and instance again restarts it. A
finished instance keeps its slot until `sound_stop`, so rotate through a fixed
set of at most eight and stop the oldest before reuse; otherwise `sound_play`
returns `LimitExceeded`. It returns `Unavailable` while sound is suspended for a
hidden app or after a device failure. Treat sound as optional and keep the game
running without it. Audio handles do not outlive the execution; open audio again
at startup.

## Host features

`required_host_features` in `playbit.toml` names what the app cannot run
without. A host lacking one refuses to start the app and names the missing
feature, instead of failing in the middle of a game. List at most 64 names in
any order; `pb` sorts them and drops repeats. Names are defined by `REGISTRY` in
`src/abi/syscall.rs` and the `*_FEATURE` constants in `src/ui/mod.rs` and
`src/abi/input.rs`. A misspelled name is one no host supports, so copy the
names you need:

- **Root canvas** (`viewport_canvas`): `"ui.canvas.viewport.v1"`
- **Pixel buffers** (`CanvasItem::Pixels`): `"ui.canvas.pixels.v1"`
- **Whole-window canvas, clear color**: `"ui.canvas.clear.v1", "ui.canvas.window.v1"`
- **Window style** (`window_style`): `"ui.window.style.v1"`
- **Inline canvas, frames**: none
- **Window input**: `"ui.input.v1"`
- **Wake**: `"wake.after"`
- **Sound effects**: `"audio.open.begin", "audio.open.take", "sound.open.pcm", "sound.play", "sound.stop"`
- **More audio controls**: `"audio.close"`, `"audio.sample-rate"`,
  `"audio.set-volume"`, `"audio.volume"`, `"sound.close"`, `"sound.seek"`,
  `"sound.set-balance"`, `"sound.set-gain"`, `"sound.tell"`
- **Identity** (`context.identity`): `"identity.read"`
- **Presence**: `"identity.read", "presence.read", "session.read"`
- **Session channels**: `"identity.read", "session.channel", "session.channel.begin", "session.channel.take", "session.read"`
- **Session info** (`context.session_info`): `"session.info"`

A multiplayer pixel game with window input, a background heartbeat and sound:

```toml
required_host_features = [
    "audio.open.begin", "audio.open.take", "identity.read", "presence.read",
    "session.channel", "session.channel.begin", "session.channel.take",
    "session.info", "session.read", "sound.open.pcm", "sound.play", "sound.stop",
    "ui.canvas.pixels.v1", "ui.canvas.viewport.v1", "ui.input.v1", "wake.after",
]
```

Declaring a name does not switch a capability on; the one exception is
`event.poll.deadline`, which `Context::poll_event_deadline` needs declared. An
undeclared capability still works where the host has it and returns
`Error::Unsupported` where it does not. `Context::capabilities` lists what this
host offers. To keep sound optional, leave the audio names out and continue
without it when opening fails.
