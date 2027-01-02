//! Live `z-graphics` window runner, event queue, and C callback trampolines.
//!
//! - [`WindowConfig`], [`WindowEvent`], [`WindowEventQueue`], and the XKB keysym
//!   constants compile without `link-zgraphics` so callback round-trips can be
//!   unit-tested headlessly.
//! - [`ZgWindowRunner`] (behind `#[cfg(feature = "link-zgraphics")]`) owns the
//!   `z-graphics` window/surface/shaders/pipeline lifetime and obeys the
//!   parent-outlives-children drop order.

use crate::runtime::{KeyEvent, UiInputState};
use std::ffi::c_void;
use std::sync::atomic::{AtomicPtr, Ordering};

/// XKB keysym constants for text editing and navigation keys.
pub const XKB_KEY_BACKSPACE: u32 = 0xff08;
pub const XKB_KEY_RETURN: u32 = 0xff0d;
pub const XKB_KEY_ESCAPE: u32 = 0xff1b;
pub const XKB_KEY_HOME: u32 = 0xff50;
pub const XKB_KEY_LEFT: u32 = 0xff51;
pub const XKB_KEY_RIGHT: u32 = 0xff53;
pub const XKB_KEY_END: u32 = 0xff57;
pub const XKB_KEY_DELETE: u32 = 0xffff;

/// Tracks soft-keyboard (IME) visibility and only fires requests on transitions.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ImeVisibilityTracker {
    visible: bool,
    transitions: u64,
}

impl ImeVisibilityTracker {
    pub const fn new() -> Self {
        Self {
            visible: false,
            transitions: 0,
        }
    }

    pub const fn is_visible(&self) -> bool {
        self.visible
    }

    pub const fn transition_count(&self) -> u64 {
        self.transitions
    }

    /// Updates desired IME visibility, returning `Some(focused)` only on transitions.
    pub fn sync_ime_visibility(&mut self, focused: bool) -> Option<bool> {
        if self.visible == focused {
            return None;
        }
        self.visible = focused;
        self.transitions += 1;
        Some(focused)
    }
}

/// Configuration for creating a `z-graphics` window and UI renderer.
#[derive(Clone, Debug, PartialEq)]
pub struct WindowConfig {
    pub title: String,
    pub width: u32,
    pub height: u32,
    pub vsync: bool,
    pub clear_rgba: [f32; 4],
    pub initial_vertex_capacity: usize,
}

impl Default for WindowConfig {
    fn default() -> Self {
        Self {
            title: String::from("Auralis"),
            width: 1280,
            height: 720,
            vsync: true,
            clear_rgba: [0.06, 0.07, 0.09, 1.0],
            initial_vertex_capacity: 16_384,
        }
    }
}

/// Platform/window events collected during `ZG_PollEvents`.
#[derive(Clone, Debug, PartialEq)]
pub enum WindowEvent {
    PointerMove {
        x: f32,
        y: f32,
    },
    PointerButton {
        x: f32,
        y: f32,
        button: u32,
        pressed: bool,
    },
    Scroll {
        dx: f32,
        dy: f32,
    },
    Key {
        scancode: u32,
        keysym: u32,
        pressed: bool,
        modifiers: u32,
    },
    TextInput(String),
    Resize {
        width: u32,
        height: u32,
    },
}

/// Queue fed by `z-graphics` C callbacks and drained once per frame.
#[derive(Clone, Debug, Default)]
pub struct WindowEventQueue {
    events: Vec<WindowEvent>,
}

impl WindowEventQueue {
    pub fn new() -> Self {
        Self { events: Vec::new() }
    }

    pub fn push(&mut self, event: WindowEvent) {
        self.events.push(event);
    }

    pub fn len(&self) -> usize {
        self.events.len()
    }

    pub fn is_empty(&self) -> bool {
        self.events.is_empty()
    }

    pub fn clear(&mut self) {
        self.events.clear();
    }

