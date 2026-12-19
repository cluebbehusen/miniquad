//! MacOs implementation is basically a mix between
//! sokol_app's objective C code and Makepad's (<https://github.com/makepad/makepad/blob/live/platform/src/platform/apple>)
//! platform implementation
//!
use {
    crate::{
        conf::{self, AppleGfxApi, Conf},
        event::{EventHandler, KeyCode, KeyMods, MouseButton, TouchPhase},
        fs,
        native::{
            apple::{
                apple_util::{self, *},
                frameworks::{self, *},
            },
            NativeDisplayData,
        },
        native_display,
    },
    std::{
        cell::{Cell, RefCell},
        collections::HashMap,
        os::raw::c_void,
        sync::{mpsc, Arc, Mutex},
        time::{Duration, Instant},
    },
};

// iOS 27 / TN3187: windows must be created via `initWithWindowScene:`
// or they stay invisible. Window creation defers to the
// `UISceneWillConnectNotification` observer below; both that and
// `did_finish_launching_with_options` run on the main thread, so
// `thread_local` storage is sound.
thread_local! {
    static PENDING_SCENE_VIEW_AND_CTRL: RefCell<Option<(ObjcId, ObjcId)>> =
        RefCell::new(None);
    /// The view `scene_will_connect` put in a window; nil until then.
    static SCENE_VIEW: Cell<ObjcId> = Cell::new(nil);
    /// The button each live trackpad or mouse click started with; the
    /// event's button mask no longer has it when the click ends.
    static POINTER_BUTTONS: RefCell<HashMap<u64, MouseButton>> = RefCell::new(HashMap::new());
}

struct MainThreadState {
    quit: bool,
    paused: bool,
    /// The app is going inactive: draw one more frame so the handler can
    /// act on `window_minimized_event`, then pause.
    pausing: bool,
    update_requested: bool,
    view: *mut Object,
    keymods: KeyMods,
}

struct IosDisplay {
    view: ObjcId,
    view_ctrl: ObjcId,
    /// Drives every draw, at the pace `apply_pacing` pins.
    display_link: ObjcId,
    /// The target `display_link` calls.
    link_target: ObjcId,
    /// The window scene or screen `display_link` follows, retained; nil
    /// for the link made at launch, before the view has a window.
    link_owner: ObjcId,
    /// Whether window scenes make display links that follow the scene
    /// between displays (iOS and tvOS 27); before that, links come from a
    /// screen and are remade when the scene moves.
    scene_links: bool,
    /// The `targetTimestamp` of the last frame drawn.
    last_target: Option<f64>,
    _textfield_dlg: ObjcId,
    textfield: ObjcId,
    gfx_api: conf::AppleGfxApi,

    event_handler: Option<Box<dyn EventHandler>>,
    _gles2: bool,
    f: Option<Box<dyn 'static + FnOnce() -> Box<dyn EventHandler>>>,
    state: Arc<Mutex<MainThreadState>>,
    /// UIKit-side events; drained at the start of every `drawInMTKView:`.
    messages_rx: mpsc::Receiver<Message>,
    /// User-code requests (`schedule_update` etc.); same drain
    /// cadence as `messages_rx`.
    requests_rx: mpsc::Receiver<crate::native::Request>,
    blocking_event_loop: bool,
    held: Option<HeldKey>,
    frame_interval: u32,
    /// The screen maximum the current pacing was set from; 0 before any.
    max_fps: isize,
}

/// UIKit sends no repeats for raw key presses, so a held key repeats on
/// iPadOS's default Key Repeat schedule; apps can't read the user's.
const KEY_REPEAT_DELAY: Duration = Duration::from_millis(400);
const KEY_REPEAT_INTERVAL: Duration = Duration::from_millis(100);

/// The hardware key repeating while held.
#[derive(Clone, Copy)]
struct HeldKey {
    keycode: KeyCode,
    keymods: KeyMods,
    character: Option<char>,
    next: Instant,
}

/// Whether a held key repeats. Modifiers and locking keys don't, and
/// pressing or releasing one changes what a held key types.
fn repeats(keycode: KeyCode) -> bool {
    !matches!(
        keycode,
        KeyCode::LeftShift
            | KeyCode::RightShift
            | KeyCode::LeftControl
            | KeyCode::RightControl
            | KeyCode::LeftAlt
            | KeyCode::RightAlt
            | KeyCode::LeftSuper
            | KeyCode::RightSuper
            | KeyCode::CapsLock
            | KeyCode::NumLock
            | KeyCode::ScrollLock
    )
}

#[cfg(target_os = "tvos")]
use crate::native::apple::game_controller;

#[cfg(target_os = "tvos")]
thread_local! {
    /// What `gamepad::set_system_receives_presses` last asked for.
    static SYSTEM_RECEIVES_PRESSES: Cell<bool> = const { Cell::new(false) };
}

/// Lets controller presses reach UIKit where the app asked or the system
/// keyboard, which reads only those, is up.
#[cfg(target_os = "tvos")]
fn update_controller_interaction(view_ctrl: ObjcId) {
    let requested = SYSTEM_RECEIVES_PRESSES.with(Cell::get);
    let receives: BOOL = if requested || game_controller::keyboard_up() {
        YES
    } else {
        NO
    };
    unsafe {
        msg_send_![view_ctrl, setControllerUserInteractionEnabled: receives];
    }
}

impl IosDisplay {
    fn show_keyboard(&mut self, show: bool) {
        unsafe {
            if show {
                msg_send_![self.textfield, becomeFirstResponder];
            } else {
                msg_send_![self.textfield, resignFirstResponder];
            }
        }
    }

    #[cfg(target_os = "tvos")]
    fn set_keyboard_text(&mut self, text: &str) {
        unsafe {
            msg_send_![self.textfield, setText: apple_util::str_to_nsstring(text)];
        }
    }

    #[cfg(target_os = "tvos")]
    fn set_system_receives_presses(&mut self, receives: bool) {
        SYSTEM_RECEIVES_PRESSES.with(|requested| requested.set(receives));
        update_controller_interaction(self.view_ctrl);
    }

    fn set_keyboard_type(&mut self, keyboard_type: crate::KeyboardType) {
        // UIKeyboardType values.
        let keyboard_type: isize = match keyboard_type {
            crate::KeyboardType::Default => 0,
            crate::KeyboardType::NumbersAndPunctuation => 2,
        };
        unsafe {
            msg_send_![self.textfield, setKeyboardType: keyboard_type];
            // A keyboard already on screen keeps its layout until reloaded.
            let showing: BOOL = msg_send![self.textfield, isFirstResponder];
            if showing == YES {
                msg_send_![self.textfield, reloadInputViews];
            }
        }
    }

    fn set_frame_interval(&mut self, interval: u32) {
        self.frame_interval = interval;
        self.apply_pacing();
    }

    /// Records the display time the frame `link` is about to draw covers:
    /// from the last drawn frame's target refresh to this one's.
    fn time_frame(&mut self, link: ObjcId) {
        let target: f64 = unsafe { msg_send![link, targetTimestamp] };
        display_guard().display_frame_time =
            crate::native::display_delta(self.last_target, target);
        self.last_target = Some(target);
    }

    /// Follows the screen showing the view, whose maximum changes when the
    /// window moves to another screen or a TV switches modes, and re-paces
    /// on a change.
    fn follow_screen(&mut self) {
        let (scene, screen) = view_scene_and_screen(self.view);
        let relinked = self.follow_with_display_link(scene, screen);
        let max_fps: isize = unsafe { msg_send![screen, maximumFramesPerSecond] };
        if max_fps != self.max_fps {
            self.max_fps = max_fps;
            display_guard().refresh_rate = (max_fps > 0).then_some(max_fps as f64);
        } else if !relinked {
            return;
        }
        self.apply_pacing();
    }

    /// Moves the display link onto the display showing the view, since a
    /// link ticks with the display of the scene or screen that made it.
    /// Returns whether it made a new link.
    fn follow_with_display_link(&mut self, scene: ObjcId, screen: ObjcId) -> bool {
        if scene.is_null() {
            return false;
        }
        let owner = if self.scene_links { scene } else { screen };
        if owner == self.link_owner || !self.replace_display_link(owner) {
            return false;
        }
        self.set_link_owner(owner);
        true
    }

    /// A link made by a screen stops with that screen, so when it
    /// disconnects, tick with the main screen until the scene reports the
    /// screen it moved to.
    fn screen_disconnected(&mut self, screen: ObjcId) {
        if screen != self.link_owner {
            return;
        }
        let main_screen: ObjcId = unsafe { msg_send![class!(UIScreen), mainScreen] };
        if self.replace_display_link(main_screen) {
            self.apply_pacing();
        }
    }

