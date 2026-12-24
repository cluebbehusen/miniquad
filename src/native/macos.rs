//! MacOs implementation is basically a mix between
//! sokol_app's objective C code and Makepad's (<https://github.com/makepad/makepad/blob/live/platform/src/platform/apple>)
//! platform implementation
//!
use {
    crate::{
        conf::{AppleGfxApi, Icon},
        event::{EventHandler, MouseButton},
        native::{
            apple::{apple_util::*, frameworks::*},
            gl, NativeDisplayData, Request,
        },
        native_display, CursorIcon,
    },
    std::{
        collections::HashMap,
        os::raw::c_void,
        sync::{
            atomic::{AtomicU64, Ordering},
            mpsc::Receiver,
            Condvar, Mutex,
        },
        time::{Duration, Instant},
    },
};

pub struct MacosDisplay {
    window: ObjcId,
    view: ObjcId,
    gl_context: ObjcId,
    fullscreen: bool,
    occluded: bool,
    // [NSCursor hide]/unhide calls should be balanced
    // hide/hide/unhide will keep cursor hidden
    // so need to keep internal cursor state to avoid problems from
    // unbalanced show_mouse() calls
    cursor_shown: bool,
    current_cursor: CursorIcon,
    cursor_grabbed: bool,
    cursors: HashMap<CursorIcon, ObjcId>,
    gfx_api: crate::conf::AppleGfxApi,

    event_handler: Option<Box<dyn EventHandler>>,
    f: Option<Box<dyn 'static + FnOnce() -> Box<dyn EventHandler>>>,
    modifiers: Modifiers,
    native_requests: Receiver<Request>,
    update_requested: bool,
    last_paint_start_time: Instant,
    blocking_event_loop: bool,
    frame_pacer: Option<FramePacer>,
    /// The view's own display link, pinned to the frame rate, which paces
    /// frames in place of `frame_pacer`'s wait where macOS offers one.
    link_pacer: Option<LinkPacer>,
    frame_interval: u32,
}

impl MacosDisplay {
    fn set_cursor_grab(&mut self, window: *mut Object, grab: bool) {
        if grab == self.cursor_grabbed {
            return;
        }

        self.cursor_grabbed = grab;

        unsafe {
            if grab {
                self.move_mouse_inside_window(window);
                CGAssociateMouseAndMouseCursorPosition(false);
                let () = msg_send![class!(NSCursor), hide];
            } else {
                let () = msg_send![class!(NSCursor), unhide];
                CGAssociateMouseAndMouseCursorPosition(true);
            }
        }
    }
    fn show_mouse(&mut self, show: bool) {
        if show && !self.cursor_shown {
            unsafe {
                let () = msg_send![class!(NSCursor), unhide];
            }
        }
        if !show && self.cursor_shown {
            unsafe {
                let () = msg_send![class!(NSCursor), hide];
            }
        }
        self.cursor_shown = show;
    }
    fn set_mouse_cursor(&mut self, cursor: crate::CursorIcon) {
        if self.current_cursor != cursor {
            self.current_cursor = cursor;
            unsafe {
                let _: () = msg_send![
                    self.window,
                    invalidateCursorRectsForView: self.view
                ];
            }
        }
    }
    fn set_window_size(&mut self, new_width: u32, new_height: u32) {
        let mut frame: NSRect = unsafe { msg_send![self.window, frame] };
        frame.origin.y += frame.size.height;
        frame.origin.y -= new_height as f64;
        frame.size = NSSize {
            width: new_width as f64,
            height: new_height as f64,
        };
        let () = unsafe { msg_send![self.window, setFrame:frame display:true animate:true] };
    }
    fn set_fullscreen(&mut self, fullscreen: bool) {
        if self.fullscreen != fullscreen {
            self.fullscreen = fullscreen;
            unsafe {
                let () = msg_send![self.window, toggleFullScreen: nil];
            }
        }
    }
    fn clipboard_get(&mut self) -> Option<String> {
        unsafe {
            let pasteboard: ObjcId = msg_send![class!(NSPasteboard), generalPasteboard];
            let content: ObjcId = msg_send![pasteboard, stringForType: NSStringPboardType];
            let string = nsstring_to_string(content);
            if string.is_empty() {
                return None;
            }
            Some(string)
        }
    }
    fn clipboard_set(&mut self, data: &str) {
        let str: ObjcId = str_to_nsstring(data);
        unsafe {
            let pasteboard: ObjcId = msg_send![class!(NSPasteboard), generalPasteboard];
            let () = msg_send![pasteboard, clearContents];
            let arr: ObjcId = msg_send![class!(NSArray), arrayWithObject: str];
            let () = msg_send![pasteboard, writeObjects: arr];
        }
    }

    pub fn context(&mut self) -> Option<&mut dyn EventHandler> {
        let event_handler = self.event_handler.as_deref_mut()?;

        Some(event_handler)
    }

    // When the command key is pressed (super key), macOS swallows all key up events.
    fn generate_swallowed_key_events(&mut self, event: ObjcId) {
        let event_type: u64 = unsafe { msg_send![event, type] };
        if event_type == NSEventType::NSKeyUp as u64 {
            let mods = get_event_key_modifier(event);
            if mods.logo {
                if let Some(key) = get_event_keycode(event) {
                    if let Some(event_handler) = self.context() {
                        event_handler.key_up_event(key, mods);
                    }
                }
            }
        }
    }
}

impl MacosDisplay {
    fn transform_mouse_point(&self, point: &NSPoint) -> (f32, f32) {
        let d = native_display().lock().unwrap();
        let new_x = point.x as f32 * d.dpi_scale;
        let new_y = d.screen_height as f32 - (point.y as f32 * d.dpi_scale) - 1.;

        (new_x, new_y)
    }

    fn move_mouse_inside_window(&self, _window: *mut Object) {
        unsafe {
            // Use the drawable/content view, not the outer NSWindow frame.
            // NSWindow frame includes titlebar/borders and uses AppKit's bottom-left
            // screen coordinate system. CGWarpMouseCursorPosition expects CoreGraphics
            // screen coordinates, whose Y axis is flipped.
            let bounds: NSRect = msg_send![self.view, bounds];

            let center_in_view = NSPoint {
                x: bounds.origin.x + bounds.size.width * 0.5,
                y: bounds.origin.y + bounds.size.height * 0.5,
            };

            let center_in_window: NSPoint = msg_send![
                self.view,
                convertPoint: center_in_view
                toView: nil
            ];

            let center_rect = NSRect {
                origin: center_in_window,
                size: NSSize {
                    width: 0.0,
                    height: 0.0,
                },
            };

            let center_on_screen: NSRect = msg_send![
                self.window,
                convertRectToScreen: center_rect
            ];

            // AppKit screen coordinates are bottom-left origin.
            // CoreGraphics cursor warp coordinates are top-left origin.
            let main_screen: ObjcId = msg_send![class!(NSScreen), mainScreen];
            let main_screen_frame: NSRect = msg_send![main_screen, frame];

            let point = NSPoint {
                x: center_on_screen.origin.x,
                y: main_screen_frame.size.height - center_on_screen.origin.y,
            };

            CGWarpMouseCursorPosition(point);
        }
    }

    unsafe fn update_dimensions(&mut self) -> Option<(i32, i32)> {
        let mut d = native_display().lock().unwrap();
        unsafe {
            if self.gl_context != nil {
                msg_send_![self.gl_context, update];
            }
        }
        if d.high_dpi {
            // 0.0 before the window is on-screen; skip until a real value lands.
            let dpi_scale: f64 = msg_send![self.window, backingScaleFactor];
            if dpi_scale > 0.0 {
                d.dpi_scale = dpi_scale as f32;
            }
        } else {
            let bounds: NSRect = msg_send![self.view, bounds];
            let backing_size: NSSize = msg_send![self.view, convertSizeToBacking: NSSize {width: bounds.size.width, height: bounds.size.height}];

            d.dpi_scale = (backing_size.width / bounds.size.width) as f32;
        }

        let bounds: NSRect = msg_send![self.view, bounds];
        let screen_width = (bounds.size.width as f32 * d.dpi_scale) as i32;
        let screen_height = (bounds.size.height as f32 * d.dpi_scale) as i32;

        let dim_changed = screen_width != d.screen_width || screen_height != d.screen_height;

        d.screen_width = screen_width;
        d.screen_height = screen_height;

        if dim_changed {
            Some((screen_width, screen_height))
        } else {
            None
        }
    }

