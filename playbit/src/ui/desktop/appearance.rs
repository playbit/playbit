//! Match native window chrome to Playbit’s management theme.
#![allow(
    unsafe_code,
    unexpected_cfgs,
    reason = "AppKit appearance objects are borrowed on its main thread."
)]
use objc::{class, msg_send, runtime::Object, sel, sel_impl};
use playbit_api::ui::Theme;
#[cfg(feature = "desktop")]
use playbit_api::ui::{Color, ThemeColor};
use std::cell::RefCell;
#[cfg(feature = "desktop")]
type AppearanceCallback = (gpui::AsyncApp, fn(&mut gpui::App));
#[link(name = "AppKit", kind = "framework")]
unsafe extern "C" {
    static NSAppearanceNameAqua: *mut Object;
    static NSAppearanceNameDarkAqua: *mut Object;
}

// Management views and shared controls render on this UI thread. Guest runtimes
// run in separate processes and do not install a management palette.
thread_local! {
    static MANAGEMENT: RefCell<Option<ManagementAppearance>> = const { RefCell::new(None) };
}

struct ManagementAppearance {
    // Light retains the original view and control styles.
    palette: Option<Theme>,
    dark: bool,
}

#[cfg(feature = "desktop")]
const PREFERENCE_KEY: &std::ffi::CStr = c"PlaybitAppearance";

#[cfg(feature = "desktop")]
pub(crate) fn appearance_preference() -> Option<isize> {
    unsafe {
        let defaults: *mut Object = msg_send![class!(NSUserDefaults), standardUserDefaults];
        let key: *mut Object =
            msg_send![class!(NSString), stringWithUTF8String: PREFERENCE_KEY.as_ptr()];
        let stored: *mut Object = msg_send![defaults, objectForKey: key];
        if stored.is_null() { None } else { Some(msg_send![defaults, integerForKey: key]) }
    }
}

#[cfg(feature = "desktop")]
pub(crate) fn save_appearance_preference(value: isize) {
    unsafe {
        let defaults: *mut Object = msg_send![class!(NSUserDefaults), standardUserDefaults];
        let key: *mut Object =
            msg_send![class!(NSString), stringWithUTF8String: PREFERENCE_KEY.as_ptr()];
        let _: () = msg_send![defaults, setInteger: value forKey: key];
    }
}

pub(crate) fn management_theme() -> Option<Theme> {
    MANAGEMENT.with(|current| current.borrow().as_ref()?.palette.clone())
}

pub(crate) fn has_custom_management_theme() -> bool {
    MANAGEMENT
        .with(|current| current.borrow().as_ref().is_some_and(|state| state.palette.is_some()))
}

pub(crate) fn uses_management_light_style() -> bool {
    MANAGEMENT
        .with(|current| current.borrow().as_ref().is_some_and(|state| state.palette.is_none()))
}

#[cfg(feature = "desktop")]
pub(crate) fn management_color(role: ThemeColor) -> Option<Color> {
    MANAGEMENT.with(|current| Some(current.borrow().as_ref()?.palette.as_ref()?.color(role)))
}

pub(crate) fn management_is_dark() -> bool {
    MANAGEMENT.with(|current| current.borrow().as_ref().is_some_and(|state| state.dark))
}

#[cfg(all(feature = "local-store", not(test)))]
pub(super) fn has_management_appearance() -> bool {
    MANAGEMENT.with(|current| current.borrow().is_some())
}

#[cfg(feature = "desktop")]
pub(crate) fn set_management_theme(palette: Option<Theme>, dark: bool) {
    MANAGEMENT.with(|current| *current.borrow_mut() = Some(ManagementAppearance { palette, dark }));
}

/// Call without holding the GPUI app borrow. AppKit may notify window observers.
#[cfg(feature = "desktop")]
pub(crate) fn set_native_theme(dark: Option<bool>) {
    unsafe {
        let app: *mut Object = msg_send![class!(NSApplication), sharedApplication];
        let appearance = dark.map_or(std::ptr::null_mut(), named_appearance);
        let _: () = msg_send![app, setAppearance: appearance];
    }
}

#[cfg(feature = "desktop")]
pub(crate) fn effective_is_dark() -> bool {
    unsafe {
        let app: *mut Object = msg_send![class!(NSApplication), sharedApplication];
        let appearance: *mut Object = msg_send![app, effectiveAppearance];
        let names = [NSAppearanceNameAqua, NSAppearanceNameDarkAqua];
        let names: *mut Object =
            msg_send![class!(NSArray), arrayWithObjects: names.as_ptr() count: names.len()];
        let best: *mut Object = msg_send![appearance, bestMatchFromAppearancesWithNames: names];
        let dark: objc::runtime::BOOL = msg_send![NSAppearanceNameDarkAqua, isEqual: best];
        dark == objc::runtime::YES
    }
}

#[cfg(feature = "desktop")]
pub(crate) struct AppearanceObservation {
    app: *mut Object,
    observer: *mut Object,
}

#[cfg(feature = "desktop")]
impl gpui::Global for AppearanceObservation {}

#[cfg(feature = "desktop")]
const OBSERVATION_KEY: &std::ffi::CStr = c"effectiveAppearance";

