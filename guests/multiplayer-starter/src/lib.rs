#[cfg(not(target_arch = "wasm32"))]
extern crate playbit;

// A multiplayer canvas app. Everyone in the session moves a square on one
// shared board, drawn into a small pixel framebuffer at the largest
// whole-number scale that fits. The canvas covers the whole window, beneath a
// transparent titlebar.
//
// One instance leads: it runs the simulation and publishes snapshots. The
// others are guests: they publish their controls and draw the leader's latest
// snapshot. `room.rs` decides who leads and carries the packets.
//
// When leadership changes, or the leader reconnects, the leader "settles" for
// a moment: it takes the newest state any member holds, so the board carries
// on. After that only the leader's state counts. Every member of the session
// is trusted that far; give a real game stricter rules for what a member may
// change.
//
// `playbit.toml` lists the host features this code uses in
// `required_host_features`, sorted. Add a feature there when you start using
// another one.

mod room;

use playbit_api::abi::input::{self, Input, Key, Pointer};
use playbit_api::abi::syscall::{EventKind, FrameInput, Reader};
use playbit_api::context::{Context, Surface};
use playbit_api::ui::{
    CanvasExtent, CanvasFrames, CanvasItem, CanvasOptions, CanvasPixels, CanvasRect, CanvasText,
    Color, ThemeColor, ThemeOverride, ViewEncoder, WindowStyle,
};
use room::{InstanceId, Room};

/// Event target of the canvas. Its pointer and Frame events carry this ID.
const CANVAS: u32 = 1;
/// Framebuffer size in pixels.
const WIDTH: u32 = 160;
const HEIGHT: u32 = 100;
/// Fills the window around the board.
const BACKGROUND: Color = Color(0x182230ff);
/// Points at the top of the window that the titlebar and its buttons cover.
const TITLEBAR: u32 = 32;
/// The simulation advances in fixed steps, whatever the display's frame rate.
const STEP: f32 = 1.0 / 60.0;
/// Seconds between packets.
const NETWORK_STEP: f32 = 0.05;
/// Seconds a new leader accepts newer state from the other members.
const SETTLE: f32 = 3.0;
/// Seconds without a control packet after which the leader treats a guest's
/// controls as released.
const QUIET: f32 = 0.5;
/// Player size in pixels and speed in pixels per second.
const PLAYER: u32 = 8;
const SPEED: f32 = 70.0;
/// Player colors, by position in the room's member list.
const COLORS: [[u8; 3]; 6] = [
    [255, 185, 88],
    [111, 211, 193],
    [237, 102, 83],
    [146, 170, 255],
    [214, 232, 120],
    [226, 148, 222],
];
/// The first byte of a packet names its kind.
const SNAPSHOT: u8 = 1;
const CONTROL: u8 = 2;

#[derive(Clone, Copy)]
struct Player {
    id: InstanceId,
    /// Top-left corner, in framebuffer pixels.
    x: f32,
    y: f32,
    /// Latest controls, −1 to 1 on each axis. Only the leader keeps these current.
    dx: f32,
    dy: f32,
    /// Seconds since these controls were last set.
    quiet: f32,
}

struct App {
    started: bool,
    surface: Surface,
    /// Held keys: left, right, up, down, space.
    keys: [bool; 5],
    /// Where the pointer is held down, in framebuffer pixels.
    pointer: Option<(f32, f32)>,
    /// Display time the simulation has yet to consume, in seconds.
    pending: f32,
    /// Seconds since the last packet.
    since_packet: f32,
    room: Room,
    /// Simulation steps so far. When leadership changes, the state with the
    /// highest tick continues.
    tick: u32,
    players: Vec<Player>,
    /// This instance led other members on the previous frame.
    led: bool,
    /// Seconds left in which this leader accepts newer state from a guest.
    settling: f32,
    /// This guest holds newer state than its settling leader, so it sends that
    /// state instead of controls until the leader has caught up.
    ahead: bool,
    /// Tightly packed RGBA8 rows, top to bottom.
    pixels: Vec<u8>,
}