    pub fn as_slice(&self) -> &[WindowEvent] {
        &self.events
    }

    pub fn drain_events(&mut self) -> Vec<WindowEvent> {
        std::mem::take(&mut self.events)
    }

    /// Drains queued events, applying pointer and scroll updates to the
    /// existing fields of [`UiInputState`], and returns all drained events so
    /// the caller can process `Key`, `TextInput`, and `Resize`.
    pub fn drain_into_input(&mut self, input: &mut UiInputState) -> Vec<WindowEvent> {
        input.clear_frame_deltas();

        let drained = self.drain_events();
        for ev in &drained {
            match ev {
                WindowEvent::PointerMove { x, y } => {
                    input.pointer_x = *x;
                    input.pointer_y = *y;
                }
                WindowEvent::PointerButton {
                    x,
                    y,
                    button: _,
                    pressed,
                } => {
                    input.pointer_x = *x;
                    input.pointer_y = *y;
                    if *pressed {
                        input.pointer_down = true;
                        input.pointer_just_pressed = true;
                    } else {
                        input.pointer_down = false;
                        input.pointer_just_released = true;
                    }
                }
                WindowEvent::Scroll { dy, .. } => {
                    input.scroll_delta_y += *dy;
                }
                WindowEvent::Key {
                    scancode,
                    keysym,
                    pressed,
                    modifiers,
                } => {
                    input.key_events.push(KeyEvent {
                        scancode: *scancode,
                        keysym: *keysym,
                        pressed: *pressed,
                        modifiers: *modifiers,
                    });
                }
                WindowEvent::TextInput(text) => {
                    input.text_input.push_str(text);
                }
                WindowEvent::Resize { .. } => {}
            }
        }
        drained
    }
}

/// Global target queue for `ZG_SetPointerCallback` / `ZG_SetScrollCallback`,
/// which do not carry a `user_data` pointer in the `z-graphics` C ABI.
static GLOBAL_EVENT_QUEUE: AtomicPtr<WindowEventQueue> = AtomicPtr::new(std::ptr::null_mut());

/// Installs the global event queue pointer used by pointer and scroll trampolines.
///
/// # Safety
/// `queue` must remain valid and uniquely accessed on the event-polling thread
/// until [`clear_global_event_queue`] is called or a replacement pointer is set.
pub unsafe fn install_global_event_queue(queue: *mut WindowEventQueue) {
    GLOBAL_EVENT_QUEUE.store(queue, Ordering::SeqCst);
}

/// Clears the global event queue pointer so subsequent callbacks become no-ops.
pub fn clear_global_event_queue() {
    GLOBAL_EVENT_QUEUE.store(std::ptr::null_mut(), Ordering::SeqCst);
}

/// `ZG_SetTextInputCallback` C trampoline.
///
/// # Safety
/// `user_data` must be null or point to a valid [`WindowEventQueue`], and if
/// `len > 0`, `text` must be valid for reads of `len` bytes.
pub unsafe extern "C" fn zg_text_input_trampoline(
    text: *const u8,
    len: u32,
    user_data: *mut c_void,
) {
    if user_data.is_null() || text.is_null() || len == 0 {
        return;
    }
    let slice = std::slice::from_raw_parts(text, len as usize);
    let s = String::from_utf8_lossy(slice).into_owned();
    let queue = &mut *(user_data as *mut WindowEventQueue);
    queue.push(WindowEvent::TextInput(s));
}

/// `ZG_SetKeyExCallback` C trampoline.
///
/// # Safety
/// `user_data` must be null or point to a valid [`WindowEventQueue`].
pub unsafe extern "C" fn zg_key_ex_trampoline(
    scancode: u32,
    keysym: u32,
    state: u32,
    modifiers: u32,
    user_data: *mut c_void,
) {
    if user_data.is_null() {
        return;
    }
    let queue = &mut *(user_data as *mut WindowEventQueue);
    queue.push(WindowEvent::Key {
        scancode,
        keysym,
        pressed: state != 0,
        modifiers,
    });
}