    /// Replaces the display link with one made by `source`, a window scene
    /// or a screen, scheduled like the one it replaces.
    fn replace_display_link(&mut self, source: ObjcId) -> bool {
        unsafe {
            let link: ObjcId = msg_send![source,
                displayLinkWithTarget: self.link_target
                selector: sel!(displayLinkFired:)];
            if link.is_null() {
                return false;
            }
            msg_send_![self.display_link, invalidate];
            let main_run_loop: ObjcId = msg_send![class!(NSRunLoop), mainRunLoop];
            msg_send_![link, addToRunLoop: main_run_loop forMode: NSRunLoopCommonModes];
            self.display_link = link;
        }
        true
    }

    fn set_link_owner(&mut self, owner: ObjcId) {
        unsafe {
            let owner: ObjcId = msg_send![owner, retain];
            if !self.link_owner.is_null() {
                msg_send_![self.link_owner, release];
            }
            self.link_owner = owner;
        }
    }

    fn apply_pacing(&self) {
        if self.max_fps <= 0 {
            return;
        }
        let rate = self.max_fps as f32 / self.frame_interval as f32;
        let range = CAFrameRateRange {
            minimum: rate,
            maximum: rate,
            preferred: rate,
        };
        unsafe {
            msg_send_![self.display_link, setPreferredFrameRateRange: range];
        }
    }

    fn repeat_held_key(&mut self) {
        let Some(held) = self.held.as_mut() else {
            return;
        };
        let now = Instant::now();
        if now < held.next {
            return;
        }
        held.next = now + KEY_REPEAT_INTERVAL;
        let held = *held;
        if let Some(ref mut event_handler) = self.event_handler {
            event_handler.key_down_event(held.keycode, held.keymods, true);
            if let Some(character) = held.character {
                event_handler.char_event(character, held.keymods, true);
            }
        }
    }

    fn init_event_handler(&mut self) {
        let f = self.f.take().unwrap();

        if self.gfx_api == AppleGfxApi::OpenGl {
            crate::native::gl::load_gl_funcs(|proc| {
                let name = std::ffi::CString::new(proc).unwrap();

                unsafe { get_proc_address(name.as_ptr() as _) }
            });
        }

        self.event_handler = Some(f());
    }
}

/// The window scene showing `view`, nil before the view has a window, and
/// that scene's screen, or the main screen before then.
fn view_scene_and_screen(view: ObjcId) -> (ObjcId, ObjcId) {
    unsafe {
        let window: ObjcId = msg_send![view, window];
        let mut scene = nil;
        let mut screen = nil;
        if !window.is_null() {
            scene = msg_send![window, windowScene];
            if !scene.is_null() {
                screen = msg_send![scene, screen];
            }
        }
        if screen.is_null() {
            screen = msg_send![class!(UIScreen), mainScreen];
        }
        (scene, screen)
    }
}

fn get_window_payload(this: &Object) -> &mut IosDisplay {
    unsafe {
        let ptr: *mut c_void = *this.get_ivar("display_ptr");
        &mut *(ptr as *mut IosDisplay)
    }
}

