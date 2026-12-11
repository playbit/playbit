#[cfg(not(target_arch = "wasm32"))]
extern crate playbit;

// A canvas app: a fixed-step simulation drawn into a small pixel framebuffer
// that fills the window at a whole-number scale.
//
// `playbit.toml` lists the host features this code uses in
// `required_host_features`, sorted: `ui.canvas.pixels.v1` for `CanvasPixels`,
// `ui.canvas.viewport.v1` for `viewport_canvas` and `ui.input.v1` for
// `window_input`. Add a feature there when you start using another one.

use playbit_api::abi::input::{self, Input, Key, Pointer};
use playbit_api::abi::syscall::{EventKind, FrameInput};
use playbit_api::context::{Context, Surface};
use playbit_api::ui::{
    CanvasFrames, CanvasItem, CanvasPixels, CanvasRect, CanvasText, Color, ViewEncoder,
};

/// Event target of the canvas. Its pointer and Frame events carry this ID.
const CANVAS: u32 = 1;
/// Framebuffer size in pixels.
const WIDTH: u32 = 160;
const HEIGHT: u32 = 100;
/// The simulation advances in fixed steps, whatever the display's frame rate.
const STEP: f32 = 1.0 / 60.0;
/// Player size in pixels and speed in pixels per second.
const PLAYER: u32 = 8;
const SPEED: f32 = 70.0;

struct App {
    started: bool,
    surface: Surface,
    /// Held keys: left, right, up, down, space.
    keys: [bool; 5],
    /// Where the pointer is held down, in framebuffer pixels.
    pointer: Option<(f32, f32)>,
    /// Display time the simulation has yet to consume, in seconds.
    pending: f32,
    /// Top-left corner of the player, in framebuffer pixels.
    x: f32,
    y: f32,
    /// Tightly packed RGBA8 rows, top to bottom.
    pixels: Vec<u8>,
}

#[allow(unsafe_code)]
#[unsafe(no_mangle)]
pub fn playbit_app() -> playbit_api::App {
    let app = App {
        started: false,
        // A SurfaceChanged event replaces this guess with the actual viewport.
        surface: Surface {
            width: WIDTH * 4,
            height: HEIGHT * 4,
            pixel_scale: 1.0,
            inputs: Surface::KEYBOARD,
        },
        keys: [false; 5],
        pointer: None,
        pending: 0.0,
        x: ((WIDTH - PLAYER) / 2) as f32,
        y: ((HEIGHT - PLAYER) / 2) as f32,
        pixels: vec![0; (WIDTH * HEIGHT * 4) as usize],
    };
    playbit_api::app(app, turn, true)
}

fn turn(app: &mut App, context: &mut Context<'_>, view: &mut ViewEncoder<'_>) {
    let mut redraw = !app.started;
    app.started = true;
    for event in context.raw_events() {
        match event.kind {
            EventKind::SurfaceChanged => {
                if let Ok(surface) = Surface::decode(event.data) {
                    app.surface = surface;
                    if surface.width == 0 || surface.height == 0 {
                        // A hidden window delivers no key or pointer releases.
                        app.keys = [false; 5];
                        app.pointer = None;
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
            // Continuous canvases receive one Frame per display refresh while visible.
            EventKind::Frame if event.target == CANVAS => {
                if let Ok(frame) = FrameInput::decode(event.data) {
                    app.advance(frame.elapsed_us as f32 / 1_000_000.0);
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

/// Where the framebuffer sits in the viewport: centered, at the largest
/// whole-number scale that fits. The scale is zero when the viewport is smaller
/// than the framebuffer.
struct Layout {
    width: u32,
    height: u32,
    scale: u32,
    x: u32,
    y: u32,
}

impl App {
    fn layout(&self) -> Layout {
        // A viewport canvas has 1 to 4096 units per edge. A hidden window reports zero.
        let width = self.surface.width.clamp(1, 4096);
        let height = self.surface.height.clamp(1, 4096);
        let scale = (width / WIDTH).min(height / HEIGHT);
        Layout {
            width,
            height,
            scale,
            x: (width - WIDTH * scale) / 2,
            y: (height - HEIGHT * scale) / 2,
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

    fn advance(&mut self, elapsed: f32) {
        // The host clamps a frame to 100 ms, which bounds this loop.
        self.pending += elapsed;
        while self.pending >= STEP {
            self.pending -= STEP;
            self.step();
        }
    }

    /// One fixed step of the simulation. Put your game rules here.
    fn step(&mut self) {
        let mut dx = f32::from(self.keys[1]) - f32::from(self.keys[0]);
        let mut dy = f32::from(self.keys[3]) - f32::from(self.keys[2]);
        if let Some((x, y)) = self.pointer {
            // Head for the held pointer and settle on it.
            let half = PLAYER as f32 / 2.0;
            dx = (x - self.x - half).clamp(-1.0, 1.0);
            dy = (y - self.y - half).clamp(-1.0, 1.0);
        }
        if self.keys[4] {
            self.x = ((WIDTH - PLAYER) / 2) as f32;
            self.y = ((HEIGHT - PLAYER) / 2) as f32;
        }
        self.x = (self.x + dx * SPEED * STEP).clamp(0.0, (WIDTH - PLAYER) as f32);
        self.y = (self.y + dy * SPEED * STEP).clamp(0.0, (HEIGHT - PLAYER) as f32);
    }

    fn paint(&mut self) {
        // A checkerboard, then the player on top.
        for y in (0..HEIGHT).step_by(8) {
            for x in (0..WIDTH).step_by(8) {
                let color = if (x + y) % 16 == 0 { [34, 48, 63, 255] } else { [28, 40, 54, 255] };
                fill(&mut self.pixels, x, y, 8, color);
            }
        }
        fill(&mut self.pixels, self.x as u32, self.y as u32, PLAYER, [255, 185, 88, 255]);
    }

    fn render(&mut self, context: &mut Context<'_>, view: &mut ViewEncoder<'_>) {
        self.paint();
        let layout = self.layout();
        // Every item must lie inside the canvas, so leave out what does not fit.
        let mut items = vec![CanvasItem::Rect(CanvasRect {
            x: 0,
            y: 0,
            width: layout.width,
            height: layout.height,
            color: Color(0x182230ff),
        })];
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
        if layout.width > 24 && layout.height > 36 {
            items.push(CanvasItem::Text(CanvasText {
                bounds: CanvasRect {
                    x: 12,
                    y: 8,
                    width: layout.width - 24,
                    height: 20,
                    color: Color(0xf2e5bdff),
                },
                font_size: 13,
                bold: false,
                text: "Use the arrow keys or drag to move. Press the Space bar to return to the center.",
            }));
        }
        // Ask for raw pointer and keyboard events. This comes before the root.
        view.window_input(input::POINTER | input::KEYBOARD);
        view.viewport_canvas(CANVAS, layout.width, layout.height, CanvasFrames::Continuous, &items);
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