/// `ZG_SetPointerCallback` C trampoline forwarding into `GLOBAL_EVENT_QUEUE`.
///
/// Matches `z-graphics` `ZG_SetPointerCallback`:
/// `(event_type: u32, x: f32, y: f32, button: u32, state: u32)` where
/// `event_type == 0` is motion, `1` is button press, and `2` is button release.
///
/// # Safety
/// If a global queue is installed, it must be valid and exclusively accessed on
/// the thread invoking this callback.
pub unsafe extern "C" fn zg_pointer_trampoline(
    event_type: u32,
    x: f32,
    y: f32,
    button: u32,
    state: u32,
) {
    let ptr = GLOBAL_EVENT_QUEUE.load(Ordering::SeqCst);
    if ptr.is_null() {
        return;
    }
    let queue = &mut *ptr;
    if event_type == 0 {
        queue.push(WindowEvent::PointerMove { x, y });
    } else {
        let pressed = match event_type {
            1 => true,
            2 => false,
            _ => state != 0,
        };
        queue.push(WindowEvent::PointerButton {
            x,
            y,
            button,
            pressed,
        });
    }
}

/// `ZG_SetScrollCallback` C trampoline forwarding into `GLOBAL_EVENT_QUEUE`.
///
/// Matches `z-graphics` `ZG_SetScrollCallback`:
/// `(x: f32, y: f32, dx: f64, dy: f64, source: u32, time_ms: u32, is_stop: u32)`.
///
/// # Safety
/// If a global queue is installed, it must be valid and exclusively accessed on
/// the thread invoking this callback.
pub unsafe extern "C" fn zg_scroll_trampoline(
    _x: f32,
    _y: f32,
    dx: f64,
    dy: f64,
    _source: u32,
    _time_ms: u32,
    _is_stop: u32,
) {
    let ptr = GLOBAL_EVENT_QUEUE.load(Ordering::SeqCst);
    if ptr.is_null() {
        return;
    }
    if dx == 0.0 && dy == 0.0 {
        return;
    }
    let queue = &mut *ptr;
    queue.push(WindowEvent::Scroll {
        dx: dx as f32,
        dy: dy as f32,
    });
}

/// Live `z-graphics` window runner owning window, surface, shaders, pipeline,
/// event queue, and [`ZGraphicsRenderer`].
#[cfg(feature = "link-zgraphics")]
pub struct ZgWindowRunner {
    window: crate::zgraphics_abi::ZgHandle,
    surface: crate::zgraphics_abi::ZgHandle,
    vert_shader: crate::zgraphics_abi::ZgShaderModule,
    frag_shader: crate::zgraphics_abi::ZgShaderModule,
    pipeline: crate::zgraphics_abi::ZgPipeline,
    renderer: Option<crate::renderer::ZGraphicsRenderer<crate::renderer::ZGraphicsBackend>>,
    queue: *mut WindowEventQueue,
    width: u32,
    height: u32,
    ime: ImeVisibilityTracker,
}