#[allow(unsafe_code)]
#[unsafe(no_mangle)]
pub fn playbit_app() -> playbit_api::App {
    let app = App {
        started: false,
        // A SurfaceChanged event replaces this guess with the actual window size.
        surface: Surface {
            width: WIDTH * 4,
            height: HEIGHT * 4,
            pixel_scale: 1.0,
            inputs: Surface::KEYBOARD,
        },
        keys: [false; 5],
        pointer: None,
        pending: 0.0,
        since_packet: 0.0,
        room: Room::default(),
        tick: 0,
        players: Vec::new(),
        led: false,
        settling: 0.0,
        ahead: false,
        pixels: vec![0; (WIDTH * HEIGHT * 4) as usize],
    };
    playbit_api::app(app, turn, true)
}

fn turn(app: &mut App, context: &mut Context<'_>, view: &mut ViewEncoder<'_>) {
    let mut redraw = !app.started;
    if !app.started {
        app.started = true;
        app.room.start(context);
    }
    for event in context.raw_events() {
        if let Some((sender, packet)) = app.room.event(context, event) {
            app.receive(sender, packet);
        }
        match event.kind {
            EventKind::SurfaceChanged => {
                if let Ok(surface) = Surface::decode(event.data) {
                    app.surface = surface;
                    if surface.width == 0 || surface.height == 0 {
                        // A hidden window delivers no key or pointer releases and
                        // no frames, so tell the leader now that nothing is held.
                        app.keys = [false; 5];
                        app.pointer = None;
                        if !app.room.is_leader() {
                            app.room.send(context, &control_packet((0.0, 0.0)));
                        }
                    }
                    redraw = true;
                }
            }
            // Keys go to the active window, not to a canvas: their target is zero.
            EventKind::WindowKeyboard => {
                if let Ok((_, Input::Keyboard(key))) = event.input() {
                    // `device_key` is the key's place on the keyboard, whatever the
                    // layout. `key.key` is the key the layout assigns to it.
                    let held = match key.device_key {
                        Key::Left => 0,
                        Key::Right => 1,
                        Key::Up => 2,
                        Key::Down => 3,
                        Key::Space => 4,
                        _ => continue,
                    };
                    app.keys[held] = key.pressed;
                }
            }
            EventKind::WindowPointer if event.target == CANVAS => {
                if let Ok((_, Input::Pointer(pointer))) = event.input() {
                    app.point(pointer);
                }
            }
            // Continuous canvases receive one Frame per display refresh while
            // visible. A hidden leader therefore pauses the board for everyone;
            // `Context::wake_after` can keep it going in the background.
            EventKind::Frame if event.target == CANVAS => {
                if let Ok(frame) = FrameInput::decode(event.data) {
                    app.advance(context, frame.elapsed_us as f32 / 1_000_000.0);
                    redraw = true;
                }
            }
            _ => {}
        }
    }
    if redraw {
        app.render(context, view);
    }
}

/// Where the framebuffer sits in the window: centered below the titlebar, at
/// the largest whole-number scale that fits. The scale is zero when that area
/// is smaller than the framebuffer.
struct Layout {
    width: u32,
    height: u32,
    scale: u32,
    x: u32,
    y: u32,
}

impl App {
    fn layout(&self) -> Layout {
        // A window canvas has at least 1 unit per edge. A hidden window reports zero.
        let max = CanvasExtent::Window.max_edge();
        let width = self.surface.width.clamp(1, max);
        let height = self.surface.height.clamp(1, max);
        // The background covers the titlebar, but the board stays below it:
        // presses there move the window, and its buttons would hide players.
        let below = height.saturating_sub(TITLEBAR);
        let scale = (width / WIDTH).min(below / HEIGHT);
        Layout {
            width,
            height,
            scale,
            x: (width - WIDTH * scale) / 2,
            y: (height - below) + (below - HEIGHT * scale) / 2,
        }
    }

