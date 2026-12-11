//! Management palettes. Guest themes keep their own roles and defaults.
use crate::ui::desktop::appearance;
use gpui::{App, Hsla, Menu, MenuItem, rgba};
use playbit_api::ui::{Color, Theme, ThemeColor as Role};

gpui::actions!(playbit_appearance, [System, Light, Dark, SolarizedLight, SolarizedDark]);

#[derive(Clone, Copy, Default, PartialEq, Eq)]
#[repr(u8)]
enum Choice {
    Light = 0,
    Dark = 1,
    SolarizedLight = 2,
    SolarizedDark = 3,
    #[default]
    System = 5,
}

impl gpui::Global for Choice {}

impl Choice {
    const PRESETS: [Self; 4] = [Self::Light, Self::Dark, Self::SolarizedLight, Self::SolarizedDark];

    fn from_preference(value: Option<isize>) -> Self {
        match value {
            None => Self::System,
            Some(value) if value == Self::System as isize => Self::System,
            Some(value) => Self::PRESETS
                .into_iter()
                .find(|choice| *choice as isize == value)
                .unwrap_or(Self::Light),
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::System => "System",
            Self::Light => "Light",
            Self::Dark => "Dark",
            Self::SolarizedLight => "Solarized Light",
            Self::SolarizedDark => "Solarized Dark",
        }
    }

    fn dark(self) -> bool {
        matches!(self, Self::Dark | Self::SolarizedDark)
    }

    fn resolve(self, system_dark: bool) -> Self {
        match self {
            Self::System if system_dark => Self::Dark,
            Self::System => Self::Light,
            preset => preset,
        }
    }

    fn palette(self) -> Option<Theme> {
        let index = match self {
            Self::Dark => 0,
            Self::SolarizedLight => 1,
            Self::SolarizedDark => 2,
            Self::Light | Self::System => return None,
        };
        let mut theme = Theme::light();
        for (role, colors) in PALETTES {
            theme.set_color(role, Color(colors[index]));
        }
        Some(theme)
    }
}

// Dark, Solarized Light, Solarized Dark.
const PALETTES: [(Role, [u32; 3]); Role::COUNT] = [
    (Role::WindowBackground, [0x202523ff, 0xfdf6e3ff, 0x002b36ff]),
    (Role::PanelBackground, [0x282f2cff, 0xeee8d5ff, 0x073642ff]),
    (Role::ControlBackground, [0x353e3aff, 0xfff9eaff, 0x124350ff]),
    (Role::ControlPressed, [0x91cfbd29, 0x22777424, 0x7dcbc929]),
    (Role::ControlDisabled, [0xe3eee011, 0x39453612, 0xe1eacb10]),
    (Role::Text, [0xe8f0eaff, 0x253a40ff, 0xe5eee7ff]),
    (Role::TextSecondary, [0xadbfb4ff, 0x526268ff, 0xa5bfbdff]),
    (Role::TextDisabled, [0x7f9087ff, 0x718089ff, 0x779697ff]),
    (Role::Border, [0xa2b9ad65, 0x68735677, 0x88b3ac65]),
    (Role::FocusRing, [0x8ad0baff, 0x1d6c69ff, 0x7bcecaff]),
    (Role::TextSelection, [0x3b5c55ff, 0xc6e0d1ff, 0x285b64ff]),
    (Role::TextSelectionText, [0xe8f0eaff, 0x253a40ff, 0xe5eee7ff]),
    (Role::PrimaryBackground, [0x9ad2c1ff, 0x216866ff, 0x85cec9ff]),
    (Role::PrimaryPressed, [0x78b8a5ff, 0x174d4cff, 0x66b6b2ff]),
    (Role::PrimaryText, [0x162820ff, 0xffffffff, 0x092c32ff]),
    (Role::DestructiveBackground, [0xb73537ff, 0xaf382eff, 0xa53a32ff]),
    (Role::DestructivePressed, [0x922429ff, 0x8b2e26ff, 0x882e28ff]),
    (Role::DestructiveText, [0xffffffff, 0xffffffff, 0xffffffff]),
    (Role::MenuBackground, [0x303934ff, 0xfffaecff, 0x0f3d48ff]),
    (Role::MenuBorder, [0xa2b9ad65, 0x68735677, 0x88b3ac65]),
    (Role::MenuSelection, [0x3a5651ff, 0x635a45ff, 0x245661ff]),
    (Role::MenuSelectionText, [0xe0f2edff, 0xfdf6e3ff, 0xe1f5eeff]),
    (Role::ColumnSelectionInactive, [0x37423cff, 0xe6e2ceff, 0x15414bff]),
    (Role::ColumnSelectionInactiveText, [0xc0d6c8ff, 0x3a514fff, 0xb5d0ccff]),
    (Role::Separator, [0xb0c6b638, 0x565c3f33, 0x99beb83b]),
    (Role::Shadow, [0x00000066, 0x233b3529, 0x00182070]),
];