#[cfg(feature = "link-zgraphics")]
impl ZgWindowRunner {
    /// Initializes `z-graphics`, creates a window/surface/pipeline for the
    /// supplied `ui_sdf` SPIR-V modules, registers input callbacks, and builds
    /// the [`ZGraphicsRenderer`].
    pub fn open(
        cfg: WindowConfig,
        vert_spv: &[u8],
        frag_spv: &[u8],
    ) -> Result<Self, crate::renderer::RenderError> {
        use crate::renderer::{RenderError, ZGraphicsBackend, ZGraphicsRenderer};
        use crate::zgraphics_abi::{
            ui_sdf_vertex_attributes, ui_sdf_vertex_binding, PipelineDesc,
            ZG_CreatePipelineWithLayoutDesc, ZG_CreateShaderModule, ZG_CreateSurface,
            ZG_CreateWindow, ZG_DestroyPipeline, ZG_DestroyShaderModule, ZG_DestroySurface,
            ZG_DestroyWindow, ZG_Initialize, ZG_SetKeyExCallback, ZG_SetPointerCallback,
            ZG_SetScrollCallback, ZG_SetTextInputCallback, ZG_SetVSync, ZG_SetWindowTitle,
            ZG_SetWindowUserData,
        };
        use std::ffi::CString;

        if unsafe { !ZG_Initialize() } {
            return Err(RenderError::NullHandle("ZG_Initialize"));
        }

        let window = unsafe { ZG_CreateWindow(cfg.width, cfg.height) };
        if window.is_null() {
            return Err(RenderError::NullHandle("window"));
        }

        if let Ok(title) = CString::new(cfg.title.as_str()) {
            unsafe { ZG_SetWindowTitle(window, title.as_ptr()) };
        }

        let surface = unsafe { ZG_CreateSurface(window, cfg.width, cfg.height) };
        if surface.is_null() {
            unsafe { ZG_DestroyWindow(window) };
            return Err(RenderError::NullHandle("surface"));
        }

        unsafe { ZG_SetVSync(surface, cfg.vsync) };

        let vert_shader =
            unsafe { ZG_CreateShaderModule(surface, vert_spv.as_ptr(), vert_spv.len()) };
        if vert_shader.is_null() {
            unsafe {
                ZG_DestroySurface(surface);
                ZG_DestroyWindow(window);
            }
            return Err(RenderError::NullHandle("vert_shader"));
        }

        let frag_shader =
            unsafe { ZG_CreateShaderModule(surface, frag_spv.as_ptr(), frag_spv.len()) };
        if frag_shader.is_null() {
            unsafe {
                ZG_DestroyShaderModule(surface, vert_shader);
                ZG_DestroySurface(surface);
                ZG_DestroyWindow(window);
            }
            return Err(RenderError::NullHandle("frag_shader"));
        }

        let binding = ui_sdf_vertex_binding();
        let attrs = ui_sdf_vertex_attributes();
        let desc = PipelineDesc::straight_alpha();
        let pipeline = unsafe {
            ZG_CreatePipelineWithLayoutDesc(
                surface,
                vert_shader,
                frag_shader,
                &binding,
                1,
                attrs.as_ptr(),
                attrs.len() as u32,
                &desc,
            )
        };
        if pipeline.is_null() {
            unsafe {
                ZG_DestroyShaderModule(surface, frag_shader);
                ZG_DestroyShaderModule(surface, vert_shader);
                ZG_DestroySurface(surface);
                ZG_DestroyWindow(window);
            }
            return Err(RenderError::NullHandle("pipeline"));
        }

        let backend = match ZGraphicsBackend::new(surface, pipeline, cfg.initial_vertex_capacity) {
            Ok(b) => b,
            Err(err) => {
                unsafe {
                    ZG_DestroyPipeline(surface, pipeline);
                    ZG_DestroyShaderModule(surface, frag_shader);
                    ZG_DestroyShaderModule(surface, vert_shader);
                    ZG_DestroySurface(surface);
                    ZG_DestroyWindow(window);
                }
                return Err(err);
            }
        };

        let mut renderer = ZGraphicsRenderer::new(backend);
        renderer.set_clear_color(cfg.clear_rgba);

        let queue = Box::into_raw(Box::new(WindowEventQueue::new()));
        unsafe {
            ZG_SetWindowUserData(window, queue as *mut c_void);
            ZG_SetTextInputCallback(window, Some(zg_text_input_trampoline));
            ZG_SetKeyExCallback(window, Some(zg_key_ex_trampoline));
            install_global_event_queue(queue);
            ZG_SetPointerCallback(Some(zg_pointer_trampoline));
            ZG_SetScrollCallback(Some(zg_scroll_trampoline));
        }

        Ok(Self {
            window,
            surface,
            vert_shader,
            frag_shader,
            pipeline,
            renderer: Some(renderer),
            queue,
            width: cfg.width,
            height: cfg.height,
            ime: ImeVisibilityTracker::new(),
        })
    }