#[cfg(feature = "desktop")]
impl AppearanceObservation {
    pub(crate) fn new(cx: &gpui::App, changed: fn(&mut gpui::App)) -> Self {
        use objc::{
            declare::ClassDecl,
            runtime::{Class, Sel},
        };
        extern "C" fn observe(
            observer: &Object,
            _: Sel,
            _key: *mut Object,
            _app: *mut Object,
            _change: *mut Object,
            _context: *mut std::ffi::c_void,
        ) {
            // KVO runs on the UI thread. Advance the palette after AppKit has
            // finished its appearance change and GPUI can be borrowed again.
            let (cx, changed) = unsafe {
                &*observer
                    .get_ivar::<*mut std::ffi::c_void>("callback")
                    .cast::<AppearanceCallback>()
            };
            let changed = *changed;
            cx.spawn(async move |cx| {
                let _ = cx.update(changed);
            })
            .detach();
        }

        type Observe = extern "C" fn(
            &Object,
            Sel,
            *mut Object,
            *mut Object,
            *mut Object,
            *mut std::ffi::c_void,
        );
        static OBSERVER: std::sync::LazyLock<&Class> = std::sync::LazyLock::new(|| {
            let mut class = ClassDecl::new("PBEffectiveAppearanceObserver", class!(NSObject))
                .expect("register the Playbit appearance observer once");
            class.add_ivar::<*mut std::ffi::c_void>("callback");
            unsafe {
                class.add_method(
                    sel!(observeValueForKeyPath:ofObject:change:context:),
                    observe as Observe,
                );
            }
            class.register()
        });

        unsafe {
            let app: *mut Object = msg_send![class!(NSApplication), sharedApplication];
            let observer: *mut Object = msg_send![*OBSERVER, new];
            let callback =
                Box::into_raw(Box::new((cx.to_async(), changed))).cast::<std::ffi::c_void>();
            (*observer).set_ivar("callback", callback);
            let key: *mut Object =
                msg_send![class!(NSString), stringWithUTF8String: OBSERVATION_KEY.as_ptr()];
            let _: () = msg_send![app, addObserver: observer forKeyPath: key
                options: 0_usize context: std::ptr::null_mut::<std::ffi::c_void>()];
            Self { app, observer }
        }
    }
}

#[cfg(feature = "desktop")]
impl Drop for AppearanceObservation {
    fn drop(&mut self) {
        unsafe {
            let key: *mut Object =
                msg_send![class!(NSString), stringWithUTF8String: OBSERVATION_KEY.as_ptr()];
            let _: () = msg_send![self.app, removeObserver: self.observer forKeyPath: key];
            let callback = (*self.observer)
                .get_ivar::<*mut std::ffi::c_void>("callback")
                .cast::<AppearanceCallback>();
            drop(Box::from_raw(callback));
            let _: () = msg_send![self.observer, release];
        }
    }
}

#[cfg(all(feature = "local-store", not(test)))]
pub(super) fn native_appearance() -> *mut Object {
    named_appearance(management_is_dark())
}

fn named_appearance(dark: bool) -> *mut Object {
    let name = unsafe { if dark { NSAppearanceNameDarkAqua } else { NSAppearanceNameAqua } };
    // AppKit owns named appearance objects.
    let appearance: *mut Object = unsafe { msg_send![class!(NSAppearance), appearanceNamed: name] };
    assert!(!appearance.is_null(), "AppKit must provide the named appearance");
    appearance
}

/// Use Aqua for this panel. AppKit may reenter GPUI when its appearance changes.
#[cfg(feature = "connected-engine")]
pub(super) fn set_light_panel(window: &gpui::Window) {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    let Ok(handle) = HasWindowHandle::window_handle(window) else { return };
    let RawWindowHandle::AppKit(handle) = handle.as_raw() else { return };
    unsafe {
        let native: *mut Object = msg_send![handle.ns_view.as_ptr() as *mut Object, window];
        let _: () = msg_send![native, performSelector: sel!(setAppearance:)
            withObject: named_appearance(false) afterDelay: 0.0_f64];
    }
}
/// Read on the UI thread when beginning a decorative transition.
pub fn reduce_motion() -> bool {
    unsafe {
        let workspace: *mut Object = msg_send![class!(NSWorkspace), sharedWorkspace];
        let reduce: objc::runtime::BOOL =
            msg_send![workspace, accessibilityDisplayShouldReduceMotion];
        reduce == objc::runtime::YES
    }
}

/// Disable native titlebar buttons while the window's custom dialog owns input.
/// GPUI's inert subtree covers content; AppKit owns these three controls.
pub fn set_content_modal(window: &gpui::Window, active: bool) {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    let Ok(handle) = HasWindowHandle::window_handle(window) else { return };
    let RawWindowHandle::AppKit(handle) = handle.as_raw() else { return };
    unsafe {
        let native: *mut Object = msg_send![handle.ns_view.as_ptr() as *mut Object, window];
        for kind in [0_usize, 1, 2] {
            let button: *mut Object = msg_send![native, standardWindowButton: kind];
            if !button.is_null() {
                let enabled = if active { objc::runtime::NO } else { objc::runtime::YES };
                let _: () = msg_send![button, setEnabled: enabled];
            }
        }
    }
}