pub(super) fn install(cx: &mut App) {
    let choice = Choice::from_preference(appearance::appearance_preference());
    cx.set_global(choice);
    apply_palette(choice);
    cx.set_global(appearance::AppearanceObservation::new(cx, system_appearance_changed));
    if choice != Choice::System {
        apply_native_theme(cx);
    }
    cx.on_action(|_: &System, cx| select(Choice::System, cx));
    cx.on_action(|_: &Light, cx| select(Choice::Light, cx));
    cx.on_action(|_: &Dark, cx| select(Choice::Dark, cx));
    cx.on_action(|_: &SolarizedLight, cx| select(Choice::SolarizedLight, cx));
    cx.on_action(|_: &SolarizedDark, cx| select(Choice::SolarizedDark, cx));
}

fn select(choice: Choice, cx: &mut App) {
    cx.defer(move |cx| {
        if selected(cx) == choice {
            return;
        }
        cx.set_global(choice);
        appearance::save_appearance_preference(choice as isize);
        apply_native_theme(cx);
        update_menu(cx);
    });
}

fn apply_native_theme(cx: &App) {
    cx.spawn(async |cx| {
        let Ok(choice) = cx.update(|cx| selected(cx)) else { return };
        let override_dark = (choice != Choice::System).then(|| choice.dark());
        // Release the GPUI app borrow before AppKit calls window observers.
        appearance::set_native_theme(override_dark);
        let _ = cx.update(|cx| {
            apply_palette(choice);
            cx.refresh_windows();
        });
    })
    .detach();
}

fn apply_palette(choice: Choice) {
    let system_dark = choice == Choice::System && appearance::effective_is_dark();
    let preset = choice.resolve(system_dark);
    appearance::set_management_theme(preset.palette(), preset.dark());
}

fn system_appearance_changed(cx: &mut App) {
    if selected(cx) == Choice::System {
        let dark = appearance::effective_is_dark();
        if dark != appearance::management_is_dark() {
            let preset = Choice::System.resolve(dark);
            appearance::set_management_theme(preset.palette(), dark);
            cx.refresh_windows();
        }
    }
}

const MENU_TITLE: &str = "Appearance";

pub(super) fn menu() -> MenuItem {
    MenuItem::submenu(Menu {
        name: MENU_TITLE.into(),
        items: vec![
            MenuItem::action(Choice::System.label(), System),
            MenuItem::separator(),
            MenuItem::action(Choice::Light.label(), Light),
            MenuItem::action(Choice::Dark.label(), Dark),
            MenuItem::action(Choice::SolarizedLight.label(), SolarizedLight),
            MenuItem::action(Choice::SolarizedDark.label(), SolarizedDark),
        ],
    })
}

fn selected(cx: &App) -> Choice {
    cx.try_global::<Choice>().copied().unwrap_or_default()
}

#[allow(unsafe_code, unexpected_cfgs, reason = "AppKit owns the application menu on this thread.")]
pub(super) fn update_menu(cx: &App) {
    use cocoa::foundation::NSString;
    use objc::{class, msg_send, runtime::Object, sel, sel_impl};

    // Work on the installed items so their action registrations and key
    // equivalents remain stable even when someone switches repeatedly.
    let item_named = |menu: *mut Object, name: &str| unsafe {
        let title = NSString::alloc(std::ptr::null_mut()).init_str(name);
        let item: *mut Object = msg_send![menu, itemWithTitle: title];
        let _: () = msg_send![title, release];
        item
    };
    let selected = selected(cx);
    unsafe {
        let app: *mut Object = msg_send![class!(NSApplication), sharedApplication];
        let main: *mut Object = msg_send![app, mainMenu];
        let view: *mut Object = msg_send![item_named(main, "View"), submenu];
        let theme: *mut Object = msg_send![item_named(view, MENU_TITLE), submenu];
        for choice in std::iter::once(Choice::System).chain(Choice::PRESETS) {
            let item = item_named(theme, choice.label());
            let state = isize::from(choice == selected);
            let _: () = msg_send![item, setState: state];
        }
    }
}