    /// Returns the last requested soft-keyboard (IME) visibility state.
    pub fn ime_visible(&self) -> bool {
        self.ime.is_visible()
    }

    /// Requests soft-keyboard (IME) visibility only when `focused` transitions
    /// from the previously requested state.
    pub fn sync_ime_visibility(&mut self, focused: bool) -> Option<bool> {
        let next = self.ime.sync_ime_visibility(focused)?;
        if !self.window.is_null() {
            unsafe {
                crate::zgraphics_abi::ZG_RequestImeVisibility(self.window, next);
            }
        }
        Some(next)
    }

    /// Detaches the underlying `ANativeWindow` surface when Android pauses or
    /// destroys the native surface.
    pub fn detach_native_window(&mut self) {
        if !self.surface.is_null() {
            unsafe {
                crate::zgraphics_abi::ZG_DetachNativeWindow(self.surface);
            }
        }
    }

    /// Replaces the underlying `ANativeWindow` surface and updates stored
    /// dimensions when the replacement succeeds.
    #[allow(clippy::not_unsafe_ptr_arg_deref)]
    pub fn replace_native_window(
        &mut self,
        new_window: *mut c_void,
        width: u32,
        height: u32,
    ) -> bool {
        if self.surface.is_null() {
            return false;
        }
        let ok = unsafe {
            crate::zgraphics_abi::ZG_ReplaceNativeWindow(self.surface, new_window, width, height)
        };
        if ok {
            self.width = width;
            self.height = height;
        }
        ok
    }

    /// Runs the window loop until `ZG_ShouldClose` returns `true`.
    pub fn run<F>(
        &mut self,
        atlas: &mut crate::atlas::FontAtlas,
        mut on_frame: F,
    ) -> Result<(), crate::renderer::RenderError>
    where
        F: FnMut(&mut crate::runtime::UiFrame, &[WindowEvent], f32),
    {
        use crate::runtime::UiFrame;
        use crate::zgraphics_abi::{
            ZG_CheckWindowResize, ZG_GetWindowScale, ZG_PollEvents, ZG_RecreateSwapchain,
            ZG_ShouldClose,
        };

        let initial_scale = sanitize_scale(unsafe { ZG_GetWindowScale(self.window) });
        let mut frame = UiFrame::new(
            self.width as f32 / initial_scale,
            self.height as f32 / initial_scale,
            initial_scale,
        );

        while unsafe { !ZG_ShouldClose(self.window) } {
            unsafe { ZG_PollEvents(self.window) };

            let mut new_w = self.width;
            let mut new_h = self.height;
            if unsafe { ZG_CheckWindowResize(self.window, &mut new_w, &mut new_h) }
                && new_w > 0
                && new_h > 0
                && (new_w != self.width || new_h != self.height)
            {
                self.width = new_w;
                self.height = new_h;
                unsafe {
                    ZG_RecreateSwapchain(self.surface, new_w, new_h);
                    (*self.queue).push(WindowEvent::Resize {
                        width: new_w,
                        height: new_h,
                    });
                }
            }

            let scale = sanitize_scale(unsafe { ZG_GetWindowScale(self.window) });
            let events = unsafe { (*self.queue).drain_events() };

            frame.begin_frame(self.width as f32 / scale, self.height as f32 / scale, scale);
            on_frame(&mut frame, &events, scale);
            let input_focused = frame.nodes.iter().any(|n| {
                n.kind == crate::runtime::Kind::Input
                    && (n.flags & crate::runtime::flags::FOCUSED) != 0
            });
            self.sync_ime_visibility(input_focused);
            frame.layout(atlas);

            if let Some(renderer) = self.renderer.as_mut() {
                match renderer.render_frame(&frame, atlas) {
                    Ok(_) => {}
                    // Transient swapchain acquire timeout (e.g. occluded Wayland workspace).
                    Err(crate::renderer::RenderError::BeginFrameFailed) => continue,
                    Err(err) => return Err(err),
                }
            }
        }

        Ok(())
    }
}