    fn point(&mut self, pointer: Pointer) {
        // Follow the first finger, or the mouse while its left button is down.
        // Hovering, other fingers and other buttons do nothing.
        if pointer.flags & input::PRIMARY == 0 {
            return;
        }
        // The mask lists the buttons still down, so releasing another one keeps the hold.
        let held = pointer.buttons & 1 != 0 && pointer.phase <= input::POINTER_UP;
        let layout = self.layout();
        self.pointer = (held && layout.scale > 0).then(|| {
            let scale = layout.scale as f32;
            (
                (pointer.canvas_x - layout.x as f32) / scale,
                (pointer.canvas_y - layout.y as f32) / scale,
            )
        });
    }

    /// This instance's controls, −1 to 1 on each axis.
    fn control(&self) -> (f32, f32) {
        let me = self.room.me();
        let player = self.players.iter().find(|player| player.id == me);
        if let (Some((x, y)), Some(player)) = (self.pointer, player) {
            // Head for the held pointer and settle on it.
            let half = PLAYER as f32 / 2.0;
            return (
                (x - player.x - half).clamp(-1.0, 1.0),
                (y - player.y - half).clamp(-1.0, 1.0),
            );
        }
        (
            f32::from(self.keys[1]) - f32::from(self.keys[0]),
            f32::from(self.keys[3]) - f32::from(self.keys[2]),
        )
    }

    fn advance(&mut self, context: &mut Context<'_>, elapsed: f32) {
        self.room.tick(context, elapsed);
        let control = self.control();
        let alone = self.room.members().len() == 1;
        let rejoined = self.room.take_rejoined();
        let leads_others = self.room.is_leader() && !alone && self.room.joined();
        if leads_others && (!self.led || rejoined) {
            // Just took over, reconnected, or the first other member arrived.
            self.settling = SETTLE;
        }
        self.led = leads_others;
        self.settling = (self.settling - elapsed).max(0.0);
        // A leader that lost its connection waits: the others play on under a
        // new leader, and their board is the newer one when this one returns.
        if self.room.is_leader() && (alone || self.room.joined()) {
            self.ahead = false;
            self.seat();
            // A guest that lost its connection, or hid while it had none, cannot
            // say that it let go, so controls that stop arriving count as released.
            for player in &mut self.players {
                player.quiet += elapsed;
                if player.quiet > QUIET {
                    player.dx = 0.0;
                    player.dy = 0.0;
                }
            }
            self.set_control(self.room.me(), control);
            // The host clamps a frame to 100 ms, which bounds this loop.
            self.pending += elapsed;
            while self.pending >= STEP {
                self.pending -= STEP;
                self.step();
            }
        }
        self.since_packet += elapsed;
        if self.since_packet >= NETWORK_STEP {
            self.since_packet = 0.0;
            let packet = if self.room.is_leader() || self.ahead {
                self.snapshot()
            } else {
                control_packet(control)
            };
            self.room.send(context, &packet);
        }
    }

    /// Give every member one player and remove the players of members who left.
    fn seat(&mut self) {
        let members = self.room.members();
        self.players.retain(|player| members.iter().any(|member| member.id == player.id));
        for member in members {
            if !self.players.iter().any(|player| player.id == member.id) {
                let column = self.players.len() as u32 % 6;
                self.players.push(Player {
                    id: member.id,
                    x: (28 + column * 20) as f32,
                    y: ((HEIGHT - PLAYER) / 2) as f32,
                    dx: 0.0,
                    dy: 0.0,
                    quiet: 0.0,
                });
            }
        }
    }

    fn set_control(&mut self, id: InstanceId, (dx, dy): (f32, f32)) {
        if let Some(player) = self.players.iter_mut().find(|player| player.id == id) {
            player.dx = dx;
            player.dy = dy;
            player.quiet = 0.0;
        }
    }