static LIGHT: std::sync::LazyLock<Theme> = std::sync::LazyLock::new(|| {
    let mut theme = Theme::light();
    theme.set_color(Role::PanelBackground, Color(0xf6f6f6ff));
    theme.set_color(Role::MenuSelection, Color(0x000000b3));
    theme
});

pub(super) fn theme() -> Theme {
    appearance::management_theme().unwrap_or_else(|| LIGHT.clone())
}

pub(super) fn light_theme() -> &'static Theme {
    &LIGHT
}

pub(super) fn color(role: Role) -> Hsla {
    rgba(appearance::management_color(role).unwrap_or_else(|| LIGHT.color(role)).0).into()
}

pub(super) fn color_or(role: Role, light: impl Into<Hsla>) -> Hsla {
    appearance::management_color(role).map_or_else(|| light.into(), |color| rgba(color.0).into())
}

pub(super) use appearance::has_custom_management_theme as has_custom_palette;

pub(super) fn section_title_color(window_active: bool) -> Hsla {
    color_or(
        if window_active { Role::Text } else { Role::TextSecondary },
        gpui::black().alpha(if window_active { 0.7 } else { 0.5 }),
    )
}

pub(super) fn column_divider_color() -> Hsla {
    color_or(Role::Separator, gpui::black().alpha(0.1))
}

pub(super) fn error_color(light: impl Into<Hsla>) -> Hsla {
    if appearance::management_is_dark() {
        rgba(0xffaaa2ff).into()
    } else {
        color_or(Role::DestructiveBackground, light)
    }
}

pub(super) fn scrim_color(light: impl Into<Hsla>) -> Hsla {
    if has_custom_palette() {
        gpui::black().alpha(if appearance::management_is_dark() { 0.50 } else { 0.24 })
    } else {
        light.into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_system_choice_tracks_macos_appearance() {
        let system = Choice::from_preference(None);
        assert!(system == Choice::System);
        assert!(Choice::from_preference(Some(5)) == system);
        assert!(system.resolve(false) == Choice::Light);
        assert!(system.resolve(true) == Choice::Dark);
        assert!(Choice::Light.palette().is_none());
        for (value, preset) in Choice::PRESETS.into_iter().enumerate() {
            let restored = Choice::from_preference(Some(value as isize));
            assert!(restored == preset);
            assert!(restored.resolve(false) == preset);
            assert!(restored.resolve(true) == preset);
        }
    }

    #[test]
    fn palette_pairs_have_readable_contrast() {
        fn composite(foreground: u32, background: u32) -> u32 {
            let alpha = foreground & 255;
            [24, 16, 8].into_iter().fold(255, |result, shift| {
                let fg = (foreground >> shift) & 255;
                let bg = (background >> shift) & 255;
                let channel = (fg * alpha + bg * (255 - alpha) + 127) / 255;
                result | (channel << shift)
            })
        }

        fn luminance(value: u32) -> f64 {
            let linear = |shift| {
                let channel = f64::from((value >> shift) & 255_u32) / 255.;
                if channel <= 0.04045 {
                    channel / 12.92
                } else {
                    ((channel + 0.055) / 1.055).powf(2.4)
                }
            };
            // The palettes are authored as Display P3.
            0.229 * linear(24) + 0.692 * linear(16) + 0.079 * linear(8)
        }

        for choice in Choice::PRESETS {
            let Some(palette) = choice.palette() else { continue };
            for (text, surface) in [
                (Role::Text, Role::WindowBackground),
                (Role::TextSecondary, Role::WindowBackground),
                (Role::TextSecondary, Role::PanelBackground),
                (Role::Text, Role::ControlBackground),
                (Role::MenuSelectionText, Role::MenuSelection),
                (Role::ColumnSelectionInactiveText, Role::ColumnSelectionInactive),
                (Role::PrimaryText, Role::PrimaryBackground),
                (Role::PrimaryText, Role::PrimaryPressed),
                (Role::DestructiveText, Role::DestructiveBackground),
                (Role::TextSelectionText, Role::TextSelection),
            ] {
                let background =
                    composite(palette.color(surface).0, palette.color(Role::WindowBackground).0);
                let a = luminance(composite(palette.color(text).0, background));
                let b = luminance(background);
                assert!(
                    (a.max(b) + 0.05) / (a.min(b) + 0.05) >= 4.5,
                    "palette {}: {text:?} on {surface:?}",
                    choice as usize
                );
            }
        }
    }
}