#[cfg(feature = "link-zgraphics")]
fn sanitize_scale(raw: f32) -> f32 {
    if raw.is_finite() && raw > 0.0 {
        raw
    } else {
        1.0
    }
}

#[cfg(feature = "link-zgraphics")]
impl Drop for ZgWindowRunner {
    fn drop(&mut self) {
        use crate::zgraphics_abi::{
            ZG_DestroyPipeline, ZG_DestroyShaderModule, ZG_DestroySurface, ZG_DestroyWindow,
            ZG_SetKeyExCallback, ZG_SetPointerCallback, ZG_SetScrollCallback,
            ZG_SetTextInputCallback, ZG_SetWindowUserData,
        };

        unsafe {
            ZG_SetPointerCallback(None);
            ZG_SetScrollCallback(None);
        }
        clear_global_event_queue();

        if !self.window.is_null() {
            unsafe {
                ZG_SetTextInputCallback(self.window, None);
                ZG_SetKeyExCallback(self.window, None);
                ZG_SetWindowUserData(self.window, std::ptr::null_mut());
            }
        }

        // Obey parent-outlives-children: drop renderer buffers/textures before
        // destroying pipeline, shaders, surface, and window.
        let _ = self.renderer.take();

        if !self.surface.is_null() {
            if !self.pipeline.is_null() {
                unsafe { ZG_DestroyPipeline(self.surface, self.pipeline) };
                self.pipeline = std::ptr::null_mut();
            }
            if !self.frag_shader.is_null() {
                unsafe { ZG_DestroyShaderModule(self.surface, self.frag_shader) };
                self.frag_shader = std::ptr::null_mut();
            }
            if !self.vert_shader.is_null() {
                unsafe { ZG_DestroyShaderModule(self.surface, self.vert_shader) };
                self.vert_shader = std::ptr::null_mut();
            }
            unsafe { ZG_DestroySurface(self.surface) };
            self.surface = std::ptr::null_mut();
        }

        if !self.window.is_null() {
            unsafe { ZG_DestroyWindow(self.window) };
            self.window = std::ptr::null_mut();
        }

        if !self.queue.is_null() {
            unsafe {
                drop(Box::from_raw(self.queue));
            }
            self.queue = std::ptr::null_mut();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    static GLOBAL_CB_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn default_window_config() {
        let cfg = WindowConfig::default();
        assert_eq!(cfg.title, "Auralis");
        assert_eq!(cfg.width, 1280);
        assert_eq!(cfg.height, 720);
        assert!(cfg.vsync);
    }

    #[test]
    fn c_trampoline_round_trip_text_and_key_ex() {
        let mut queue = Box::new(WindowEventQueue::new());
        let user_data = (&mut *queue as *mut WindowEventQueue) as *mut c_void;

        let msg = "Héllo Auralis ♪";
        unsafe {
            zg_text_input_trampoline(msg.as_ptr(), msg.len() as u32, user_data);
            zg_key_ex_trampoline(14, XKB_KEY_BACKSPACE, 1, 0b0101, user_data);
            zg_key_ex_trampoline(14, XKB_KEY_BACKSPACE, 0, 0, user_data);
            // Null safety no-ops
            zg_text_input_trampoline(std::ptr::null(), 4, user_data);
            zg_text_input_trampoline(msg.as_ptr(), 0, user_data);
            zg_text_input_trampoline(msg.as_ptr(), msg.len() as u32, std::ptr::null_mut());
            zg_key_ex_trampoline(14, XKB_KEY_RETURN, 1, 0, std::ptr::null_mut());
        }

        let events = queue.drain_events();
        assert_eq!(
            events,
            vec![
                WindowEvent::TextInput(msg.to_string()),
                WindowEvent::Key {
                    scancode: 14,
                    keysym: XKB_KEY_BACKSPACE,
                    pressed: true,
                    modifiers: 0b0101,
                },
                WindowEvent::Key {
                    scancode: 14,
                    keysym: XKB_KEY_BACKSPACE,
                    pressed: false,
                    modifiers: 0,
                },
            ]
        );
    }

    #[test]
    fn c_trampoline_round_trip_pointer_scroll_and_resize() {
        let _guard = GLOBAL_CB_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut queue = Box::new(WindowEventQueue::new());
        unsafe {
            install_global_event_queue(&mut *queue);
            zg_pointer_trampoline(0, 120.5, 44.25, 0, 0);
            zg_pointer_trampoline(1, 120.5, 44.25, 1, 1);
            zg_scroll_trampoline(120.5, 44.25, 1.5, -3.25, 0, 1000, 0);
            // Zero-delta scroll stop must be ignored
            zg_scroll_trampoline(120.5, 44.25, 0.0, 0.0, 0, 1016, 1);
            clear_global_event_queue();
            // After clear, callbacks must be ignored
            zg_pointer_trampoline(2, 0.0, 0.0, 1, 0);
            zg_scroll_trampoline(0.0, 0.0, 9.0, 9.0, 0, 1032, 0);
        }
        queue.push(WindowEvent::Resize {
            width: 1920,
            height: 1080,
        });

        let mut input = UiInputState::default();
        let drained = queue.drain_into_input(&mut input);
        assert_eq!(drained.len(), 4);
        assert_eq!(input.pointer_x, 120.5);
        assert_eq!(input.pointer_y, 44.25);
        assert!(input.pointer_down);
        assert!(input.pointer_just_pressed);
        assert!(!input.pointer_just_released);
        assert_eq!(input.scroll_delta_y, -3.25);
        assert_eq!(
            drained[3],
            WindowEvent::Resize {
                width: 1920,
                height: 1080
            }
        );

        // Next frame drain resets edge-triggered input fields
        let empty = queue.drain_into_input(&mut input);
        assert!(empty.is_empty());
        assert!(input.pointer_down);
        assert!(!input.pointer_just_pressed);
        assert!(!input.pointer_just_released);
        assert_eq!(input.scroll_delta_y, 0.0);
    }

    #[test]
    fn xkb_keysym_constants_match_spec() {
        assert_eq!(XKB_KEY_BACKSPACE, 0xff08);
        assert_eq!(XKB_KEY_RETURN, 0xff0d);
        assert_eq!(XKB_KEY_ESCAPE, 0xff1b);
        assert_eq!(XKB_KEY_HOME, 0xff50);
        assert_eq!(XKB_KEY_LEFT, 0xff51);
        assert_eq!(XKB_KEY_RIGHT, 0xff53);
        assert_eq!(XKB_KEY_END, 0xff57);
        assert_eq!(XKB_KEY_DELETE, 0xffff);
    }

    #[test]
    fn ime_visibility_transitions_only_fire_on_change() {
        let mut tracker = ImeVisibilityTracker::new();
        assert!(!tracker.is_visible());
        assert_eq!(tracker.transition_count(), 0);

        // false -> false is a no-op
        assert_eq!(tracker.sync_ime_visibility(false), None);
        assert_eq!(tracker.transition_count(), 0);

        // false -> true fires show
        assert_eq!(tracker.sync_ime_visibility(true), Some(true));
        assert!(tracker.is_visible());
        assert_eq!(tracker.transition_count(), 1);

        // true -> true is a no-op
        assert_eq!(tracker.sync_ime_visibility(true), None);
        assert!(tracker.is_visible());
        assert_eq!(tracker.transition_count(), 1);

        // true -> false fires hide
        assert_eq!(tracker.sync_ime_visibility(false), Some(false));
        assert!(!tracker.is_visible());
        assert_eq!(tracker.transition_count(), 2);
    }
}