    /// Paces frames with the display the window is on, creating the
    /// display link if there is none yet. A link made for one display
    /// keeps that display's timing until it is moved.
    fn follow_display(&mut self) {
        if self.blocking_event_loop {
            return;
        }
        let Some(display_id) = window_display_id(self.window) else {
            return;
        };
        match self.frame_pacer.as_mut() {
            Some(frame_pacer) => frame_pacer.set_display(display_id),
            None => self.frame_pacer = FramePacer::new(display_id),
        }
    }

    fn process_request(&mut self, request: Request) {
        use Request::*;
        match request {
            ScheduleUpdate => {
                self.update_requested = true;
            }
            SetCursorGrab(grab) => self.set_cursor_grab(self.window, grab),
            ShowMouse(show) => self.show_mouse(show),
            SetMouseCursor(icon) => self.set_mouse_cursor(icon),
            SetWindowSize {
                new_width,
                new_height,
            } => self.set_window_size(new_width as _, new_height as _),
            SetFullscreen(fullscreen) => self.set_fullscreen(fullscreen),
            SetWindowPosition { .. } => {
                eprintln!("Not implemented for macos");
            }
            ShowKeyboard(..) => {
                // Not applicable on macOS desktop
            }
            SetFrameInterval(interval) => self.frame_interval = interval,
            SetKeyboardType(..) => {
                // Not applicable on macOS desktop
            }
            SetImePosition { .. } => {
                // IME position control not implemented for macOS yet
            }
            SetImeEnabled(..) => {
                // IME enable/disable not implemented for macOS yet
            }
        }
    }
}

#[derive(Default)]
struct Modifiers {
    left_shift: bool,
    right_shift: bool,
    left_control: bool,
    right_control: bool,
    left_alt: bool,
    right_alt: bool,
    left_command: bool,
    right_command: bool,
}

impl Modifiers {
    const NS_RIGHT_SHIFT_KEY_MASK: u64 = 0x020004;
    const NS_LEFT_SHIFT_KEY_MASK: u64 = 0x020002;
    const NS_RIGHT_COMMAND_KEY_MASK: u64 = 0x100010;
    const NS_LEFT_COMMAND_KEY_MASK: u64 = 0x100008;
    const NS_RIGHT_ALTERNATE_KEY_MASK: u64 = 0x080040;
    const NS_LEFT_ALTERNATE_KEY_MASK: u64 = 0x080020;
    const NS_RIGHT_CONTROL_KEY_MASK: u64 = 0x042000;
    const NS_LEFT_CONTROL_KEY_MASK: u64 = 0x040001;

    pub fn new(flags: u64) -> Self {
        Self {
            left_shift: flags & Self::NS_LEFT_SHIFT_KEY_MASK == Self::NS_LEFT_SHIFT_KEY_MASK,
            right_shift: flags & Self::NS_RIGHT_SHIFT_KEY_MASK == Self::NS_RIGHT_SHIFT_KEY_MASK,
            left_alt: flags & Self::NS_LEFT_ALTERNATE_KEY_MASK == Self::NS_LEFT_ALTERNATE_KEY_MASK,
            right_alt: flags & Self::NS_RIGHT_ALTERNATE_KEY_MASK
                == Self::NS_RIGHT_ALTERNATE_KEY_MASK,
            left_control: flags & Self::NS_LEFT_CONTROL_KEY_MASK == Self::NS_LEFT_CONTROL_KEY_MASK,
            right_control: flags & Self::NS_RIGHT_CONTROL_KEY_MASK
                == Self::NS_RIGHT_CONTROL_KEY_MASK,
            left_command: flags & Self::NS_LEFT_COMMAND_KEY_MASK == Self::NS_LEFT_COMMAND_KEY_MASK,
            right_command: flags & Self::NS_RIGHT_COMMAND_KEY_MASK
                == Self::NS_RIGHT_COMMAND_KEY_MASK,
        }
    }
}

fn get_app_payload() -> &'static mut MacosDisplay {
    unsafe {
        let d = native_display().lock().unwrap();
        let ptr: *mut c_void = *(*d.view).get_ivar("display_ptr");
        &mut *(ptr as *mut MacosDisplay)
    }
}

// Called when the application is requested to quit. Sends out the quit_requested event.
// Returns true if the quit was ordered, false if the quit was canceled.
fn handle_quit(payload: &mut MacosDisplay) -> bool {
    // only give user-code a chance to intervene when quit wasn't already called
    if !native_display().lock().unwrap().quit_ordered {
        native_display().lock().unwrap().quit_requested = true;
        if let Some(event_handler) = payload.context() {
            event_handler.quit_requested_event();
        }

        // // user code hasn't intervened, quit the app
        if native_display().lock().unwrap().quit_requested {
            native_display().lock().unwrap().quit_ordered = true;
        }
    }
    native_display().lock().unwrap().quit_ordered
}

pub fn define_app_delegate() -> *const Class {
    extern "C" fn application_did_update(this: &mut Object, _: Sel, _: ObjcId) {
        unsafe {
            let activated: bool = *this.get_ivar("activated");
            if !activated {
                this.set_ivar("activated", true);
                let ns_app: ObjcId = msg_send![class!(NSRunningApplication), currentApplication];
                let options =
                    NSApplicationActivationOptions::NSApplicationActivateIgnoringOtherApps;
                msg_send_![ns_app, activateWithOptions: options];
            }
        }
    }

    extern "C" fn application_should_terminate(_this: &mut Object, _: Sel, _: ObjcId) -> u64 {
        let payload = get_app_payload();
        if handle_quit(payload) {
            NSApplicationTerminateReply::NSApplicationTerminateNow as u64
        } else {
            NSApplicationTerminateReply::NSApplicationTerminateCancel as u64
        }
    }

    let superclass = class!(NSObject);
    let mut decl = ClassDecl::new("NSAppDelegate", superclass).unwrap();
    unsafe {
        decl.add_method(
            sel!(applicationShouldTerminate:),
            application_should_terminate as extern "C" fn(&mut Object, Sel, ObjcId) -> u64,
        );
        decl.add_method(
            sel!(applicationShouldTerminateAfterLastWindowClosed:),
            yes1 as extern "C" fn(&Object, Sel, ObjcId) -> BOOL,
        );
        decl.add_method(
            sel!(applicationDidUpdate:),
            application_did_update as extern "C" fn(&mut Object, Sel, ObjcId),
        );
    }

    decl.add_ivar::<bool>("activated");
    decl.register()
}