    /// One fixed step of the simulation. Put your game rules here.
    fn step(&mut self) {
        self.tick = self.tick.wrapping_add(1);
        for player in &mut self.players {
            player.x = (player.x + player.dx * SPEED * STEP).clamp(0.0, (WIDTH - PLAYER) as f32);
            player.y = (player.y + player.dy * SPEED * STEP).clamp(0.0, (HEIGHT - PLAYER) as f32);
        }
    }

    /// The complete shared state. Extend this and `decode_snapshot` together.
    fn snapshot(&self) -> Vec<u8> {
        let mut packet = vec![SNAPSHOT, u8::from(self.settling > 0.0)];
        packet.extend_from_slice(&self.tick.to_le_bytes());
        for player in &self.players {
            packet.extend_from_slice(&player.id);
            packet.extend_from_slice(&player.x.to_le_bytes());
            packet.extend_from_slice(&player.y.to_le_bytes());
        }
        packet
    }

    /// Handle a packet from another member. Packets come from other devices:
    /// check everything in them, and decide whose word counts for what.
    fn receive(&mut self, sender: InstanceId, packet: &[u8]) {
        let Some((&kind, body)) = packet.split_first() else {
            return;
        };
        match kind {
            SNAPSHOT => {
                let Some((settling, tick, players)) = decode_snapshot(body) else {
                    return;
                };
                let adopt = if self.room.is_leader() {
                    // Only a leader that is settling continues from the newer
                    // state a guest sends it. Later the leader alone decides.
                    self.settling > 0.0 && tick > self.tick
                } else if sender == self.room.leader() {
                    // Offer newer state to a settling leader. Otherwise follow it.
                    self.ahead = settling && tick < self.tick;
                    !self.ahead
                } else {
                    false
                };
                if adopt {
                    self.tick = tick;
                    self.players = players;
                }
            }
            CONTROL if self.room.is_leader() => {
                if let Some(control) = decode_control(body) {
                    self.set_control(sender, control);
                }
            }
            _ => {}
        }
    }

    fn paint(&mut self) {
        // A checkerboard, then the players on top.
        for y in (0..HEIGHT).step_by(8) {
            for x in (0..WIDTH).step_by(8) {
                let color = if (x + y) % 16 == 0 { [34, 48, 63, 255] } else { [28, 40, 54, 255] };
                fill(&mut self.pixels, x, y, 8, color);
            }
        }
        for (i, member) in self.room.members().iter().enumerate() {
            if let Some(player) = self.players.iter().find(|player| player.id == member.id) {
                let [r, g, b] = COLORS[i % COLORS.len()];
                fill(&mut self.pixels, player.x as u32, player.y as u32, PLAYER, [r, g, b, 255]);
            }
        }
    }