/// Apply a `Message` to the payload's event handler + state. Called
/// inline at the start of each `drawInMTKView:` for every pending
/// message.
fn dispatch_message(payload: &mut IosDisplay, msg: Message) {
    match msg {
        Message::Pause => {
            // Keys released while the app is away send no release.
            payload.held = None;
            let mut state = unpoisoned(&payload.state);
            if state.paused || state.pausing {
                return;
            }
            state.pausing = true;
            drop(state);
            if let Some(ref mut event_handler) = payload.event_handler {
                event_handler.window_minimized_event();
            }
        }
        Message::Resume => {
            let mut state = unpoisoned(&payload.state);
            let away = state.paused || state.pausing;
            state.paused = false;
            state.pausing = false;
            drop(state);
            if away {
                if let Some(ref mut event_handler) = payload.event_handler {
                    event_handler.window_restored_event();
                }
            }
        }
        Message::Destroy => {
            unpoisoned(&payload.state).quit = true;
        }
        Message::Touch {
            phase,
            touch_id,
            x,
            y,
        } => {
            if let Some(ref mut event_handler) = payload.event_handler {
                event_handler.touch_event(phase, touch_id, x, y);
            }
        }
        Message::Character { character } => {
            if let Some(character) = char::from_u32(character) {
                if let Some(ref mut event_handler) = payload.event_handler {
                    event_handler.char_event(character, Default::default(), false);
                }
            }
        }
        Message::KeyDown { keycode } => {
            let keymods = {
                let mut state = unpoisoned(&payload.state);
                match keycode {
                    KeyCode::LeftShift | KeyCode::RightShift => state.keymods.shift = true,
                    KeyCode::LeftControl | KeyCode::RightControl => state.keymods.ctrl = true,
                    KeyCode::LeftAlt | KeyCode::RightAlt => state.keymods.alt = true,
                    KeyCode::LeftSuper | KeyCode::RightSuper => state.keymods.logo = true,
                    _ => {}
                }
                state.keymods
            };
            if let Some(ref mut event_handler) = payload.event_handler {
                event_handler.key_down_event(keycode, keymods, false);
            }
        }
        Message::KeyUp { keycode } => {
            let keymods = {
                let mut state = unpoisoned(&payload.state);
                match keycode {
                    KeyCode::LeftShift | KeyCode::RightShift => state.keymods.shift = false,
                    KeyCode::LeftControl | KeyCode::RightControl => state.keymods.ctrl = false,
                    KeyCode::LeftAlt | KeyCode::RightAlt => state.keymods.alt = false,
                    KeyCode::LeftSuper | KeyCode::RightSuper => state.keymods.logo = false,
                    _ => {}
                }
                state.keymods
            };
            if let Some(ref mut event_handler) = payload.event_handler {
                event_handler.key_up_event(keycode, keymods);
            }
        }
        Message::Resize { width, height } => {
            if let Some(ref mut event_handler) = payload.event_handler {
                event_handler.resize_event(width as _, height as _);
            }
        }
        Message::MouseMotion { x, y } => {
            if let Some(ref mut event_handler) = payload.event_handler {
                event_handler.mouse_motion_event(x, y);
            }
        }
        Message::MouseButtonDown { button, x, y } => {
            if let Some(ref mut event_handler) = payload.event_handler {
                event_handler.mouse_button_down_event(button, x, y);
            }
        }
        Message::MouseButtonUp { button, x, y } => {
            if let Some(ref mut event_handler) = payload.event_handler {
                event_handler.mouse_button_up_event(button, x, y);
            }
        }
        Message::MouseWheel { x, y } => {
            if let Some(ref mut event_handler) = payload.event_handler {
                event_handler.mouse_wheel_event(x, y);
            }
        }
        Message::HardwareKey {
            keycode,
            keymods,
            pressed,
            character,
        } => {
            // UIKit's flags stay set while the other key of a modifier pair
            // is held, which the soft keyboard's toggling above can't know.
            unpoisoned(&payload.state).keymods = keymods;
            let character = character.and_then(char::from_u32);
            if !repeats(keycode) {
                payload.held = None;
            } else if pressed {
                payload.held = Some(HeldKey {
                    keycode,
                    keymods,
                    character,
                    next: Instant::now() + KEY_REPEAT_DELAY,
                });
            } else if payload.held.is_some_and(|held| held.keycode == keycode) {
                payload.held = None;
            }
            if let Some(ref mut event_handler) = payload.event_handler {
                if pressed {
                    event_handler.key_down_event(keycode, keymods, false);
                    if let Some(character) = character {
                        event_handler.char_event(character, keymods, false);
                    }
                } else {
                    event_handler.key_up_event(keycode, keymods);
                }
            }
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum Message {
    Resize {
        width: i32,
        height: i32,
    },
    Touch {
        phase: TouchPhase,
        touch_id: u64,
        x: f32,
        y: f32,
    },
    MouseMotion {
        x: f32,
        y: f32,
    },
    MouseButtonDown {
        button: MouseButton,
        x: f32,
        y: f32,
    },
    MouseButtonUp {
        button: MouseButton,
        x: f32,
        y: f32,
    },
    MouseWheel {
        x: f32,
        y: f32,
    },
    Character {
        character: u32,
    },
    KeyDown {
        keycode: KeyCode,
    },
    KeyUp {
        keycode: KeyCode,
    },
    /// `keymods` comes from the press's modifier flags, which stay
    /// correct when a modifier changed while presses went elsewhere.
    HardwareKey {
        keycode: KeyCode,
        keymods: KeyMods,
        pressed: bool,
        /// What a press types, if anything.
        character: Option<u32>,
    },
    Pause,
    Resume,
    Destroy,
}
unsafe impl Send for Message {}

thread_local! {
    static MESSAGES_TX: RefCell<Option<mpsc::Sender<Message>>> = const { RefCell::new(None) };
}

impl MainThreadState {
    fn process_request(&mut self, request: crate::native::Request) {
        use crate::native::Request::*;

        match request {
            ScheduleUpdate => {
                self.update_requested = true;
            }
            SetImePosition { .. } => {
                // IME position control not applicable on iOS
            }
            SetImeEnabled(..) => {
                // IME enable/disable not applicable on iOS
            }
            _ => {}
        }
    }
}

const UI_TOUCH_TYPE_INDIRECT_POINTER: isize = 3;
const UI_EVENT_BUTTON_MASK_PRIMARY: isize = 1 << 0;
const UI_EVENT_BUTTON_MASK_SECONDARY: isize = 1 << 1;
const UI_EVENT_BUTTON_MASK_BUTTON_3: isize = 1 << 2;

const UI_KEY_MODIFIER_SHIFT: usize = 1 << 17;
const UI_KEY_MODIFIER_CONTROL: usize = 1 << 18;
const UI_KEY_MODIFIER_ALTERNATE: usize = 1 << 19;
const UI_KEY_MODIFIER_COMMAND: usize = 1 << 20;

fn keymods_from_modifier_flags(flags: usize) -> KeyMods {
    KeyMods {
        shift: flags & UI_KEY_MODIFIER_SHIFT != 0,
        ctrl: flags & UI_KEY_MODIFIER_CONTROL != 0,
        alt: flags & UI_KEY_MODIFIER_ALTERNATE != 0,
        logo: flags & UI_KEY_MODIFIER_COMMAND != 0,
    }
}

/// Maps a `UIKey.keyCode`, a USB HID keyboard usage, to a `KeyCode`.
/// Usages name physical key positions, so like the macOS backend's
/// virtual key codes they ignore the keyboard layout.
fn keycode_from_hid_usage(usage: isize) -> Option<KeyCode> {
    Some(match usage {
        0x04 => KeyCode::A,
        0x05 => KeyCode::B,
        0x06 => KeyCode::C,
        0x07 => KeyCode::D,
        0x08 => KeyCode::E,
        0x09 => KeyCode::F,
        0x0a => KeyCode::G,
        0x0b => KeyCode::H,
        0x0c => KeyCode::I,
        0x0d => KeyCode::J,
        0x0e => KeyCode::K,
        0x0f => KeyCode::L,
        0x10 => KeyCode::M,
        0x11 => KeyCode::N,
        0x12 => KeyCode::O,
        0x13 => KeyCode::P,
        0x14 => KeyCode::Q,
        0x15 => KeyCode::R,
        0x16 => KeyCode::S,
        0x17 => KeyCode::T,
        0x18 => KeyCode::U,
        0x19 => KeyCode::V,
        0x1a => KeyCode::W,
        0x1b => KeyCode::X,
        0x1c => KeyCode::Y,
        0x1d => KeyCode::Z,
        0x1e => KeyCode::Key1,
        0x1f => KeyCode::Key2,
        0x20 => KeyCode::Key3,
        0x21 => KeyCode::Key4,
        0x22 => KeyCode::Key5,
        0x23 => KeyCode::Key6,
        0x24 => KeyCode::Key7,
        0x25 => KeyCode::Key8,
        0x26 => KeyCode::Key9,
        0x27 => KeyCode::Key0,
        0x28 => KeyCode::Enter,
        0x29 => KeyCode::Escape,
        0x2a => KeyCode::Backspace,
        0x2b => KeyCode::Tab,
        0x2c => KeyCode::Space,
        0x2d => KeyCode::Minus,
        0x2e => KeyCode::Equal,
        0x2f => KeyCode::LeftBracket,
        0x30 => KeyCode::RightBracket,
        0x31 => KeyCode::Backslash,
        0x32 => KeyCode::World1,
        0x33 => KeyCode::Semicolon,
        0x34 => KeyCode::Apostrophe,
        0x35 => KeyCode::GraveAccent,
        0x36 => KeyCode::Comma,
        0x37 => KeyCode::Period,
        0x38 => KeyCode::Slash,
        0x39 => KeyCode::CapsLock,
        0x3a => KeyCode::F1,
        0x3b => KeyCode::F2,
        0x3c => KeyCode::F3,
        0x3d => KeyCode::F4,
        0x3e => KeyCode::F5,
        0x3f => KeyCode::F6,
        0x40 => KeyCode::F7,
        0x41 => KeyCode::F8,
        0x42 => KeyCode::F9,
        0x43 => KeyCode::F10,
        0x44 => KeyCode::F11,
        0x45 => KeyCode::F12,
        0x46 => KeyCode::PrintScreen,
        0x47 => KeyCode::ScrollLock,
        0x48 => KeyCode::Pause,
        0x49 => KeyCode::Insert,
        0x4a => KeyCode::Home,
        0x4b => KeyCode::PageUp,
        0x4c => KeyCode::Delete,
        0x4d => KeyCode::End,
        0x4e => KeyCode::PageDown,
        0x4f => KeyCode::Right,
        0x50 => KeyCode::Left,
        0x51 => KeyCode::Down,
        0x52 => KeyCode::Up,
        0x53 => KeyCode::NumLock,
        0x54 => KeyCode::KpDivide,
        0x55 => KeyCode::KpMultiply,
        0x56 => KeyCode::KpSubtract,
        0x57 => KeyCode::KpAdd,
        0x58 => KeyCode::KpEnter,
        0x59 => KeyCode::Kp1,
        0x5a => KeyCode::Kp2,
        0x5b => KeyCode::Kp3,
        0x5c => KeyCode::Kp4,
        0x5d => KeyCode::Kp5,
        0x5e => KeyCode::Kp6,
        0x5f => KeyCode::Kp7,
        0x60 => KeyCode::Kp8,
        0x61 => KeyCode::Kp9,
        0x62 => KeyCode::Kp0,
        0x63 => KeyCode::KpDecimal,
        0x64 => KeyCode::World2,
        0x65 => KeyCode::Menu,
        0x67 => KeyCode::KpEqual,
        0x68 => KeyCode::F13,
        0x69 => KeyCode::F14,
        0x6a => KeyCode::F15,
        0x6b => KeyCode::F16,
        0x6c => KeyCode::F17,
        0x6d => KeyCode::F18,
        0x6e => KeyCode::F19,
        0x6f => KeyCode::F20,
        0x70 => KeyCode::F21,
        0x71 => KeyCode::F22,
        0x72 => KeyCode::F23,
        0x73 => KeyCode::F24,
        0xe0 => KeyCode::LeftControl,
        0xe1 => KeyCode::LeftShift,
        0xe2 => KeyCode::LeftAlt,
        0xe3 => KeyCode::LeftSuper,
        0xe4 => KeyCode::RightControl,
        0xe5 => KeyCode::RightShift,
        0xe6 => KeyCode::RightAlt,
        0xe7 => KeyCode::RightSuper,
        _ => return None,
    })
}

/// Converts a point in `view`'s coordinates to the pixels that touch
/// and mouse events report.
unsafe fn view_point_to_pixels(view: &Object, point: NSPoint) -> (f32, f32) {
    let scale: f64 = if display_guard().high_dpi {
        let main_screen: ObjcId = msg_send![class!(UIScreen), mainScreen];
        msg_send![main_screen, scale]
    } else {
        msg_send![view, contentScaleFactor]
    };
    ((point.x * scale) as f32, (point.y * scale) as f32)
}

const UI_GESTURE_RECOGNIZER_STATE_BEGAN: isize = 1;
const UI_GESTURE_RECOGNIZER_STATE_CHANGED: isize = 2;
const UI_SCROLL_TYPE_MASK_ALL: isize = 0b11;

/// iPadOS reports pointer hover and scrolling only to gesture
/// recognizers. `UIHoverGestureRecognizer` doesn't exist on tvOS.
#[cfg(target_os = "ios")]
unsafe fn add_pointer_gesture_recognizers(view: ObjcId) {
    let hover: ObjcId = msg_send![class!(UIHoverGestureRecognizer), alloc];
    let hover: ObjcId = msg_send![hover, initWithTarget: view action: sel!(handlePointerHover:)];
    msg_send_![view, addGestureRecognizer: hover];

    // Pan recognizers took scroll input in iOS 13.4.
    let can_scroll: BOOL = msg_send![
        class!(UIPanGestureRecognizer),
        instancesRespondToSelector: sel!(setAllowedScrollTypesMask:)
    ];
    if can_scroll == NO {
        return;
    }

    // With no allowed touch types the pan recognizer sees only scroll
    // events, so finger drags still reach the view as touches.
    let scroll: ObjcId = msg_send![class!(UIPanGestureRecognizer), alloc];
    let scroll: ObjcId = msg_send![scroll, initWithTarget: view action: sel!(handleScroll:)];
    let no_touch_types: ObjcId = msg_send![class!(NSArray), array];
    msg_send_![scroll, setAllowedTouchTypes: no_touch_types];
    msg_send_![scroll, setAllowedScrollTypesMask: UI_SCROLL_TYPE_MASK_ALL];
    msg_send_![view, addGestureRecognizer: scroll];
}

/// Hands `message` to the frame loop. Called from Objective-C, where a panic
/// aborts the app, so a message with nowhere to go is dropped: the loop reads
/// the drawable's size again on its next frame anyway.
fn send_message(message: Message) {
    MESSAGES_TX.with(|tx| {
        if let Some(tx) = tx.borrow_mut().as_mut() {
            let _ = tx.send(message);
        }
    })
}

/// The display state, even after a panic on another thread left its lock
/// poisoned; see [`unpoisoned`].
fn display_guard() -> std::sync::MutexGuard<'static, crate::native::NativeDisplayData> {
    unpoisoned(native_display())
}

/// Locks `mutex` even after a panic on another thread poisoned it. The
/// callbacks here run under Objective-C, where unwrapping that error would
/// abort the app over plain values that are still usable.
fn unpoisoned<T>(mutex: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

pub fn define_glk_or_mtk_view(superclass: &Class) -> *const Class {
    let mut decl = ClassDecl::new("QuadView", superclass).unwrap();

    // `touches` holds only the touches this callback is about; the
    // event's `allTouches` would also report every other live finger
    // with this phase.
    fn on_touch(this: &Object, touches: ObjcId, event: ObjcId, phase: TouchPhase) {
        // tvOS has no touchscreen. Its touches are the remote's surface, which
        // `gamepad` reports, so passing them on would act on one swipe twice.
        if cfg!(target_os = "tvos") {
            return;
        }
        unsafe {
            let size: u64 = msg_send![touches, count];
            let enumerator: ObjcId = msg_send![touches, objectEnumerator];

            for _ in 0..size {
                let ios_touch: ObjcId = msg_send![enumerator, nextObject];
                // Use the UITouch pointer as a stable ID instead of loop index
                let touch_id = ios_touch as u64;
                let ios_pos: NSPoint = msg_send![ios_touch, locationInView: this];
                let (x, y) = view_point_to_pixels(this, ios_pos);

                let touch_type: isize = msg_send![ios_touch, type];
                if touch_type == UI_TOUCH_TYPE_INDIRECT_POINTER {
                    on_pointer_touch(touch_id, event, phase, x, y);
                } else {
                    send_message(Message::Touch {
                        phase,
                        touch_id,
                        x,
                        y,
                    });
                }
            }
        }
    }

    // With `UIApplicationSupportsIndirectInputEvents`, a trackpad or mouse
    // click arrives as one touch lasting from button press to release.
    unsafe fn on_pointer_touch(touch_id: u64, event: ObjcId, phase: TouchPhase, x: f32, y: f32) {
        match phase {
            TouchPhase::Started => {
                let mask: isize = msg_send![event, buttonMask];
                let button = if mask & UI_EVENT_BUTTON_MASK_SECONDARY != 0 {
                    MouseButton::Right
                } else if mask & UI_EVENT_BUTTON_MASK_BUTTON_3 != 0 {
                    MouseButton::Middle
                } else if mask & UI_EVENT_BUTTON_MASK_PRIMARY != 0 {
                    MouseButton::Left
                } else {
                    MouseButton::Unknown
                };
                POINTER_BUTTONS.with(|buttons| buttons.borrow_mut().insert(touch_id, button));
                send_message(Message::MouseButtonDown { button, x, y });
            }
            TouchPhase::Moved => send_message(Message::MouseMotion { x, y }),
            TouchPhase::Ended | TouchPhase::Cancelled => {
                let button = POINTER_BUTTONS.with(|buttons| buttons.borrow_mut().remove(&touch_id));
                if let Some(button) = button {
                    send_message(Message::MouseButtonUp { button, x, y });
                }
            }
        }
    }

    extern "C" fn touches_began(this: &Object, _: Sel, touches: ObjcId, event: ObjcId) {
        on_touch(this, touches, event, TouchPhase::Started);
    }

    extern "C" fn touches_moved(this: &Object, _: Sel, touches: ObjcId, event: ObjcId) {
        on_touch(this, touches, event, TouchPhase::Moved);
    }

    extern "C" fn touches_ended(this: &Object, _: Sel, touches: ObjcId, event: ObjcId) {
        on_touch(this, touches, event, TouchPhase::Ended);
    }

    extern "C" fn touches_cancelled(this: &Object, _: Sel, touches: ObjcId, event: ObjcId) {
        on_touch(this, touches, event, TouchPhase::Cancelled);
    }

    // Pointer movement with no button held.
    extern "C" fn handle_pointer_hover(this: &Object, _: Sel, recognizer: ObjcId) {
        unsafe {
            let state: isize = msg_send![recognizer, state];
            if state != UI_GESTURE_RECOGNIZER_STATE_BEGAN
                && state != UI_GESTURE_RECOGNIZER_STATE_CHANGED
            {
                return;
            }
            let location: NSPoint = msg_send![recognizer, locationInView: this];
            let (x, y) = view_point_to_pixels(this, location);
            send_message(Message::MouseMotion { x, y });
        }
    }

    // Trackpad and mouse wheel scrolling, reported in points like the
    // macOS backend's precise scrolling deltas.
    extern "C" fn handle_scroll(this: &Object, _: Sel, recognizer: ObjcId) {
        unsafe {
            // The translation accumulates over the gesture; resetting it
            // turns each callback's value into a delta.
            let translation: NSPoint = msg_send![recognizer, translationInView: this];
            let zero = NSPoint { x: 0.0, y: 0.0 };
            let () = msg_send![recognizer, setTranslation: zero inView: this];
            if translation.x != 0.0 || translation.y != 0.0 {
                // A scroll can arrive before any hover has reported where
                // the pointer is, so report its location first.
                let location: NSPoint = msg_send![recognizer, locationInView: this];
                let (x, y) = view_point_to_pixels(this, location);
                send_message(Message::MouseMotion { x, y });
                send_message(Message::MouseWheel {
                    x: translation.x as f32,
                    y: translation.y as f32,
                });
            }
        }
    }

    // The character a key press types. UIKit types no hardware presses
    // into the hidden text field, so a press carries its own character,
    // as the macOS backend's key events do. Command and Control presses
    // are shortcuts. Arrow, function, and other special keys spell their
    // characters as names or private-use code points, so only one
    // printable character passes.
    unsafe fn typed_character(key: ObjcId, flags: usize) -> Option<u32> {
        if flags & (UI_KEY_MODIFIER_COMMAND | UI_KEY_MODIFIER_CONTROL) != 0 {
            return None;
        }
        let characters: ObjcId = msg_send![key, characters];
        if characters.is_null() {
            return None;
        }
        let len: u64 = msg_send![characters, length];
        if len != 1 {
            return None;
        }
        let c: u16 = msg_send![characters, characterAtIndex: 0u64];
        if c >= 32 && c != 127 && !(0xD800..=0xF8FF).contains(&c) {
            Some(u32::from(c))
        } else {
            None
        }
    }

    // Sends a key event for each keyboard press and returns the presses
    // left for `super`, such as Apple TV remote buttons, whose default
    // handling includes leaving the app.
    unsafe fn on_presses(presses: ObjcId, pressed: bool) -> ObjcId {
        let unhandled: ObjcId = msg_send![class!(NSMutableSet), set];
        let enumerator: ObjcId = msg_send![presses, objectEnumerator];
        loop {
            let press: ObjcId = msg_send![enumerator, nextObject];
            if press.is_null() {
                break;
            }
            // `UIPress.key` arrived in iOS and tvOS 13.4.
            let has_key: BOOL = msg_send![press, respondsToSelector: sel!(key)];
            let key: ObjcId = if has_key == NO {
                nil
            } else {
                msg_send![press, key]
            };
            let keycode = if key.is_null() {
                None
            } else {
                let usage: isize = msg_send![key, keyCode];
                keycode_from_hid_usage(usage)
            };
            let Some(keycode) = keycode else {
                let () = msg_send![unhandled, addObject: press];
                continue;
            };
            let flags: usize = msg_send![key, modifierFlags];
            let character = if pressed {
                typed_character(key, flags)
            } else {
                None
            };
            send_message(Message::HardwareKey {
                keycode,
                keymods: keymods_from_modifier_flags(flags),
                pressed,
                character,
            });
        }
        unhandled
    }

    extern "C" fn presses_began(this: &Object, _: Sel, presses: ObjcId, event: ObjcId) {
        unsafe {
            let unhandled = on_presses(presses, true);
            let count: u64 = msg_send![unhandled, count];
            if count > 0 {
                let superclass = apple_util::superclass(this);
                let () =
                    msg_send![super(this, superclass), pressesBegan: unhandled withEvent: event];
            }
        }
    }

    extern "C" fn presses_ended(this: &Object, _: Sel, presses: ObjcId, event: ObjcId) {
        unsafe {
            let unhandled = on_presses(presses, false);
            let count: u64 = msg_send![unhandled, count];
            if count > 0 {
                let superclass = apple_util::superclass(this);
                let () =
                    msg_send![super(this, superclass), pressesEnded: unhandled withEvent: event];
            }
        }
    }

    extern "C" fn presses_cancelled(this: &Object, _: Sel, presses: ObjcId, event: ObjcId) {
        unsafe {
            let unhandled = on_presses(presses, false);
            let count: u64 = msg_send![unhandled, count];
            if count > 0 {
                let superclass = apple_util::superclass(this);
                let () = msg_send![super(this, superclass), pressesCancelled: unhandled withEvent: event];
            }
        }
    }

    unsafe {
        decl.add_method(sel!(isOpaque), yes as extern "C" fn(&Object, Sel) -> BOOL);
        decl.add_method(
            sel!(touchesBegan: withEvent:),
            touches_began as extern "C" fn(&Object, Sel, ObjcId, ObjcId),
        );
        decl.add_method(
            sel!(touchesMoved: withEvent:),
            touches_moved as extern "C" fn(&Object, Sel, ObjcId, ObjcId),
        );
        decl.add_method(
            sel!(touchesEnded: withEvent:),
            touches_ended as extern "C" fn(&Object, Sel, ObjcId, ObjcId),
        );
        decl.add_method(
            sel!(touchesCancelled: withEvent:),
            touches_cancelled as extern "C" fn(&Object, Sel, ObjcId, ObjcId),
        );
        decl.add_method(
            sel!(handlePointerHover:),
            handle_pointer_hover as extern "C" fn(&Object, Sel, ObjcId),
        );
        decl.add_method(
            sel!(handleScroll:),
            handle_scroll as extern "C" fn(&Object, Sel, ObjcId),
        );
        // Presses go to the first responder.
        decl.add_method(
            sel!(canBecomeFirstResponder),
            yes as extern "C" fn(&Object, Sel) -> BOOL,
        );
        decl.add_method(
            sel!(pressesBegan: withEvent:),
            presses_began as extern "C" fn(&Object, Sel, ObjcId, ObjcId),
        );
        decl.add_method(
            sel!(pressesEnded: withEvent:),
            presses_ended as extern "C" fn(&Object, Sel, ObjcId, ObjcId),
        );
        decl.add_method(
            sel!(pressesCancelled: withEvent:),
            presses_cancelled as extern "C" fn(&Object, Sel, ObjcId, ObjcId),
        );
    }

    decl.add_ivar::<*mut c_void>("display_ptr");
    decl.register()
}

unsafe fn get_proc_address(name: *const u8) -> Option<unsafe extern "C" fn()> {
    mod libc {
        use std::ffi::{c_char, c_int, c_void};

        pub const RTLD_LAZY: c_int = 1;
        extern "C" {
            pub fn dlopen(filename: *const c_char, flag: c_int) -> *mut c_void;
            pub fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
        }
    }
    static mut OPENGL: *mut std::ffi::c_void = std::ptr::null_mut();

    if OPENGL.is_null() {
        OPENGL = libc::dlopen(
            b"/System/Library/Frameworks/OpenGLES.framework/OpenGLES\0".as_ptr() as _,
            libc::RTLD_LAZY,
        );
    }

    assert!(!OPENGL.is_null());

    let symbol = libc::dlsym(OPENGL, name as _);
    if symbol.is_null() {
        return None;
    }
    Some(unsafe { std::mem::transmute_copy(&symbol) })
}

/// Drain requests + UIKit-side messages and dispatch them inline, then
/// report whether this refresh should draw: not while paused and, in
/// `blocking_event_loop` mode, not until an update is pending. The
/// display link keeps ticking cheaply either way.
fn process_events(payload: &mut IosDisplay) -> bool {
    while let Ok(request) = payload.requests_rx.try_recv() {
        match request {
            crate::native::Request::ShowKeyboard(show) => payload.show_keyboard(show),
            crate::native::Request::SetFrameInterval(interval) => {
                payload.set_frame_interval(interval)
            }
            crate::native::Request::SetKeyboardType(keyboard_type) => {
                payload.set_keyboard_type(keyboard_type)
            }
            #[cfg(target_os = "tvos")]
            crate::native::Request::SetSystemReceivesPresses(receives) => {
                payload.set_system_receives_presses(receives)
            }
            #[cfg(target_os = "tvos")]
            crate::native::Request::SetKeyboardText(text) => payload.set_keyboard_text(&text),
            request => unpoisoned(&payload.state).process_request(request),
        }
    }
    while let Ok(msg) = payload.messages_rx.try_recv() {
        dispatch_message(payload, msg);
    }
    payload.repeat_held_key();

    let state = unpoisoned(&payload.state);
    !state.paused && (state.pausing || !payload.blocking_event_loop || state.update_requested)
}

fn draw_frame(payload: &mut IosDisplay) {
    // Measure the view, not the device screen — iOS-on-Mac
    // windowed mode has view < UIScreen.
    let view_bounds: NSRect = unsafe { msg_send![payload.view, bounds] };
    let content_scale_factor: f64 = unsafe { msg_send![payload.view, contentScaleFactor] };
    let screen_width = (view_bounds.size.width * content_scale_factor) as i32;
    let screen_height = (view_bounds.size.height * content_scale_factor) as i32;
    let dpi_scale = content_scale_factor as f32;

    let needs_update = {
        let d = display_guard();
        d.screen_width != screen_width
            || d.screen_height != screen_height
            || d.dpi_scale != dpi_scale
    };
    if needs_update {
        {
            let mut d = display_guard();
            d.screen_width = screen_width;
            d.screen_height = screen_height;
            d.dpi_scale = dpi_scale;
        }
        send_message(Message::Resize {
            width: screen_width,
            height: screen_height,
        });
    }

    if let Some(ref mut event_handler) = payload.event_handler {
        event_handler.update();
        event_handler.draw();
        let mut s = unpoisoned(&payload.state);
        s.update_requested = false;
    }
    let mut s = unpoisoned(&payload.state);
    if s.pausing {
        s.pausing = false;
        s.paused = true;
    }
}

pub fn define_glk_or_mtk_view_dlg(superclass: &Class) -> *const Class {
    let mut decl = ClassDecl::new("QuadViewDlg", superclass).unwrap();

    // Runs only from `display_link_fired:`'s `draw`, which has already
    // followed the screen and decided to draw.
    extern "C" fn draw_in_mtk_view(this: &Object, _: Sel, _: ObjcId) {
        let payload = get_window_payload(this);
        if payload.event_handler.is_none() {
            payload.init_event_handler();
        }
        draw_frame(payload);
    }

    // Both views draw from this `CADisplayLink`, made by the display
    // showing the window and pinned to the frame rate's pace; MTKView's own
    // timer is paused. Deciding before `display` or `draw` keeps a skipped
    // refresh from presenting an undrawn frame.
    extern "C" fn display_link_fired(this: &Object, _: Sel, link: ObjcId) {
        let payload = get_window_payload(this);
        // Wait until the scene puts the view in a window.
        let window: ObjcId = unsafe { msg_send![payload.view, window] };
        if window.is_null() {
            return;
        }
        payload.follow_screen();
        match payload.gfx_api {
            AppleGfxApi::OpenGl => {
                if payload.event_handler.is_none() || process_events(payload) {
                    payload.time_frame(link);
                    unsafe { msg_send_![payload.view, display] };
                }
            }
            AppleGfxApi::Metal => {
                if payload.event_handler.is_none() {
                    payload.init_event_handler();
                }
                if process_events(payload) {
                    payload.time_frame(link);
                    unsafe { msg_send_![payload.view, draw] };
                }
            }
        }
    }

    // `display_link_fired:` has already decided to draw, except for the
    // first frame: the event handler must be created here, because GLKView
    // binds its framebuffer only inside `display` and the GL backend
    // records the bound framebuffer as its default.
    extern "C" fn glk_view_draw_in_rect(this: &Object, _: Sel, _: ObjcId, _: ObjcId) {
        let payload = get_window_payload(this);
        if payload.event_handler.is_none() {
            payload.init_event_handler();
            if !process_events(payload) {
                return;
            }
        }
        draw_frame(payload);
    }

    // `MTKViewDelegate` requires this alongside `drawInMTKView:`;
    // missing it crashes `_resizeDrawable` with
    // `NSInvalidArgumentException`. Sync `native_display` here so
    // the next frame's `setScissorRect` (and anything else reading
    // `screen_size`) matches the new drawable — `draw_in_rect`'s
    // `UIScreen.bounds` poll is the fallback but lags drawableSize
    // during rotation animations.
    extern "C" fn drawable_size_will_change(_: &Object, _: Sel, _: ObjcId, size: NSSize) {
        let width = size.width as i32;
        let height = size.height as i32;
        let changed = {
            let mut display = display_guard();
            let changed =
                display.screen_width != width || display.screen_height != height;
            if changed {
                display.screen_width = width;
                display.screen_height = height;
            }
            changed
        };
        if changed {
            send_message(Message::Resize { width, height });
        }
    }

    unsafe {
        decl.add_method(
            sel!(glkView: drawInRect:),
            glk_view_draw_in_rect as extern "C" fn(&Object, Sel, ObjcId, ObjcId),
        );

        decl.add_method(
            sel!(displayLinkFired:),
            display_link_fired as extern "C" fn(&Object, Sel, ObjcId),
        );

        decl.add_method(
            sel!(drawInMTKView:),
            draw_in_mtk_view as extern "C" fn(&Object, Sel, ObjcId),
        );

        decl.add_method(
            sel!(mtkView: drawableSizeWillChange:),
            drawable_size_will_change as extern "C" fn(&Object, Sel, ObjcId, NSSize),
        );
    }

    decl.add_ivar::<*mut c_void>("display_ptr");
    decl.register()
}

// metal or opengl view and the objects required to collect all the window events
struct View {
    view: ObjcId,
    view_dlg: ObjcId,
    view_ctrl: ObjcId,
    // this view failed to create gles3 context, but succeeded with gles2
    _gles2: bool,
}

/// `UIRectEdgeTop`.
#[cfg(target_os = "ios")]
const UI_RECT_EDGE_TOP: u64 = 1;

/// The root view controller. It answers which screen edges hold back
/// their system gestures from its `deferred_edges` ivar, a `UIRectEdge`
/// mask that starts empty, as a plain `UIViewController` would. On tvOS
/// it is a `GCEventViewController`, which keeps controller presses from
/// UIKit, where Back would leave the app from every screen.
pub fn define_view_ctrl() -> *const Class {
    #[cfg(target_os = "tvos")]
    let superclass = class!(GCEventViewController);
    #[cfg(not(target_os = "tvos"))]
    let superclass = class!(UIViewController);
    let mut decl = ClassDecl::new("QuadViewController", superclass).unwrap();

    extern "C" fn preferred_screen_edges_deferring_system_gestures(this: &Object, _: Sel) -> u64 {
        unsafe { *this.get_ivar("deferred_edges") }
    }

    unsafe {
        decl.add_method(
            sel!(preferredScreenEdgesDeferringSystemGestures),
            preferred_screen_edges_deferring_system_gestures as extern "C" fn(&Object, Sel) -> u64,
        );
    }

    decl.add_ivar::<u64>("deferred_edges");
    decl.register()
}

unsafe fn create_opengl_view(screen_rect: NSRect, _sample_count: i32, high_dpi: bool) -> View {
    let glk_view_obj: ObjcId = msg_send![define_glk_or_mtk_view(class!(GLKView)), alloc];
    let glk_view_obj: ObjcId = msg_send![glk_view_obj, initWithFrame: screen_rect];

    let glk_view_dlg_obj: ObjcId = msg_send![define_glk_or_mtk_view_dlg(class!(NSObject)), alloc];
    let glk_view_dlg_obj: ObjcId = msg_send![glk_view_dlg_obj, init];

    let eagl_context_obj: ObjcId = msg_send![class!(EAGLContext), alloc];
    let mut eagl_context_obj: ObjcId = msg_send![eagl_context_obj, initWithAPI: 3];
    let mut gles2 = false;
    if eagl_context_obj.is_null() {
        eagl_context_obj = msg_send![eagl_context_obj, initWithAPI: 2];
        gles2 = true;
    }

    msg_send_![
        glk_view_obj,
        setDrawableColorFormat: frameworks::GLKViewDrawableColorFormatRGBA8888
    ];
    msg_send_![
        glk_view_obj,
        setDrawableDepthFormat: frameworks::GLKViewDrawableDepthFormat::Format24 as i32
    ];
    msg_send_![
        glk_view_obj,
        setDrawableStencilFormat: frameworks::GLKViewDrawableStencilFormat::FormatNone as i32
    ];
    msg_send_![glk_view_obj, setContext: eagl_context_obj];

    msg_send_![glk_view_obj, setDelegate: glk_view_dlg_obj];
    // Draw only from `displayLinkFired:`, which skips refreshes while
    // paused; UIKit-initiated redraws would bypass that.
    msg_send_![glk_view_obj, setEnableSetNeedsDisplay: NO];
    msg_send_![glk_view_obj, setUserInteractionEnabled: YES];
    #[cfg(target_os = "ios")]
    msg_send_![glk_view_obj, setMultipleTouchEnabled: YES];
    if high_dpi {
        let main_screen: ObjcId = msg_send![class!(UIScreen), mainScreen];
        let scale: f64 = msg_send![main_screen, scale];

        msg_send_![glk_view_obj, setContentScaleFactor: scale];
    } else {
        msg_send_![glk_view_obj, setContentScaleFactor: 1.0];
    }

    let view_ctrl_obj: ObjcId = msg_send![define_view_ctrl(), alloc];
    let view_ctrl_obj: ObjcId = msg_send![view_ctrl_obj, init];

    msg_send_![view_ctrl_obj, setView: glk_view_obj];

    View {
        view: glk_view_obj,
        view_dlg: glk_view_dlg_obj,
        view_ctrl: view_ctrl_obj,
        _gles2: gles2,
    }
}

unsafe fn create_metal_view(screen_rect: NSRect, sample_count: i32, _high_dpi: bool) -> View {
    let mtk_view_obj: ObjcId = msg_send![define_glk_or_mtk_view(class!(MTKView)), alloc];
    let mtk_view_obj: ObjcId = msg_send![mtk_view_obj, initWithFrame: screen_rect];

    let mtk_view_dlg_obj: ObjcId = msg_send![define_glk_or_mtk_view_dlg(class!(NSObject)), alloc];
    let mtk_view_dlg_obj: ObjcId = msg_send![mtk_view_dlg_obj, init];

    let view_ctrl_obj: ObjcId = msg_send![define_view_ctrl(), alloc];
    let view_ctrl_obj: ObjcId = msg_send![view_ctrl_obj, init];

    msg_send_![view_ctrl_obj, setView: mtk_view_obj];

    // Paused, so the view draws only when `display_link_fired:` calls
    // `draw`, at the pace the window screen's display link is pinned to.
    msg_send_![mtk_view_obj, setEnableSetNeedsDisplay: NO];
    msg_send_![mtk_view_obj, setPaused: YES];
    msg_send_![mtk_view_obj, setDelegate: mtk_view_dlg_obj];
    let device = MTLCreateSystemDefaultDevice();
    msg_send_![mtk_view_obj, setDevice: device];
    msg_send_![mtk_view_obj, setUserInteractionEnabled: YES];
    #[cfg(target_os = "ios")]
    {
        msg_send_![mtk_view_obj, setMultipleTouchEnabled: YES];
        // Lets `screen_read_pixels` copy the drawable.
        msg_send_![mtk_view_obj, setFramebufferOnly: NO];
    }
    if sample_count > 1 {
        msg_send_![mtk_view_obj, setSampleCount: sample_count as u64];
    }

    View {
        view: mtk_view_obj,
        view_dlg: mtk_view_dlg_obj,
        view_ctrl: view_ctrl_obj,

        _gles2: false,
    }
}

struct IosClipboard;
impl crate::native::Clipboard for IosClipboard {
    fn get(&mut self) -> Option<String> {
        None
    }
    fn set(&mut self, _data: &str) {}
}

pub fn define_app_delegate() -> *const Class {
    let superclass = class!(NSObject);
    let mut decl = ClassDecl::new("NSAppDelegate", superclass).unwrap();

    extern "C" fn did_finish_launching_with_options(
        delegate_self: &Object,
        _: Sel,
        _: ObjcId,
        _: ObjcId,
    ) -> BOOL {
        unsafe {
            // Routed through a raw pointer to satisfy the Rust 2024
            // `static_mut_refs` lint. Split across two statements so
            // clippy's `deref_addrof` doesn't fold it back.
            let run_args_ptr = &raw mut RUN_ARGS;
            let (f, conf) = (*run_args_ptr).take().unwrap();

            let main_screen: ObjcId = msg_send![class!(UIScreen), mainScreen];
            let screen_rect: NSRect = msg_send![main_screen, bounds];

            let (_, _) = if conf.high_dpi {
                let scale: f64 = msg_send![main_screen, scale];

                (
                    (screen_rect.size.width * scale) as i32,
                    (screen_rect.size.height * scale) as i32,
                )
            } else {
                (
                    screen_rect.size.width as i32,
                    screen_rect.size.height as i32,
                )
            };

            // Window creation defers to `scene_will_connect`; view +
            // view_ctrl built now so the render thread has them ready.
            let view = match conf.platform.apple_gfx_api {
                AppleGfxApi::OpenGl => {
                    create_opengl_view(screen_rect, conf.sample_count, conf.high_dpi)
                }
                AppleGfxApi::Metal => {
                    create_metal_view(screen_rect, conf.sample_count, conf.high_dpi)
                }
            };

            #[cfg(target_os = "ios")]
            add_pointer_gesture_recognizers(view.view);

            #[cfg(target_os = "ios")]
            if conf.platform.ios_defer_top_edge_gestures {
                (*view.view_ctrl).set_ivar::<u64>("deferred_edges", UI_RECT_EDGE_TOP);
                msg_send_![
                    view.view_ctrl,
                    setNeedsUpdateOfScreenEdgesDeferringSystemGestures
                ];
            }

            let (textfield_dlg, textfield) = {
                let textfield_dlg = msg_send_![msg_send_![define_textfield_dlg(), alloc], init];
                let textfield = msg_send_![
                    msg_send_![class!(UITextField), alloc],
                    initWithFrame:NSRect::new(10.0, 10.0, 100.0, 50.0)];
                msg_send_![textfield, setAutocapitalizationType:0]; // UITextAutocapitalizationTypeNone
                msg_send_![textfield, setAutocorrectionType:1]; // UITextAutocorrectionTypeNo
                msg_send_![textfield, setSpellCheckingType:1]; // UITextSpellCheckingTypeNo
                msg_send_![textfield, setHidden: YES];
                msg_send_![textfield, setDelegate: textfield_dlg];
                // to make backspace work - with empty text there is no event on text removal
                msg_send_![textfield, setText: apple_util::str_to_nsstring("x")];
                msg_send_![view.view, addSubview: textfield];

                let notification_center = msg_send_![class!(NSNotificationCenter), defaultCenter];
                msg_send_![notification_center, addObserver:textfield_dlg
                           selector:sel!(keyboardWasShown:)
                           name:UIKeyboardDidShowNotification object:nil];
                msg_send_![notification_center, addObserver:textfield_dlg
                           selector:sel!(keyboardWillBeHidden:)
                           name:UIKeyboardWillHideNotification object:nil];
                msg_send_![notification_center, addObserver:textfield_dlg
                           selector:sel!(keyboardDidChangeFrame:)
                           name:UIKeyboardDidChangeFrameNotification object:nil];
                (textfield_dlg, textfield)
            };

            let (tx, rx) = std::sync::mpsc::channel();

            MESSAGES_TX.with(move |messages_tx| *messages_tx.borrow_mut() = Some(tx));

            let clipboard = Box::new(IosClipboard);
            let (tx, requests_rx) = std::sync::mpsc::channel();
            crate::set_display(NativeDisplayData {
                high_dpi: conf.high_dpi,
                gfx_api: conf.platform.apple_gfx_api,
                metal_frames_in_flight: conf.platform.metal_frames_in_flight,
                blocking_event_loop: conf.platform.blocking_event_loop,
                view: view.view,
                ..NativeDisplayData::new(conf.window_width, conf.window_height, tx, clipboard)
            });

            let state_original = Arc::new(Mutex::new(MainThreadState {
                quit: false,
                paused: true,
                pausing: false,
                update_requested: true,
                view: view.view,
                keymods: KeyMods {
                    shift: false,
                    ctrl: false,
                    alt: false,
                    logo: false,
                },
            }));

            // Replaced by one from the window's scene or screen once the
            // view has a window; see `follow_screen`.
            let display_link: ObjcId = msg_send![class!(CADisplayLink),
                displayLinkWithTarget: view.view_dlg
                selector: sel!(displayLinkFired:)];

            let scene_links: BOOL = msg_send![class!(UIWindowScene),
                instancesRespondToSelector: sel!(displayLinkWithTarget:selector:)];
            let mut payload = Box::new(IosDisplay {
                view: view.view,
                view_ctrl: view.view_ctrl,
                display_link,
                link_target: view.view_dlg,
                link_owner: nil,
                scene_links: scene_links == YES,
                last_target: None,
                textfield,
                _textfield_dlg: textfield_dlg,
                gfx_api: conf.platform.apple_gfx_api,

                f: Some(Box::new(f)),
                event_handler: None,
                _gles2: view._gles2,
                state: state_original.clone(),
                messages_rx: rx,
                requests_rx,
                blocking_event_loop: conf.platform.blocking_event_loop,
                held: None,
                frame_interval: 1,
                max_fps: 0,
            });
            payload.follow_screen();
            let payload_ptr = Box::into_raw(payload) as *mut std::ffi::c_void;

            (*view.view).set_ivar("display_ptr", payload_ptr);
            (*view.view_dlg).set_ivar("display_ptr", payload_ptr);
            (*textfield_dlg).set_ivar("display_ptr", payload_ptr);

            // Stash view + view_ctrl for `scene_will_connect` to adopt
            // into a freshly-created `initWithWindowScene:` window.
            PENDING_SCENE_VIEW_AND_CTRL
                .with(|cell| *cell.borrow_mut() = Some((view.view, view.view_ctrl)));

            let notification_center: ObjcId =
                msg_send![class!(NSNotificationCenter), defaultCenter];
            let scene_will_connect_name =
                apple_util::str_to_nsstring("UISceneWillConnectNotification");
            let _: () = msg_send![notification_center,
                addObserver: delegate_self
                selector: sel!(sceneWillConnect:)
                name: scene_will_connect_name
                object: nil];

            // iOS 27 fires `applicationWillResignActive:` during the
            // scene-attach handoff (legacy lifecycle compat path), which
            // sends `Message::Pause` and blocks the render thread. There's
            // no follow-up `applicationDidBecomeActive:` because the scene
            // lifecycle drives the real activation. Re-Resume on every
            // scene activation to recover.
            let scene_did_activate_name =
                apple_util::str_to_nsstring("UISceneDidActivateNotification");
            let _: () = msg_send![notification_center,
                addObserver: delegate_self
                selector: sel!(sceneDidActivate:)
                name: scene_did_activate_name
                object: nil];

            // A scene going inactive (the app switcher, Home, a call) may be
            // followed by suspension and termination without another
            // callback, so the handler hears of it while it can still run.
            let scene_will_deactivate_name =
                apple_util::str_to_nsstring("UISceneWillDeactivateNotification");
            let _: () = msg_send![notification_center,
                addObserver: delegate_self
                selector: sel!(sceneWillDeactivate:)
                name: scene_will_deactivate_name
                object: nil];

            let screen_did_disconnect_name =
                apple_util::str_to_nsstring("UIScreenDidDisconnectNotification");
            let _: () = msg_send![notification_center,
                addObserver: delegate_self
                selector: sel!(screenDidDisconnect:)
                name: screen_did_disconnect_name
                object: nil];

            // No background render thread: `displayLinkFired:` draws on the
            // main thread.
            let main_run_loop: ObjcId = msg_send![class!(NSRunLoop), mainRunLoop];
            msg_send_![display_link, addToRunLoop: main_run_loop
                forMode: NSRunLoopCommonModes];
        }
        YES
    }

    extern "C" fn application_did_become_active(_: &Object, _: Sel, _: ObjcId) {
        send_message(Message::Resume);
    }

    extern "C" fn application_will_resign_active(_: &Object, _: Sel, _: ObjcId) {
        deactivate();
    }

    /// Whether `notification` concerns the scene showing the view, since
    /// scene notifications arrive for every scene of the app.
    fn shows_view(notification: ObjcId) -> bool {
        let view = SCENE_VIEW.with(Cell::get);
        if view.is_null() {
            return false;
        }
        unsafe {
            let scene: ObjcId = msg_send![notification, object];
            let window: ObjcId = msg_send![view, window];
            if window.is_null() {
                return false;
            }
            let own: ObjcId = msg_send![window, windowScene];
            own == scene
        }
    }

    /// Pauses, delivering `window_minimized_event` and drawing the final
    /// frame before returning: once the app resigns active, no further
    /// display refresh is guaranteed before the system suspends it.
    fn deactivate() {
        send_message(Message::Pause);
        let view = SCENE_VIEW.with(Cell::get);
        if view.is_null() {
            return;
        }
        let payload = get_window_payload(unsafe { &*view });
        // Without a handler there is nothing to run; the next refresh
        // creates it, draws, and pauses.
        if payload.event_handler.is_none() || !process_events(payload) {
            return;
        }
        unsafe {
            match payload.gfx_api {
                AppleGfxApi::OpenGl => msg_send_![view, display],
                AppleGfxApi::Metal => msg_send_![view, draw],
            };
        }
    }

    extern "C" fn scene_will_connect(_: &Object, _: Sel, notification: ObjcId) {
        unsafe {
            let scene: ObjcId = msg_send![notification, object];
            let is_window_scene: BOOL =
                msg_send![scene, isKindOfClass: class!(UIWindowScene)];
            if is_window_scene == NO {
                return;
            }

            let (view, view_ctrl) =
                match PENDING_SCENE_VIEW_AND_CTRL.with(|cell| cell.borrow_mut().take()) {
                    Some(pair) => pair,
                    None => return,
                };

            let window: ObjcId = msg_send![class!(UIWindow), alloc];
            let window: ObjcId = msg_send![window, initWithWindowScene: scene];
            msg_send_![window, addSubview: view];
            msg_send_![window, setRootViewController: view_ctrl];
            msg_send_![window, makeKeyAndVisible];
            msg_send_![view, becomeFirstResponder];
            SCENE_VIEW.with(|cell| cell.set(view));
        }
    }

    extern "C" fn scene_did_activate(_: &Object, _: Sel, notification: ObjcId) {
        if shows_view(notification) {
            send_message(Message::Resume);
        }
    }

    extern "C" fn scene_will_deactivate(_: &Object, _: Sel, notification: ObjcId) {
        if shows_view(notification) {
            deactivate();
        }
    }

    extern "C" fn screen_did_disconnect(_: &Object, _: Sel, notification: ObjcId) {
        let view = SCENE_VIEW.with(Cell::get);
        if view.is_null() {
            return;
        }
        let screen: ObjcId = unsafe { msg_send![notification, object] };
        get_window_payload(unsafe { &*view }).screen_disconnected(screen);
    }

    unsafe {
        decl.add_method(
            sel!(application: didFinishLaunchingWithOptions:),
            did_finish_launching_with_options
                as extern "C" fn(&Object, Sel, ObjcId, ObjcId) -> BOOL,
        );
        decl.add_method(
            sel!(applicationDidBecomeActive:),
            application_did_become_active as extern "C" fn(&Object, Sel, ObjcId),
        );
        decl.add_method(
            sel!(applicationWillResignActive:),
            application_will_resign_active as extern "C" fn(&Object, Sel, ObjcId),
        );
        decl.add_method(
            sel!(sceneWillConnect:),
            scene_will_connect as extern "C" fn(&Object, Sel, ObjcId),
        );
        decl.add_method(
            sel!(sceneDidActivate:),
            scene_did_activate as extern "C" fn(&Object, Sel, ObjcId),
        );
        decl.add_method(
            sel!(sceneWillDeactivate:),
            scene_will_deactivate as extern "C" fn(&Object, Sel, ObjcId),
        );
        decl.add_method(
            sel!(screenDidDisconnect:),
            screen_did_disconnect as extern "C" fn(&Object, Sel, ObjcId),
        );
    }
    decl.register()
}

fn define_textfield_dlg() -> *const Class {
    let superclass = class!(NSObject);
    let mut decl = ClassDecl::new("NSTexfieldDlg", superclass).unwrap();

    // those 3 callbacks are for resizing the canvas when keyboard is opened
    // which is not currenlty supported by miniquad
    extern "C" fn keyboard_was_shown(_: &Object, _: Sel, _notif: ObjcId) {}
    extern "C" fn keyboard_will_be_hidden(_: &Object, _: Sel, _notif: ObjcId) {}
    extern "C" fn keyboard_did_change_frame(_: &Object, _: Sel, _notif: ObjcId) {}

    // Resigning leaves no first responder, so hand it back to the view
    // to keep hardware keyboard presses coming.
    extern "C" fn text_field_did_end_editing(this: &Object, _: Sel, _textfield: ObjcId) {
        let payload = get_window_payload(this);
        unsafe { msg_send_![payload.view, becomeFirstResponder] };
        #[cfg(target_os = "tvos")]
        {
            game_controller::set_keyboard_up(false);
            update_controller_interaction(payload.view_ctrl);
        }
    }

    #[cfg(target_os = "tvos")]
    extern "C" fn text_field_did_begin_editing(this: &Object, _: Sel, _textfield: ObjcId) {
        let payload = get_window_payload(this);
        game_controller::set_keyboard_up(true);
        update_controller_interaction(payload.view_ctrl);
    }

    extern "C" fn should_change_characters_in_range(
        _: &Object,
        _: Sel,
        _textfield: ObjcId,
        _range: NSRange,
        string: ObjcId,
    ) -> BOOL {
        unsafe {
            let len: u64 = msg_send![string, length];
            if len > 0 {
                for i in 0..len {
                    let c: u16 = msg_send![string, characterAtIndex: i];

                    match c {
                        c if c >= 32 && !(0xD800..=0xDFFF).contains(&c) => {
                            send_message(Message::Character {
                                character: c as u32,
                            })
                        }
                        // tvOS's Done only closes its keyboard.
                        #[cfg(not(target_os = "tvos"))]
                        10 => {
                            send_message(Message::KeyDown {
                                keycode: crate::event::KeyCode::Enter,
                            });
                            send_message(Message::KeyUp {
                                keycode: crate::event::KeyCode::Enter,
                            });
                        }
                        32 => {
                            send_message(Message::Character {
                                character: ' ' as u32,
                            });
                            send_message(Message::KeyDown {
                                keycode: crate::event::KeyCode::Space,
                            });
                            send_message(Message::KeyUp {
                                keycode: crate::event::KeyCode::Space,
                            });
                        }
                        _ => {}
                    }
                }
            } else {
                send_message(Message::KeyDown {
                    keycode: crate::event::KeyCode::Backspace,
                });
                send_message(Message::KeyUp {
                    keycode: crate::event::KeyCode::Backspace,
                });
            }
        }
        NO
    }

    unsafe {
        decl.add_method(
            sel!(keyboardWasShown:),
            keyboard_was_shown as extern "C" fn(&Object, Sel, ObjcId),
        );
        decl.add_method(
            sel!(keyboardWillBeHidden:),
            keyboard_will_be_hidden as extern "C" fn(&Object, Sel, ObjcId),
        );
        decl.add_method(
            sel!(keyboardDidChangeFrame:),
            keyboard_did_change_frame as extern "C" fn(&Object, Sel, ObjcId),
        );
        decl.add_method(
            sel!(textFieldDidEndEditing:),
            text_field_did_end_editing as extern "C" fn(&Object, Sel, ObjcId),
        );
        #[cfg(target_os = "tvos")]
        decl.add_method(
            sel!(textFieldDidBeginEditing:),
            text_field_did_begin_editing as extern "C" fn(&Object, Sel, ObjcId),
        );
        decl.add_method(
            sel!(textField: shouldChangeCharactersInRange: replacementString:),
            should_change_characters_in_range
                as extern "C" fn(&Object, Sel, ObjcId, NSRange, ObjcId) -> BOOL,
        );
    }
    decl.add_ivar::<*mut c_void>("display_ptr");
    decl.register()
}

pub fn log(message: &str) {
    let nsstring = apple_util::str_to_nsstring(message);
    let _: () = unsafe { frameworks::NSLog(nsstring) };
}

pub fn load_file<F: Fn(crate::fs::Response) + 'static>(path: &str, on_loaded: F) {
    let path = std::path::Path::new(&path);
    let path_without_extension = path.with_extension("");
    let path_without_extension = path_without_extension.to_str().unwrap();
    let extension = path.extension().unwrap_or_default().to_str().unwrap();

    unsafe {
        let nsstring = apple_util::str_to_nsstring(&format!(
            "loading: {} {}",
            path_without_extension, extension
        ));
        let _: () = frameworks::NSLog(nsstring);

        let main_bundle: ObjcId = msg_send![class!(NSBundle), mainBundle];
        let resource = apple_util::str_to_nsstring(path_without_extension);
        let type_ = apple_util::str_to_nsstring(extension);
        let file_path: ObjcId = msg_send![main_bundle, pathForResource:resource ofType:type_];
        if file_path.is_null() {
            on_loaded(Err(fs::Error::IOSAssetNoSuchFile));
            return;
        }
        let file_data: ObjcId = msg_send![class!(NSData), dataWithContentsOfFile: file_path];
        if file_data.is_null() {
            on_loaded(Err(fs::Error::IOSAssetNoData));
            return;
        }
        let bytes: *mut u8 = msg_send![file_data, bytes];
        if bytes.is_null() {
            on_loaded(Err(fs::Error::IOSAssetNoData));
            return;
        }
        let length: usize = msg_send![file_data, length];
        let slice = std::slice::from_raw_parts(bytes, length);
        on_loaded(Ok(slice.to_vec()))
    }
}

// this is the way to pass argument to UiApplicationMain
// this static will be used exactly once, to .take() the "run" arguments
#[allow(clippy::type_complexity)]
static mut RUN_ARGS: Option<(Box<dyn FnOnce() -> Box<dyn EventHandler>>, Conf)> = None;

pub unsafe fn run<F>(conf: Conf, f: F)
where
    F: 'static + FnOnce() -> Box<dyn EventHandler>,
{
    RUN_ARGS = Some((Box::new(f), conf));

    std::panic::set_hook(Box::new(|info| {
        let nsstring = apple_util::str_to_nsstring(&format!("{:?}", info));
        let _: () = frameworks::NSLog(nsstring);
    }));

    let argc = 1;
    let mut argv = b"Miniquad\0" as *const u8 as *mut i8;

    let class: ObjcId = msg_send!(define_app_delegate(), class);
    let class_string = frameworks::NSStringFromClass(class as _);

    UIApplicationMain(argc, &mut argv, nil, class_string);
}