pub fn define_cocoa_window_delegate() -> *const Class {
    extern "C" fn window_should_close(this: &Object, _: Sel, _: ObjcId) -> BOOL {
        let payload = get_window_payload(this);

        unsafe {
            let capture_manager = msg_send_![class![MTLCaptureManager], sharedCaptureManager];
            msg_send_![capture_manager, stopCapture];
        }

        if handle_quit(payload) {
            YES
        } else {
            NO
        }
    }

    extern "C" fn window_did_resize(this: &Object, _: Sel, _: ObjcId) {
        let payload = get_window_payload(this);
        if let Some((w, h)) = unsafe { payload.update_dimensions() } {
            if let Some(event_handler) = payload.context() {
                event_handler.resize_event(w as _, h as _);
            }
        }
    }

    extern "C" fn window_did_move(this: &Object, _: Sel, _: ObjcId) {
        let payload = get_window_payload(this);
        if payload.gl_context.is_null() {
            // Startup: the gl_context has not yet been created.
            return;
        }
        unsafe {
            msg_send_![payload.gl_context, update];
        }
    }

    extern "C" fn window_did_change_screen(this: &Object, _: Sel, _: ObjcId) {
        let payload = get_window_payload(this);
        payload.follow_display();
        if let Some((w, h)) = unsafe { payload.update_dimensions() } {
            if let Some(event_handler) = payload.context() {
                event_handler.resize_event(w as _, h as _);
            }
        }
    }
    extern "C" fn window_did_enter_fullscreen(this: &Object, _: Sel, _: ObjcId) {
        let payload = get_window_payload(this);
        payload.fullscreen = true;
    }
    extern "C" fn window_did_exit_fullscreen(this: &Object, _: Sel, _: ObjcId) {
        let payload = get_window_payload(this);
        payload.fullscreen = false;
    }
    extern "C" fn window_did_change_occlusion_state(this: &Object, _: Sel, _: ObjcId) {
        unsafe {
            let payload = get_window_payload(this);
            let responds: bool = msg_send![payload.window, respondsToSelector:sel!(occlusionState)];
            if responds {
                let state: u64 = msg_send![payload.window, occlusionState];
                payload.occluded = state & NSWindowOcclusionStateVisible == 0;
            }
        }
    }
    extern "C" fn window_did_become_key(this: &Object, _: Sel, _: ObjcId) {
        let payload = get_window_payload(this);
        if let Some(event_handler) = payload.context() {
            event_handler.window_restored_event();
        }
    }
    extern "C" fn window_did_resign_key(this: &Object, _: Sel, _: ObjcId) {
        let payload = get_window_payload(this);
        if let Some(event_handler) = payload.context() {
            event_handler.window_minimized_event();
        }
    }

    let superclass = class!(NSObject);
    let mut decl = ClassDecl::new("RenderWindowDelegate", superclass).unwrap();

    // Add callback methods
    unsafe {
        decl.add_method(
            sel!(windowShouldClose:),
            window_should_close as extern "C" fn(&Object, Sel, ObjcId) -> BOOL,
        );

        decl.add_method(
            sel!(windowDidResize:),
            window_did_resize as extern "C" fn(&Object, Sel, ObjcId),
        );
        decl.add_method(
            sel!(windowDidMove:),
            window_did_move as extern "C" fn(&Object, Sel, ObjcId),
        );
        decl.add_method(
            sel!(windowDidChangeScreen:),
            window_did_change_screen as extern "C" fn(&Object, Sel, ObjcId),
        );
        decl.add_method(
            sel!(windowDidEnterFullScreen:),
            window_did_enter_fullscreen as extern "C" fn(&Object, Sel, ObjcId),
        );
        decl.add_method(
            sel!(windowDidExitFullScreen:),
            window_did_exit_fullscreen as extern "C" fn(&Object, Sel, ObjcId),
        );
        decl.add_method(
            sel!(windowDidChangeOcclusionState:),
            window_did_change_occlusion_state as extern "C" fn(&Object, Sel, ObjcId),
        );
        decl.add_method(
            sel!(windowDidBecomeKey:),
            window_did_become_key as extern "C" fn(&Object, Sel, ObjcId),
        );
        decl.add_method(
            sel!(windowDidResignKey:),
            window_did_resign_key as extern "C" fn(&Object, Sel, ObjcId),
        );
    }
    // Store internal state as user data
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
            b"/System/Library/Frameworks/OpenGL.framework/Versions/Current/OpenGL\0".as_ptr() as _,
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

// methods for both metal or OPENGL view
unsafe fn view_base_decl(decl: &mut ClassDecl) {
    extern "C" fn mouse_moved(this: &Object, _sel: Sel, event: ObjcId) {
        let payload = get_window_payload(this);

        unsafe {
            if payload.cursor_grabbed {
                let dx: f64 = msg_send!(event, deltaX);
                let dy: f64 = msg_send!(event, deltaY);
                if let Some(event_handler) = payload.context() {
                    event_handler.raw_mouse_motion(dx as f32, dy as f32);
                }
            } else {
                let point: NSPoint = msg_send!(event, locationInWindow);
                let point = payload.transform_mouse_point(&point);
                if let Some(event_handler) = payload.context() {
                    event_handler.mouse_motion_event(point.0, point.1);
                }
            }
        }
    }

    fn fire_mouse_event(this: &Object, event: ObjcId, down: bool, btn: MouseButton) {
        let payload = get_window_payload(this);

        unsafe {
            let point: NSPoint = msg_send!(event, locationInWindow);
            let point = payload.transform_mouse_point(&point);
            if let Some(event_handler) = payload.context() {
                if down {
                    event_handler.mouse_button_down_event(btn, point.0, point.1);
                } else {
                    event_handler.mouse_button_up_event(btn, point.0, point.1);
                }
            }
        }
    }
    extern "C" fn mouse_down(this: &Object, _sel: Sel, event: ObjcId) {
        fire_mouse_event(this, event, true, MouseButton::Left);
    }
    extern "C" fn mouse_up(this: &Object, _sel: Sel, event: ObjcId) {
        fire_mouse_event(this, event, false, MouseButton::Left);
    }
    extern "C" fn right_mouse_down(this: &Object, _sel: Sel, event: ObjcId) {
        fire_mouse_event(this, event, true, MouseButton::Right);
    }
    extern "C" fn right_mouse_up(this: &Object, _sel: Sel, event: ObjcId) {
        fire_mouse_event(this, event, false, MouseButton::Right);
    }
    extern "C" fn other_mouse_down(this: &Object, _sel: Sel, event: ObjcId) {
        fire_mouse_event(this, event, true, MouseButton::Middle);
    }
    extern "C" fn other_mouse_up(this: &Object, _sel: Sel, event: ObjcId) {
        fire_mouse_event(this, event, false, MouseButton::Middle);
    }
    extern "C" fn scroll_wheel(this: &Object, _sel: Sel, event: ObjcId) {
        let payload = get_window_payload(this);
        unsafe {
            let mut dx: f64 = msg_send![event, scrollingDeltaX];
            let mut dy: f64 = msg_send![event, scrollingDeltaY];

            if !msg_send![event, hasPreciseScrollingDeltas] {
                dx *= 10.0;
                dy *= 10.0;
            }
            if let Some(event_handler) = payload.context() {
                event_handler.mouse_wheel_event(dx as f32, dy as f32);
            }
        }
    }
    extern "C" fn reset_cursor_rects(this: &Object, _sel: Sel) {
        let payload = get_window_payload(this);

        unsafe {
            let cursor_id = {
                let current_cursor = payload.current_cursor;
                let cursor_id = *payload
                    .cursors
                    .entry(current_cursor)
                    .or_insert_with(|| load_mouse_cursor(current_cursor));
                assert!(!cursor_id.is_null());
                cursor_id
            };

            let bounds: NSRect = msg_send![this, bounds];
            let _: () = msg_send![
                this,
                addCursorRect: bounds
                cursor: cursor_id
            ];
        }
    }

    extern "C" fn key_down(this: &Object, _sel: Sel, event: ObjcId) {
        let payload = get_window_payload(this);
        let mods = get_event_key_modifier(event);
        let repeat: bool = unsafe { msg_send!(event, isARepeat) };
        if let Some(key) = get_event_keycode(event) {
            if let Some(event_handler) = payload.context() {
                event_handler.key_down_event(key, mods, repeat);
            }
        }

        if let Some(character) = get_event_char(event) {
            if let Some(event_handler) = payload.context() {
                event_handler.char_event(character, mods, repeat);
            }
        }
    }

    extern "C" fn key_up(this: &Object, _sel: Sel, event: ObjcId) {
        let payload = get_window_payload(this);
        let mods = get_event_key_modifier(event);
        if let Some(key) = get_event_keycode(event) {
            if let Some(event_handler) = payload.context() {
                event_handler.key_up_event(key, mods);
            }
        }
    }

    extern "C" fn dragging_entered(_this: &Object, _sel: Sel, sender: ObjcId) -> NSDragOperation {
        unsafe {
            let pasteboard: ObjcId = msg_send![sender, draggingPasteboard];
            let file_types: ObjcId =
                msg_send![class!(NSArray), arrayWithObject: NSPasteboardTypeFileURL];
            let matched_type: ObjcId = msg_send![pasteboard, availableTypeFromArray: file_types];
            if matched_type != nil {
                NSDragOperation::Copy
            } else {
                NSDragOperation::None
            }
        }
    }

    extern "C" fn perform_drag_operation(this: &Object, _sel: Sel, sender: ObjcId) -> BOOL {
        let payload = get_window_payload(this);

        unsafe {
            let pasteboard: ObjcId = msg_send![sender, draggingPasteboard];
            let classes: ObjcId = msg_send![class!(NSArray), arrayWithObject: class!(NSURL)];
            let urls: ObjcId = msg_send![pasteboard, readObjectsForClasses: classes options: nil];
            if urls == nil {
                return NO;
            }

            let count: usize = msg_send![urls, count];
            let mut d = native_display().lock().unwrap();
            d.dropped_files = Default::default();

            for i in 0..count {
                let url: ObjcId = msg_send![urls, objectAtIndex: i];
                if url == nil {
                    continue;
                }

                let is_file_url: BOOL = msg_send![url, isFileURL];
                if is_file_url == NO {
                    continue;
                }

                let path_nsstring: ObjcId = msg_send![url, path];
                if path_nsstring == nil {
                    continue;
                }

                let path = std::path::PathBuf::from(nsstring_to_string(path_nsstring));
                if let Ok(bytes) = std::fs::read(&path) {
                    d.dropped_files.paths.push(path);
                    d.dropped_files.bytes.push(bytes);
                }
            }

            let has_dropped_files = !d.dropped_files.paths.is_empty();

            // Drop the native display lock before invoking user callbacks.
            drop(d);

            if !has_dropped_files {
                return NO;
            }

            if let Some(event_handler) = payload.context() {
                event_handler.files_dropped_event();
            }

            YES
        }
    }

    extern "C" fn flags_changed(this: &Object, _sel: Sel, event: ObjcId) {
        fn produce_event(
            payload: &mut MacosDisplay,
            keycode: crate::KeyCode,
            mods: crate::KeyMods,
            old_pressed: bool,
            new_pressed: bool,
        ) {
            if new_pressed ^ old_pressed {
                if new_pressed {
                    if let Some(event_handler) = payload.context() {
                        event_handler.key_down_event(keycode, mods, false);
                    }
                } else {
                    if let Some(event_handler) = payload.context() {
                        event_handler.key_up_event(keycode, mods);
                    }
                }
            }
        }

        let payload = get_window_payload(this);
        let mods = get_event_key_modifier(event);
        let flags: u64 = unsafe { msg_send![event, modifierFlags] };
        let new_modifiers = Modifiers::new(flags);

        produce_event(
            payload,
            crate::KeyCode::LeftShift,
            mods,
            payload.modifiers.left_shift,
            new_modifiers.left_shift,
        );
        produce_event(
            payload,
            crate::KeyCode::RightShift,
            mods,
            payload.modifiers.right_shift,
            new_modifiers.right_shift,
        );
        produce_event(
            payload,
            crate::KeyCode::LeftControl,
            mods,
            payload.modifiers.left_control,
            new_modifiers.left_control,
        );
        produce_event(
            payload,
            crate::KeyCode::RightControl,
            mods,
            payload.modifiers.right_control,
            new_modifiers.right_control,
        );
        produce_event(
            payload,
            crate::KeyCode::LeftSuper,
            mods,
            payload.modifiers.left_command,
            new_modifiers.left_command,
        );
        produce_event(
            payload,
            crate::KeyCode::RightSuper,
            mods,
            payload.modifiers.right_command,
            new_modifiers.right_command,
        );
        produce_event(
            payload,
            crate::KeyCode::LeftAlt,
            mods,
            payload.modifiers.left_alt,
            new_modifiers.left_alt,
        );
        produce_event(
            payload,
            crate::KeyCode::RightAlt,
            mods,
            payload.modifiers.right_alt,
            new_modifiers.right_alt,
        );

        payload.modifiers = new_modifiers;
    }

    decl.add_method(
        sel!(canBecomeKey),
        yes as extern "C" fn(&Object, Sel) -> BOOL,
    );
    decl.add_method(
        sel!(acceptsFirstResponder),
        yes as extern "C" fn(&Object, Sel) -> BOOL,
    );
    decl.add_method(sel!(isOpaque), yes as extern "C" fn(&Object, Sel) -> BOOL);
    decl.add_method(
        sel!(resetCursorRects),
        reset_cursor_rects as extern "C" fn(&Object, Sel),
    );
    decl.add_method(
        sel!(mouseMoved:),
        mouse_moved as extern "C" fn(&Object, Sel, ObjcId),
    );
    decl.add_method(
        sel!(mouseDragged:),
        mouse_moved as extern "C" fn(&Object, Sel, ObjcId),
    );
    decl.add_method(
        sel!(rightMouseDragged:),
        mouse_moved as extern "C" fn(&Object, Sel, ObjcId),
    );
    decl.add_method(
        sel!(otherMouseDragged:),
        mouse_moved as extern "C" fn(&Object, Sel, ObjcId),
    );
    decl.add_method(
        sel!(mouseDown:),
        mouse_down as extern "C" fn(&Object, Sel, ObjcId),
    );
    decl.add_method(
        sel!(mouseUp:),
        mouse_up as extern "C" fn(&Object, Sel, ObjcId),
    );
    decl.add_method(
        sel!(rightMouseDown:),
        right_mouse_down as extern "C" fn(&Object, Sel, ObjcId),
    );
    decl.add_method(
        sel!(rightMouseUp:),
        right_mouse_up as extern "C" fn(&Object, Sel, ObjcId),
    );
    decl.add_method(
        sel!(otherMouseDown:),
        other_mouse_down as extern "C" fn(&Object, Sel, ObjcId),
    );
    decl.add_method(
        sel!(otherMouseUp:),
        other_mouse_up as extern "C" fn(&Object, Sel, ObjcId),
    );
    decl.add_method(
        sel!(scrollWheel:),
        scroll_wheel as extern "C" fn(&Object, Sel, ObjcId),
    );
    decl.add_method(
        sel!(keyDown:),
        key_down as extern "C" fn(&Object, Sel, ObjcId),
    );
    decl.add_method(
        sel!(flagsChanged:),
        flags_changed as extern "C" fn(&Object, Sel, ObjcId),
    );
    decl.add_method(sel!(keyUp:), key_up as extern "C" fn(&Object, Sel, ObjcId));
    decl.add_method(
        sel!(draggingEntered:),
        dragging_entered as extern "C" fn(&Object, Sel, ObjcId) -> NSDragOperation,
    );
    decl.add_method(
        sel!(performDragOperation:),
        perform_drag_operation as extern "C" fn(&Object, Sel, ObjcId) -> BOOL,
    );
}

pub fn define_opengl_view_class() -> *const Class {
    extern "C" fn reshape(this: &Object, _sel: Sel) {
        let payload = get_window_payload(this);
        unsafe {
            if let Some((w, h)) = payload.update_dimensions() {
                if let Some(event_handler) = payload.context() {
                    event_handler.resize_event(w as _, h as _);
                }
            }
        }
    }

    extern "C" fn draw_rect(this: &Object, _sel: Sel, _: ObjcId) {
        // For opengl draw_rect called only during resize
        let payload = get_window_payload(this);
        unsafe {
            // Need this update_dimensions so it sets right dpi_scale at the beggining
            if let Some((w, h)) = payload.update_dimensions() {
                if let Some(event_handler) = payload.context() {
                    event_handler.resize_event(w as _, h as _);
                }
            }
            let current_runloop = msg_send_![class!(NSRunLoop), currentRunLoop];
            let current_mode: ObjcId = msg_send![current_runloop, currentMode];
            // Not checking name, assuming that this is NSEventTrackingRunLoopMode
            if current_mode != nil {
                perform_redraw(payload, AppleGfxApi::OpenGl, true);
            }
        }
    }

    // apparently, its impossible to use performSelectorOnMainThread
    // with primitive type argument, so the only way to pass
    // YES to setNeedsDisplay - send a no argument message
    // https://stackoverflow.com/questions/6120614/passing-primitives-through-performselectoronmainthread
    // It seems that the same thing applies to [NSTimer timerWithTimeInterval:...]
    extern "C" fn set_needs_display_hack(this: &Object, _: Sel) {
        unsafe {
            msg_send_![this, setNeedsDisplay: YES];
        }
    }

    let superclass = class!(NSView);
    let mut decl: ClassDecl = ClassDecl::new("RenderViewClass", superclass).unwrap();
    unsafe {
        decl.add_method(sel!(reshape), reshape as extern "C" fn(&Object, Sel));
        decl.add_method(
            sel!(drawRect:),
            draw_rect as extern "C" fn(&Object, Sel, ObjcId),
        );
        decl.add_method(
            sel!(setNeedsDisplayHack),
            set_needs_display_hack as extern "C" fn(&Object, Sel),
        );

        view_base_decl(&mut decl);
    }
    decl.add_ivar::<*mut c_void>("display_ptr");

    decl.register()
}

pub fn define_metal_view_class() -> *const Class {
    let superclass = class!(MTKView);
    let mut decl = ClassDecl::new("RenderViewClass", superclass).unwrap();
    decl.add_ivar::<*mut c_void>("display_ptr");

    extern "C" fn draw_rect(this: &Object, _sel: Sel, _: ObjcId) {
        let payload = get_window_payload(this);
        unsafe {
            // Per-frame refresh matching the OpenGL path — otherwise
            // dpi_scale stays at the startup 1.0 default on Retina.
            if let Some((w, h)) = payload.update_dimensions() {
                if let Some(event_handler) = payload.context() {
                    event_handler.resize_event(w as _, h as _);
                }
            }
            let current_runloop = msg_send_![class!(NSRunLoop), currentRunLoop];
            let current_mode: ObjcId = msg_send![current_runloop, currentMode];
            // Not checking name, assuming that this is NSEventTrackingRunLoopMode
            // For metal backend this is nil during regular draw_rect calls
            if current_mode != nil {
                perform_redraw(payload, AppleGfxApi::Metal, true);
            }
        }
    }

    unsafe {
        decl.add_method(
            sel!(drawRect:),
            draw_rect as extern "C" fn(&Object, Sel, ObjcId),
        );
        view_base_decl(&mut decl);
    }

    decl.register()
}

fn get_window_payload(this: &Object) -> &mut MacosDisplay {
    unsafe {
        let ptr: *mut c_void = *this.get_ivar("display_ptr");
        &mut *(ptr as *mut MacosDisplay)
    }
}

unsafe fn create_metal_view(_: &mut MacosDisplay, sample_count: i32, _: bool) -> ObjcId {
    let mtl_device_obj = MTLCreateSystemDefaultDevice();
    let view_class = define_metal_view_class();
    let view: ObjcId = msg_send![view_class, alloc];
    let view: ObjcId = msg_send![view, init];

    let () = msg_send![view, setDevice: mtl_device_obj];
    let () = msg_send![view, setColorPixelFormat: MTLPixelFormat::BGRA8Unorm];
    // No depth buffer, as on iOS: every pipeline takes the view's depth
    // format, and render targets have none, so a depth buffer here would
    // fail every offscreen pass.
    let () = msg_send![view, setSampleCount: sample_count as u64];
    // Lets the screen be read back, as `screen_read_pixels` does.
    let () = msg_send![view, setFramebufferOnly: NO];
    let () = msg_send![view, setPaused: true];

    view
}

#[allow(clippy::vec_init_then_push)]
unsafe fn create_opengl_view(
    display: &mut MacosDisplay,
    sample_count: i32,
    high_dpi: bool,
) -> ObjcId {
    use NSOpenGLPixelFormatAttribute::*;

    let mut attrs: Vec<u32> = vec![];

    attrs.push(NSOpenGLPFAAccelerated as _);
    attrs.push(NSOpenGLPFADoubleBuffer as _);
    attrs.push(NSOpenGLPFAOpenGLProfile as _);
    attrs.push(NSOpenGLPFAOpenGLProfiles::NSOpenGLProfileVersion3_2Core as _);
    attrs.push(NSOpenGLPFAColorSize as _);
    attrs.push(24);
    attrs.push(NSOpenGLPFAAlphaSize as _);
    attrs.push(8);
    attrs.push(NSOpenGLPFADepthSize as _);
    attrs.push(24);
    attrs.push(NSOpenGLPFAStencilSize as _);
    attrs.push(8);
    if sample_count > 1 {
        attrs.push(NSOpenGLPFAMultisample as _);
        attrs.push(NSOpenGLPFASampleBuffers as _);
        attrs.push(1 as _);
        attrs.push(NSOpenGLPFASamples as _);
        attrs.push(sample_count as _);
    } else {
        attrs.push(NSOpenGLPFASampleBuffers as _);
        attrs.push(0);
    }
    attrs.push(0);

    let glpixelformat_obj = msg_send_![class!(NSOpenGLPixelFormat), alloc];
    let glpixelformat_obj = msg_send_![glpixelformat_obj, initWithAttributes: attrs.as_ptr()];
    assert!(!glpixelformat_obj.is_null());

    let view_class = define_opengl_view_class();
    let view: ObjcId = msg_send![view_class, alloc];
    let view: ObjcId = msg_send![view, init];

    let gl_context = msg_send_![class!(NSOpenGLContext), alloc];

    display.gl_context = msg_send![gl_context, initWithFormat: glpixelformat_obj shareContext: nil];

    // Set the swap interval to 0 to disable vsync, because we're using CVDisplayLink for frame pacing
    // and we don't want to have an extra vsync delay on top of that.
    let mut swap_interval = 0;
    let () = msg_send![display.gl_context,
                setValues:&mut swap_interval
                forParameter:NSOpenGLContextParameterSwapInterval];

    if high_dpi {
        let () = msg_send![view, setWantsBestResolutionOpenGLSurface: YES];
    } else {
        let () = msg_send![view, setWantsBestResolutionOpenGLSurface: NO];
    }

    view
}

struct MacosClipboard;
impl crate::native::Clipboard for MacosClipboard {
    fn get(&mut self) -> Option<String> {
        None
    }
    fn set(&mut self, _data: &str) {}
}

struct FrameSignal {
    refreshes: Mutex<Refreshes>,
    cond: Condvar,
    /// The display's refresh rate in hertz, as `f64` bits; 0 while unknown.
    refresh_rate: AtomicU64,
}

#[derive(Default)]
struct Refreshes {
    /// Display link callbacks so far.
    count: u64,
    /// The count the waiting main loop wakes at.
    wake_at: u64,
    /// When the latest refresh is shown, in seconds on the link's video
    /// clock.
    output: f64,
}

extern "C" fn display_link_frame_ready_callback(
    _display_link: CVDisplayLinkRef,
    now: *const CVTimeStamp,
    output_time: *const CVTimeStamp,
    _flags_in: CVOptionFlags,
    _flags_out: *mut CVOptionFlags,
    display_link_context: *mut c_void,
) -> i32 {
    unsafe {
        let frame_signal = &*(display_link_context as *const FrameSignal);
        if let Some(now) = now.as_ref() {
            if now.video_time_scale > 0 && now.video_refresh_period > 0 {
                let hz = now.video_time_scale as f64 / now.video_refresh_period as f64;
                frame_signal
                    .refresh_rate
                    .store(hz.to_bits(), Ordering::Relaxed);
            }
        }
        if let Ok(mut refreshes) = frame_signal.refreshes.lock() {
            refreshes.count += 1;
            if let Some(output) = output_time.as_ref() {
                if output.video_time_scale > 0 {
                    refreshes.output = output.video_time as f64 / output.video_time_scale as f64;
                }
            }
            if refreshes.count == refreshes.wake_at {
                frame_signal.cond.notify_one();
            }
        }
    }
    0
}

struct FramePacer {
    display_link: CVDisplayLinkRef,
    frame_signal: Box<FrameSignal>,
    /// The refresh count the last wait returned at.
    last: u64,
    /// When the refresh the last wait returned at is shown; `None` until a
    /// wait returns, and again after the link moves to another display or
    /// a frame draws outside the main loop.
    last_output: Option<f64>,
}

/// The view's display link fires so far.
static LINK_FIRES: AtomicU64 = AtomicU64::new(0);
/// The `targetTimestamp` of the link's latest fire, as `f64` bits.
static LINK_TARGET: AtomicU64 = AtomicU64::new(0);
/// `data1` of the event the link posts to wake the main loop.
const LINK_WAKE: i64 = 0x4146_5452;

/// Paces frames from the view's own `CADisplayLink` (macOS 14), pinned to the
/// rate the frame interval asks for, as the iOS backend does. A link tells
/// the system the rate the app means to draw at; without one, a fullscreen
/// window presenting as fast as it can was seen to settle for seconds at a
/// time into showing every other frame twice.
struct LinkPacer {
    link: ObjcId,
    /// The target timestamp of the last frame the loop drew.
    last_target: Option<f64>,
    /// The rate the link is pinned to, once pinned.
    rate: Option<f32>,
    /// `LINK_FIRES` when the last frame began.
    last_fire: u64,
}

fn define_link_target_class() -> *const Class {
    let superclass = class!(NSObject);
    let mut decl = ClassDecl::new("AftermineLinkTarget", superclass).unwrap();
    extern "C" fn step(_: &Object, _: Sel, link: ObjcId) {
        // The loop around the wait drains no pool, so the event made here
        // goes with this one.
        objc::rc::autoreleasepool(|| unsafe {
            let target: f64 = msg_send![link, targetTimestamp];
            LINK_TARGET.store(target.to_bits(), Ordering::Relaxed);
            LINK_FIRES.fetch_add(1, Ordering::Relaxed);
            // The main loop waits inside `nextEventMatchingMask:`, which only
            // returns for an event.
            let event: ObjcId = msg_send![class!(NSEvent),
                otherEventWithType: NSEventType::NSApplicationDefined as u64
                location: NSPoint { x: 0., y: 0. }
                modifierFlags: 0u64
                timestamp: 0.0f64
                windowNumber: 0i64
                context: nil
                subtype: 0i16
                data1: LINK_WAKE
                data2: 0i64];
            let app: ObjcId = msg_send![class!(NSApplication), sharedApplication];
            let () = msg_send![app, postEvent: event atStart: NO];
        })
    }
    unsafe {
        decl.add_method(sel!(step:), step as extern "C" fn(&Object, Sel, ObjcId));
    }
    decl.register()
}

impl LinkPacer {
    fn new(view: ObjcId) -> Option<Self> {
        unsafe {
            let offered: BOOL =
                msg_send![view, respondsToSelector: sel!(displayLinkWithTarget:selector:)];
            if offered == NO {
                return None;
            }
            let target: ObjcId = msg_send![define_link_target_class(), new];
            let link: ObjcId = msg_send![view, displayLinkWithTarget: target selector: sel!(step:)];
            if link.is_null() {
                return None;
            }
            let () = msg_send![link, retain];
            let run_loop: ObjcId = msg_send![class!(NSRunLoop), currentRunLoop];
            let () = msg_send![link, addToRunLoop: run_loop forMode: NSRunLoopCommonModes];
            Some(Self {
                link,
                last_target: None,
                rate: None,
                last_fire: 0,
            })
        }
    }

    /// Pins the link to the display's full `hz`. A frame interval above 1
    /// skips fires instead: a link pinned below the refresh was seen to keep
    /// firing at it.
    fn pin(&mut self, hz: f64) {
        let rate = hz as f32;
        if self.rate == Some(rate) {
            return;
        }
        self.rate = Some(rate);
        let range = CAFrameRateRange {
            minimum: rate,
            maximum: rate,
            preferred: rate,
        };
        unsafe {
            msg_send_![self.link, setPreferredFrameRateRange: range];
        }
    }
}

/// The display `window` is on, if it is on one.
fn window_display_id(window: ObjcId) -> Option<u32> {
    unsafe {
        let screen: ObjcId = msg_send![window, screen];
        if screen.is_null() {
            return None;
        }
        let description: ObjcId = msg_send![screen, deviceDescription];
        let number: ObjcId =
            msg_send![description, objectForKey: str_to_nsstring("NSScreenNumber")];
        if number.is_null() {
            return None;
        }
        Some(msg_send![number, unsignedIntValue])
    }
}

impl FramePacer {
    fn new(display_id: u32) -> Option<Self> {
        unsafe {
            let mut display_link: CVDisplayLinkRef = std::ptr::null_mut();
            if CVDisplayLinkCreateWithCGDisplay(display_id, &mut display_link as *mut _) != 0
                || display_link.is_null()
            {
                return None;
            }

            let frame_signal = Box::new(FrameSignal {
                refreshes: Mutex::new(Refreshes::default()),
                cond: Condvar::new(),
                refresh_rate: AtomicU64::new(0),
            });

            if CVDisplayLinkSetOutputCallback(
                display_link,
                display_link_frame_ready_callback,
                (&*frame_signal as *const FrameSignal) as *mut c_void,
            ) != 0
            {
                CVDisplayLinkRelease(display_link);
                return None;
            }

            let pacer = Self {
                display_link,
                frame_signal,
                last: 0,
                last_output: None,
            };

            if CVDisplayLinkStart(display_link) != 0 {
                return None;
            }

            Some(pacer)
        }
    }

    fn set_display(&mut self, display_id: u32) {
        self.last_output = None;
        unsafe {
            let _ = CVDisplayLinkSetCurrentCGDisplay(self.display_link, display_id);
        }
    }

    /// Waits until `interval` refreshes have passed since the last wait
    /// returned, or for `timeout` per refresh if the link stalls. Returns
    /// the display time since the refresh the last wait returned at; see
    /// `display_delta`.
    fn wait_next_frame(&mut self, interval: u32, timeout: Duration) -> Option<f64> {
        let target = self.last + u64::from(interval);
        let mut refreshes = self.frame_signal.refreshes.lock().unwrap();
        if refreshes.count < target {
            refreshes.wake_at = target;
            refreshes = self
                .frame_signal
                .cond
                .wait_timeout_while(refreshes, timeout * interval, |refreshes| {
                    refreshes.count < target
                })
                .unwrap()
                .0;
        }
        self.last = refreshes.count;
        let output = refreshes.output;
        let delta = crate::native::display_delta(self.last_output, output);
        self.last_output = Some(output);
        delta
    }

    fn refresh_rate(&self) -> Option<f64> {
        let hz = f64::from_bits(self.frame_signal.refresh_rate.load(Ordering::Relaxed));
        (hz > 0.).then_some(hz)
    }
}

impl Drop for FramePacer {
    fn drop(&mut self) {
        unsafe {
            if !self.display_link.is_null() {
                let _ = CVDisplayLinkStop(self.display_link);
                CVDisplayLinkRelease(self.display_link);
            }
        }
    }
}

unsafe extern "C" fn release_data(info: *mut c_void, _: *const c_void, _: usize) {
    drop(Box::from_raw(info as *mut &[u8]));
}

unsafe fn set_icon(ns_app: ObjcId, icon: &Icon) {
    let width = 64_usize;
    let height = 64_usize;
    let colors = &icon.big[..];
    let rgb = CGColorSpaceCreateDeviceRGB();
    let bits_per_component: usize = 8; // number of bits in UInt8
    let bits_per_pixel = 4 * bits_per_component; // ARGB uses 4 components
    let bytes_per_row = width * 4; // bitsPerRow / 8

    let data = colors.as_ptr();
    let size = colors.len();
    let boxed = Box::new(colors);
    let info = Box::into_raw(boxed);
    let provider = CGDataProviderCreateWithData(info as *mut c_void, data, size, release_data);
    let image = CGImageCreate(
        width,
        height,
        bits_per_component,
        bits_per_pixel,
        bytes_per_row,
        rgb,
        kCGBitmapByteOrderDefault | kCGImageAlphaLast,
        provider,
        std::ptr::null(),
        false,
        kCGRenderingIntentDefault,
    );

    let size = NSSize {
        width: width as f64,
        height: height as f64,
    };
    let ns_image: ObjcId = msg_send![class!(NSImage), alloc];
    let () = msg_send![ns_image, initWithCGImage: image size: size];

    let () = msg_send![ns_app, setApplicationIconImage: ns_image];
    CGDataProviderRelease(provider);
    CGColorSpaceRelease(rgb);
    CGImageRelease(image);
}

/// Initialize the system menu bar for this application
/// - ns_app: This NSApplication
unsafe fn initialize_menu_bar(ns_app: ObjcId) {
    // Adapted from Winit `menu::initialize`

    // System menu bar
    let menu_bar = msg_send_![class!(NSMenu), new];
    // Entry for the app menu dropdown in the menu bar
    let app_menu_item = msg_send_![class!(NSMenuItem), new];
    let app_menu = msg_send_![class!(NSMenu), new];

    // Hook up the menu components to the application
    msg_send_![app_menu_item, setSubmenu: app_menu];
    msg_send_![menu_bar, addItem: app_menu_item];
    msg_send_![ns_app, setMainMenu: menu_bar];

    // Add quit menu entry with shortcut command-q
    // It uses NSRunningApplication.localizedName, which will try to use the localized name,
    //  and will go through a chain of fallbacks based on what name strings are set in
    //  the Application bundle files, ending with the executable name.
    let running_application = msg_send_![class!(NSRunningApplication), currentApplication];
    let application_name = msg_send_![running_application, localizedName];
    let quit_item_title =
        str_to_nsstring(&format!("Quit {}", nsstring_to_string(application_name)));
    let quit_item = msg_send_![class!(NSMenuItem), alloc];
    let quit_item = msg_send_![
        quit_item,
        initWithTitle: quit_item_title
        action: sel!(terminate:)
        keyEquivalent: str_to_nsstring("q")
    ];
    msg_send_![app_menu, addItem: quit_item];
}

unsafe fn perform_redraw(
    display: &mut MacosDisplay,
    apple_gfx_api: AppleGfxApi,
    in_draw_rect: bool,
) {
    if display.event_handler.is_none() {
        let f = display.f.take().unwrap();
        display.event_handler = Some(f());
    }

    // A frame drawn while AppKit tracks an event runs outside the paced
    // loop: wall time covers it, and the loop's next frame starts afresh.
    if in_draw_rect {
        native_display().lock().unwrap().display_frame_time = None;
        if let Some(frame_pacer) = display.frame_pacer.as_mut() {
            frame_pacer.last_output = None;
        }
        if let Some(link_pacer) = display.link_pacer.as_mut() {
            link_pacer.last_target = None;
        }
    }

    let mut updated = false;

    if let Some(event_handler) = display.context() {
        event_handler.update();
        event_handler.draw();
        updated = true;
    }
    if updated {
        display.update_requested = false;
    }

    {
        let d = native_display().lock().unwrap();
        if d.quit_requested || d.quit_ordered {
            drop(d);
            let () = msg_send![display.window, performClose: nil];
        }
    }
    unsafe {
        // reduce CPU usage hen window is in background
        if display.occluded {
            let now = Instant::now();
            let framerate = 60.0;
            let period = (1.0 / framerate * 1000.) as u64;

            match Duration::from_millis(period).checked_sub(now - display.last_paint_start_time) {
                Some(delay) => {
                    std::thread::sleep(delay);
                }
                None => {
                    display.last_paint_start_time = now;
                }
            }
        }
        match apple_gfx_api {
            AppleGfxApi::OpenGl => {
                msg_send_!(display.gl_context, flushBuffer);
            }
            AppleGfxApi::Metal => {
                if !in_draw_rect {
                    msg_send_!(display.view, draw);
                }
            }
        };
    }
}

/// How often to retry creating the display link while there is none, as
/// when the window was on no display.
const PACER_RETRY: Duration = Duration::from_secs(1);

pub unsafe fn run<F>(conf: crate::conf::Conf, f: F)
where
    F: 'static + FnOnce() -> Box<dyn EventHandler>,
{
    let (tx, rx) = std::sync::mpsc::channel();
    let clipboard = Box::new(MacosClipboard);
    crate::set_display(NativeDisplayData {
        high_dpi: conf.high_dpi,
        gfx_api: conf.platform.apple_gfx_api,
        metal_frames_in_flight: conf.platform.metal_frames_in_flight,
        blocking_event_loop: conf.platform.blocking_event_loop,
        ..NativeDisplayData::new(conf.window_width, conf.window_height, tx, clipboard)
    });

    let mut display = MacosDisplay {
        view: std::ptr::null_mut(),
        window: std::ptr::null_mut(),
        gl_context: std::ptr::null_mut(),
        fullscreen: false,
        occluded: false,
        cursor_shown: true,
        current_cursor: CursorIcon::Default,
        cursor_grabbed: false,
        cursors: HashMap::new(),
        gfx_api: conf.platform.apple_gfx_api,
        f: Some(Box::new(f)),
        event_handler: None,
        native_requests: rx,
        modifiers: Modifiers::default(),
        update_requested: true,
        last_paint_start_time: Instant::now(),
        blocking_event_loop: conf.platform.blocking_event_loop,
        frame_pacer: None,
        link_pacer: None,
        frame_interval: 1,
    };

    let app_delegate_class = define_app_delegate();
    let app_delegate_instance: ObjcId = msg_send![app_delegate_class, new];
    (*app_delegate_instance).set_ivar("activated", false);

    let ns_app: ObjcId = msg_send![class!(NSApplication), sharedApplication];
    let () = msg_send![ns_app, setDelegate: app_delegate_instance];
    let () = msg_send![
        ns_app,
        setActivationPolicy: NSApplicationActivationPolicy::NSApplicationActivationPolicyRegular
            as i64
    ];

    if let Some(icon) = &conf.icon {
        set_icon(ns_app, icon);
    }

    initialize_menu_bar(ns_app);

    let mut window_masks = NSWindowStyleMask::NSTitledWindowMask as u64
        | NSWindowStyleMask::NSClosableWindowMask as u64
        | NSWindowStyleMask::NSMiniaturizableWindowMask as u64;

    if conf.window_resizable {
        window_masks |= NSWindowStyleMask::NSResizableWindowMask as u64;
    }

    let window_frame = NSRect {
        origin: NSPoint { x: 0., y: 0. },
        size: NSSize {
            width: conf.window_width as f64,
            height: conf.window_height as f64,
        },
    };

    let window: ObjcId = msg_send![class!(NSWindow), alloc];
    let window: ObjcId = msg_send![
        window,
        initWithContentRect: window_frame
        styleMask: window_masks
        backing: NSBackingStoreType::NSBackingStoreBuffered as u64
        defer: NO
    ];
    assert!(!window.is_null());

    let window_delegate_class = define_cocoa_window_delegate();
    let window_delegate: ObjcId = msg_send![window_delegate_class, new];
    let () = msg_send![window, setDelegate: window_delegate];

    (*window_delegate).set_ivar("display_ptr", &mut display as *mut _ as *mut c_void);

    let title = str_to_nsstring(&conf.window_title);
    //let () = msg_send![window, setReleasedWhenClosed: NO];
    let () = msg_send![window, setTitle: title];

    let view = match conf.platform.apple_gfx_api {
        AppleGfxApi::OpenGl => create_opengl_view(&mut display, conf.sample_count, conf.high_dpi),
        AppleGfxApi::Metal => create_metal_view(&mut display, conf.sample_count, conf.high_dpi),
    };
    {
        let mut d = native_display().lock().unwrap();
        d.view = view;
    }
    (*view).set_ivar("display_ptr", &mut display as *mut _ as *mut c_void);

    // Tell the view to accept file drops. Without this, dragging files onto the window will do nothing.
    let dragged_types: ObjcId =
        msg_send![class!(NSArray), arrayWithObject: NSPasteboardTypeFileURL];
    let () = msg_send![view, registerForDraggedTypes: dragged_types];

    display.window = window;
    display.view = view;

    // cannot place it to create_opengl_view, because it should be called after setContentView
    if conf.platform.apple_gfx_api == AppleGfxApi::OpenGl {
        msg_send_![display.gl_context, setView:view];
        msg_send_![display.gl_context, makeCurrentContext];

        gl::load_gl_funcs(|proc| {
            let name = std::ffi::CString::new(proc).unwrap();

            get_proc_address(name.as_ptr() as _)
        });
    }

    let () = msg_send![window, setContentView: view];
    let () = msg_send![window, makeFirstResponder: view];

    let _ = display.update_dimensions();

    assert!(!view.is_null());

    let () = msg_send![window, center];
    let () = msg_send![window, setAcceptsMouseMovedEvents: YES];

    if conf.fullscreen {
        let () = msg_send![window, toggleFullScreen: nil];
    }

    msg_send_![window, orderFront: nil];
    let () = msg_send![window, makeKeyAndOrderFront: nil];

    let () = msg_send![ns_app, finishLaunching];

    // Found this here: https://github.com/kovidgoyal/kitty/issues/6341#issuecomment-1578348104
    let current_runloop = msg_send_![class!(NSRunLoop), currentRunLoop];
    let timer = match conf.platform.apple_gfx_api {
        AppleGfxApi::OpenGl => msg_send_![class!(NSTimer), timerWithTimeInterval:0.016 // ~60FPS
                                                           target:view
                                                           selector:sel!(setNeedsDisplayHack)
                                                           userInfo:nil
                                                           repeats:YES],
        AppleGfxApi::Metal => msg_send_![class!(NSTimer), timerWithTimeInterval:0.016 // ~60FPS
                                                          target:view
                                                          selector:sel!(draw)
                                                          userInfo:nil
                                                          repeats:YES],
    };
    msg_send_![current_runloop, addTimer:timer forMode:NSEventTrackingRunLoopMode];

    // Basically reimplementing msg_send![ns_app, run] here
    let distant_future: ObjcId = msg_send![class!(NSDate), distantFuture];
    let distant_past: ObjcId = msg_send![class!(NSDate), distantPast];
    display.follow_display();
    // A blocking loop waits for events alone; a link would wake it on every
    // refresh.
    if !conf.platform.blocking_event_loop {
        display.link_pacer = LinkPacer::new(display.view);
    }
    let mut next_pacer_attempt = Instant::now() + PACER_RETRY;
    let mut done = false;
    while !(done || crate::native_display().lock().unwrap().quit_ordered) {

        // Before the wait, so a new frame interval paces the wait it asks for.
        while let Ok(request) = display.native_requests.try_recv() {
            display.process_request(request);
        }

        // Wait at the top for just in time rendering
        let hz = display.frame_pacer.as_ref().and_then(FramePacer::refresh_rate);
        let display_frame_time = if let (Some(link), Some(hz)) = (display.link_pacer.as_mut(), hz) {
            link.pin(hz);
            let wanted = link.last_fire + u64::from(display.frame_interval.max(1));
            let deadline = Instant::now() + Duration::from_millis(50) * display.frame_interval.max(1);
            while LINK_FIRES.load(Ordering::Acquire) < wanted && Instant::now() < deadline {
                // Dequeued events are autoreleased, and arrive once a refresh.
                objc::rc::autoreleasepool(|| {
                    let until: ObjcId = msg_send![class!(NSDate), dateWithTimeIntervalSinceNow: 0.05f64];
                    let event: ObjcId = msg_send![ns_app, nextEventMatchingMask: NSEventMask::NSAnyEventMask untilDate: until inMode:NSDefaultRunLoopMode dequeue:YES];
                    if event.is_null() {
                        return;
                    }
                    let kind: u64 = msg_send![event, type];
                    if kind == NSEventType::NSApplicationDefined as u64 {
                        let data: i64 = msg_send![event, data1];
                        if data == LINK_WAKE {
                            return;
                        }
                    }
                    display.generate_swallowed_key_events(event);
                    let () = msg_send![ns_app, sendEvent: event];
                });
            }
            let target = f64::from_bits(LINK_TARGET.load(Ordering::Relaxed));
            let link = display.link_pacer.as_mut().unwrap();
            link.last_fire = LINK_FIRES.load(Ordering::Acquire);
            let delta = crate::native::display_delta(link.last_target, target);
            link.last_target = Some(target);
            delta
        } else {
            match display.frame_pacer.as_mut() {
                Some(frame_pacer) => {
                    frame_pacer.wait_next_frame(display.frame_interval, Duration::from_millis(50))
                }
                None if Instant::now() >= next_pacer_attempt => {
                    display.follow_display();
                    next_pacer_attempt = Instant::now() + PACER_RETRY;
                    None
                }
                None => None,
            }
        };

        {
            let mut d = native_display().lock().unwrap();
            d.refresh_rate = display
                .frame_pacer
                .as_ref()
                .and_then(FramePacer::refresh_rate);
            d.display_frame_time = display_frame_time;
            // In fullscreen the window's frames go straight to the display,
            // which, given frames as fast as they come, was seen to settle for
            // seconds into showing every other one twice. Presenting each at
            // the time its link fire aims for keeps them a refresh apart.
            // Through the compositor, in a window, the same targets made the
            // frame rate worse, so a window presents as frames are ready.
            let style: u64 = msg_send![display.window, styleMask];
            let fullscreen = style & NSWindowStyleMask::NSFullScreenWindowMask as u64 != 0;
            d.present_at = display
                .link_pacer
                .as_ref()
                .filter(|_| fullscreen)
                .and_then(|link| link.last_target);
            d.present_min_duration = match (display.frame_interval, d.refresh_rate) {
                (interval, Some(hz)) if interval > 1 => Some(f64::from(interval) / hz),
                _ => None,
            };
            if d.quit_requested || d.quit_ordered {
                done = true;
            }
        }

        let block_on_wait = conf.platform.blocking_event_loop && !display.update_requested;
        if block_on_wait {
            let event: ObjcId = msg_send![ns_app, nextEventMatchingMask: NSEventMask::NSAnyEventMask untilDate: distant_future inMode:NSDefaultRunLoopMode dequeue:YES];

            if event != nil {
                display.generate_swallowed_key_events(event);
            }

            let () = msg_send![ns_app, sendEvent:event];
        } else {
            loop {
                let event: ObjcId = msg_send![ns_app, nextEventMatchingMask: NSEventMask::NSAnyEventMask untilDate: distant_past inMode:NSDefaultRunLoopMode dequeue:YES];
                if event == nil {
                    break;
                }
                display.generate_swallowed_key_events(event);

                let () = msg_send![ns_app, sendEvent:event];
            }
        }

        if !conf.platform.blocking_event_loop || display.update_requested {
            // Metal hands out autoreleased command buffers, encoders and
            // descriptors every frame, and this loop runs outside any
            // pool that would drain them.
            objc::rc::autoreleasepool(|| {
                perform_redraw(&mut display, conf.platform.apple_gfx_api, false);
            });
        }

    }
}