    fn render(&mut self, context: &mut Context<'_>, view: &mut ViewEncoder<'_>) {
        self.paint();
        let layout = self.layout();
        let members = self.room.members();
        let count = match members.len() {
            0 | 1 => "Solo".to_owned(),
            _ if !self.room.joined() => "Reconnecting".to_owned(),
            count => format!("{count} players"),
        };
        let names: Vec<String> = members
            .iter()
            .enumerate()
            .map(|(i, member)| {
                let name = member.name.clone().unwrap_or_else(|| format!("Player {}", i + 1));
                if member.id == self.room.me() { format!("{name} (you)") } else { name }
            })
            .collect();

        // Every item must lie inside the canvas, so leave out what does not fit.
        // The canvas's clear color paints the background.
        let mut items = Vec::new();
        if layout.scale > 0 {
            items.push(CanvasItem::Pixels(CanvasPixels {
                bounds: CanvasRect {
                    x: layout.x,
                    y: layout.y,
                    width: WIDTH * layout.scale,
                    height: HEIGHT * layout.scale,
                    color: Color(0),
                },
                source_width: WIDTH,
                source_height: HEIGHT,
                rgba: &self.pixels,
            }));
        }
        let rows = std::iter::once(&count).chain(&names).enumerate();
        for (row, text) in rows.take(9) {
            // Start below the titlebar's buttons.
            let y = TITLEBAR + row as u32 * 20;
            if layout.width < 80 || y + 20 > layout.height {
                break;
            }
            // The first row is the player count. Each later row is a member
            // beside a swatch of that player's color.
            let x = if row == 0 { 12 } else { 28 };
            if row > 0 {
                let [r, g, b] = COLORS[(row - 1) % COLORS.len()];
                items.push(CanvasItem::Rect(CanvasRect {
                    x: 12,
                    y: y + 5,
                    width: 10,
                    height: 10,
                    color: Color(u32::from_be_bytes([r, g, b, 255])),
                }));
            }
            items.push(CanvasItem::Text(CanvasText {
                bounds: CanvasRect {
                    x,
                    y,
                    width: layout.width - x - 12,
                    height: 20,
                    color: Color(0xf2e5bdff),
                },
                font_size: 13,
                bold: row == 0,
                text,
            }));
        }
        // Window settings come before the root. A dark window with a transparent
        // titlebar lets the canvas cover the whole window. Matching the window
        // background keeps the edges seamless while the window resizes.
        view.theme(&[ThemeOverride { role: ThemeColor::WindowBackground, color: BACKGROUND }]);
        view.window_style(
            WindowStyle::STANDARD | WindowStyle::TRANSPARENT_TITLEBAR | WindowStyle::THEME_DARK,
        );
        // Ask for raw pointer and keyboard events.
        view.window_input(input::POINTER | input::KEYBOARD);
        let options = CanvasOptions {
            frames: CanvasFrames::Continuous,
            extent: CanvasExtent::Window,
            clear_color: Some(BACKGROUND),
        };
        view.canvas_with_options(CANVAS, layout.width, layout.height, options, &items);
        view.submit(context).expect("submit view");
    }
}

/// Fill a square whose top-left corner is at (x, y), clipped to the framebuffer.
fn fill(pixels: &mut [u8], x: u32, y: u32, size: u32, color: [u8; 4]) {
    for row in y..(y + size).min(HEIGHT) {
        for column in x..(x + size).min(WIDTH) {
            let i = ((row * WIDTH + column) * 4) as usize;
            pixels[i..i + 4].copy_from_slice(&color);
        }
    }
}

fn control_packet(control: (f32, f32)) -> Vec<u8> {
    let mut packet = vec![CONTROL];
    packet.extend_from_slice(&control.0.to_le_bytes());
    packet.extend_from_slice(&control.1.to_le_bytes());
    packet
}

fn decode_snapshot(body: &[u8]) -> Option<(bool, u32, Vec<Player>)> {
    let (&settling, body) = body.split_first()?;
    if settling > 1 {
        return None;
    }
    let mut reader = Reader::new(body).ok()?;
    let tick = reader.u32().ok()?;
    let mut players = Vec::new();
    while !reader.is_empty() {
        let id = reader.id().ok()?;
        let x = number(&mut reader, 0.0, (WIDTH - PLAYER) as f32)?;
        let y = number(&mut reader, 0.0, (HEIGHT - PLAYER) as f32)?;
        players.push(Player { id, x, y, dx: 0.0, dy: 0.0, quiet: 0.0 });
    }
    Some((settling == 1, tick, players))
}

fn decode_control(body: &[u8]) -> Option<(f32, f32)> {
    let mut reader = Reader::new(body).ok()?;
    let control = (number(&mut reader, -1.0, 1.0)?, number(&mut reader, -1.0, 1.0)?);
    reader.is_empty().then_some(control)
}

/// Read a number, rejecting NaN and anything outside the range.
fn number(reader: &mut Reader<'_>, min: f32, max: f32) -> Option<f32> {
    let value = f32::from_bits(reader.u32().ok()?);
    (min..=max).contains(&value).then_some(value)
}
