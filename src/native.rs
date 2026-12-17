#![allow(dead_code)]

#[cfg(not(target_os = "android"))]
use std::sync::mpsc;

#[derive(Default)]
pub(crate) struct DroppedFiles {
    pub paths: Vec<std::path::PathBuf>,
    pub bytes: Vec<Vec<u8>>,
}
pub(crate) struct NativeDisplayData {
    pub screen_width: i32,
    pub screen_height: i32,
    pub screen_position: (u32, u32),
    pub dpi_scale: f32,
    pub high_dpi: bool,
    pub quit_requested: bool,
    pub quit_ordered: bool,
    #[cfg(target_os = "android")]
    pub native_requests: Box<dyn Fn(Request) + Send>,
    #[cfg(not(target_os = "android"))]
    pub native_requests: mpsc::Sender<Request>,
    pub clipboard: Box<dyn Clipboard>,
    pub dropped_files: DroppedFiles,
    pub blocking_event_loop: bool,
    pub refresh_rate: Option<f64>,
    /// The display time the frame being drawn covers, where the platform
    /// times frames by the display; see `window::display_frame_time`.
    pub display_frame_time: Option<f64>,
    /// How long the frame being drawn must stay on screen once shown, so
    /// frames on every `n`th refresh hold evenly.
    #[cfg(target_os = "macos")]
    pub present_min_duration: Option<f64>,
    /// When the frame being drawn should reach the screen, in host seconds,
    /// where a display link says.
    #[cfg(target_os = "macos")]
    pub present_at: Option<f64>,

    #[cfg(target_vendor = "apple")]
    pub view: crate::native::apple::frameworks::ObjcId,
    #[cfg(any(target_os = "ios", target_os = "tvos"))]
    pub view_ctrl: crate::native::apple::frameworks::ObjcId,
    #[cfg(target_vendor = "apple")]
    pub gfx_api: crate::conf::AppleGfxApi,
    #[cfg(target_vendor = "apple")]
    pub metal_frames_in_flight: usize,
}
#[cfg(target_vendor = "apple")]
unsafe impl Send for NativeDisplayData {}
#[cfg(target_vendor = "apple")]
unsafe impl Sync for NativeDisplayData {}

impl NativeDisplayData {
    pub fn new(
        screen_width: i32,
        screen_height: i32,
        #[cfg(target_os = "android")] native_requests: Box<dyn Fn(Request) + Send>,
        #[cfg(not(target_os = "android"))] native_requests: mpsc::Sender<Request>,
        clipboard: Box<dyn Clipboard>,
    ) -> NativeDisplayData {
        NativeDisplayData {
            screen_width,
            screen_height,
            screen_position: (0, 0),
            dpi_scale: 1.,
            high_dpi: false,
            quit_requested: false,
            quit_ordered: false,
            native_requests,
            clipboard,
            dropped_files: Default::default(),
            blocking_event_loop: false,
            refresh_rate: None,
            display_frame_time: None,
            #[cfg(target_os = "macos")]
            present_min_duration: None,
            #[cfg(target_os = "macos")]
            present_at: None,
            #[cfg(target_vendor = "apple")]
            gfx_api: crate::conf::AppleGfxApi::OpenGl,
            #[cfg(target_vendor = "apple")]
            metal_frames_in_flight: 1,
            #[cfg(target_vendor = "apple")]
            view: std::ptr::null_mut(),
            #[cfg(any(target_os = "ios", target_os = "tvos"))]
            view_ctrl: std::ptr::null_mut(),
        }
    }
}

/// The display time between the presentation times of two frames, in
/// seconds: `None` for the first frame, and for a gap no steady display
/// gives, as after sleep or a move to another display, so wall time stands
/// in there.
#[cfg(target_vendor = "apple")]
pub(crate) fn display_delta(previous: Option<f64>, now: f64) -> Option<f64> {
    let delta = now - previous?;
    (delta > 0. && delta <= 0.25).then_some(delta)
}

#[derive(Debug)]
pub(crate) enum Request {
    ScheduleUpdate,
    SetCursorGrab(bool),
    ShowMouse(bool),
    SetMouseCursor(crate::CursorIcon),
    SetWindowSize { new_width: u32, new_height: u32 },
    SetWindowPosition { new_x: u32, new_y: u32 },
    SetFullscreen(bool),
    ShowKeyboard(bool),
    SetFrameInterval(u32),
    SetKeyboardType(crate::KeyboardType),
    SetImePosition { x: i32, y: i32 },
    SetImeEnabled(bool),
    #[cfg(target_os = "tvos")]
    SetSystemReceivesPresses(bool),
    #[cfg(target_os = "tvos")]
    SetKeyboardText(String),
}

pub trait Clipboard: Send + Sync {
    fn get(&mut self) -> Option<String>;
    fn set(&mut self, string: &str);
}

pub mod module;

#[cfg(target_os = "linux")]
pub mod linux_x11;

#[cfg(target_os = "linux")]
pub mod linux_wayland;

#[cfg(target_os = "android")]
pub mod android;

#[cfg(target_os = "windows")]
pub mod windows;

#[cfg(target_os = "android")]
pub use android::*;

#[cfg(target_arch = "wasm32")]
pub mod wasm;

#[cfg(any(target_os = "macos", target_os = "ios", target_os = "tvos"))]
pub mod apple;

#[cfg(target_os = "macos")]
pub mod macos;

#[cfg(any(target_os = "ios", target_os = "tvos"))]
pub mod ios;

#[cfg(any(target_os = "android", target_os = "linux"))]
pub mod egl;

// there is no glGetProcAddr on webgl, so its impossible to make "gl" module work
// on macos.. well, there is, but way easier to just statically link to gl
#[cfg(not(target_arch = "wasm32"))]
pub mod gl;

#[cfg(target_arch = "wasm32")]
pub use wasm::webgl as gl;

pub mod query_stab;
