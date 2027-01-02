//! Exact C ABI bindings and Vulkan constants matching
//! `Intro0siddiqui/z-graphics` (`master` @ `a3a10d69a59e`).

use std::ffi::c_void;
use std::mem::{align_of, offset_of, size_of};

pub type ZgHandle = *mut c_void;
pub type ZawraGraphicsHandle = ZgHandle;
pub type ZawraGraphicsWindow = ZgHandle;
pub type ZgBuffer = *mut c_void;
pub type ZgCommandBuffer = *mut c_void;
pub type ZgPipeline = *mut c_void;
pub type ZgShaderModule = *mut c_void;
pub type ZgTexture = *mut c_void;

/// `ZG_SetPointerCallback` signature matching `z-graphics` (`event_type`: 0=motion, 1=down, 2=up).
pub type ZgPointerCallback =
    unsafe extern "C" fn(event_type: u32, x: f32, y: f32, button: u32, state: u32);
/// `ZG_SetScrollCallback` signature matching `z-graphics`.
pub type ZgScrollCallback = unsafe extern "C" fn(
    x: f32,
    y: f32,
    dx: f64,
    dy: f64,
    source: u32,
    time_ms: u32,
    is_stop: u32,
);
pub type ZgImeVisibilityCallback = extern "C" fn(visible: bool, user_data: *mut c_void);

/// Android touch action constants matching `z-graphics` `ZG_AndroidDispatchTouch`.
pub const ZG_TOUCH_ACTION_DOWN: u32 = 0;
pub const ZG_TOUCH_ACTION_UP: u32 = 1;
pub const ZG_TOUCH_ACTION_MOVE: u32 = 2;
pub const ZG_TOUCH_ACTION_CANCEL: u32 = 3;

/// Vulkan `VkFormat` constants passed straight through `ZawraGraphicsVertexAttribute.format`.
/// Note: `z-graphics/src/vulkan/c_abi.zig` has a typo defining `R32G32_SFLOAT = 101` (UINT);
/// always use the true Vulkan enum values `103` and `109`.
pub const VK_FORMAT_R32G32_SFLOAT: u32 = 103;
pub const VK_FORMAT_R32G32B32A32_SFLOAT: u32 = 109;

/// Vulkan `VkIndexType` constants for `ZG_CmdBindIndexBuffer`.
pub const VK_INDEX_TYPE_UINT16: u32 = 0;
pub const VK_INDEX_TYPE_UINT32: u32 = 1;

/// Vulkan shader stage bits matching `z-graphics` `VkPushConstantRange`.
pub const VK_SHADER_STAGE_VERTEX_BIT: u32 = 1;
pub const VK_SHADER_STAGE_FRAGMENT_BIT: u32 = 16;
pub const VK_SHADER_STAGE_VERTEX_AND_FRAGMENT: u32 =
    VK_SHADER_STAGE_VERTEX_BIT | VK_SHADER_STAGE_FRAGMENT_BIT;

/// Vulkan blend factors/ops for straight (non-premultiplied) RGBA output from `shaders/ui_sdf.frag`.
pub const VK_BLEND_FACTOR_ONE: u32 = 1;
pub const VK_BLEND_FACTOR_SRC_ALPHA: u32 = 6;
pub const VK_BLEND_FACTOR_ONE_MINUS_SRC_ALPHA: u32 = 7;
pub const VK_BLEND_OP_ADD: u32 = 0;

/// `ZG_SetTextureParams` filter/wrap constants.
pub const ZG_FILTER_NEAREST: u32 = 0;
pub const ZG_FILTER_LINEAR: u32 = 1;
pub const ZG_WRAP_REPEAT: u32 = 0;
pub const ZG_WRAP_MIRRORED_REPEAT: u32 = 1;
pub const ZG_WRAP_CLAMP_TO_EDGE: u32 = 2;

#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BufferType {
    Vertex = 1,
    Index = 2,
    Uniform = 3,
}

#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TextureFormat {
    R8G8B8A8Unorm = 0,
    Yuv420_3Plane = 1,
    Nv12_2Plane = 2,
    P010_10bit = 3,
    R8Unorm = 4,
    B8G8R8A8Unorm = 5,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VertexBinding {
    pub binding: u32,
    pub stride: u32,
    pub input_rate: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VertexAttribute {
    pub location: u32,
    pub binding: u32,
    pub format: u32,
    pub offset: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct PipelineDesc {
    pub vertex_shader: *const u8,
    pub vertex_shader_len: usize,
    pub pixel_shader: *const u8,
    pub pixel_shader_len: usize,
    pub blend_enable: u32,
    pub src_color_blend_factor: u32,
    pub dst_color_blend_factor: u32,
    pub color_blend_op: u32,
    pub src_alpha_blend_factor: u32,
    pub dst_alpha_blend_factor: u32,
    pub alpha_blend_op: u32,
}

impl PipelineDesc {
    /// Straight-alpha blend state matching `shaders/ui_sdf.frag` (`rgb /= total_a`).
    pub const fn straight_alpha() -> Self {
        Self {
            vertex_shader: std::ptr::null(),
            vertex_shader_len: 0,
            pixel_shader: std::ptr::null(),
            pixel_shader_len: 0,
            blend_enable: 1,
            src_color_blend_factor: VK_BLEND_FACTOR_SRC_ALPHA,
            dst_color_blend_factor: VK_BLEND_FACTOR_ONE_MINUS_SRC_ALPHA,
            color_blend_op: VK_BLEND_OP_ADD,
            src_alpha_blend_factor: VK_BLEND_FACTOR_ONE,
            dst_alpha_blend_factor: VK_BLEND_FACTOR_ONE_MINUS_SRC_ALPHA,
            alpha_blend_op: VK_BLEND_OP_ADD,
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct TextureDesc {
    pub format: TextureFormat,
    pub width: u32,
    pub height: u32,
    pub external_handle: *mut c_void,
}

/// Exact 80-byte per-vertex struct matching `shaders/ui_sdf.vert` (`location = 0..6`).
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct UiSdfVertex {
    pub position: [f32; 2],
    pub tex_coord: [f32; 2],
    pub local_pos: [f32; 2],
    pub half_size: [f32; 2],
    pub color: [f32; 4],
    pub border_color: [f32; 4],
    /// `[corner_radius, border_width, mode, extra]`
    pub params: [f32; 4],
}

const _: () = assert!(size_of::<UiSdfVertex>() == 80);
const _: () = assert!(align_of::<UiSdfVertex>() == 4);
const _: () = assert!(offset_of!(UiSdfVertex, position) == 0);
const _: () = assert!(offset_of!(UiSdfVertex, tex_coord) == 8);
const _: () = assert!(offset_of!(UiSdfVertex, local_pos) == 16);
const _: () = assert!(offset_of!(UiSdfVertex, half_size) == 24);
const _: () = assert!(offset_of!(UiSdfVertex, color) == 32);
const _: () = assert!(offset_of!(UiSdfVertex, border_color) == 48);
const _: () = assert!(offset_of!(UiSdfVertex, params) == 64);

/// Exact 20-byte push-constant block matching `shaders/ui_sdf.vert`.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PushConstants {
    pub screen_width: f32,
    pub screen_height: f32,
    pub unused1: f32,
    pub unused2: f32,
    pub opacity: f32,
}

const _: () = assert!(size_of::<PushConstants>() == 20);
const _: () = assert!(align_of::<PushConstants>() == 4);

/// `params.z` modes supported by `shaders/ui_sdf.frag`.
pub const MODE_ROUNDED_BOX: f32 = 0.0;
pub const MODE_FONT_GLYPH: f32 = 1.0;
pub const MODE_TEXTURED_QUAD: f32 = 2.0;
pub const MODE_SHADOW_GLOW: f32 = 3.0;
pub const MODE_GLASS_CARD: f32 = 4.0;

pub const fn ui_sdf_vertex_binding() -> VertexBinding {
    VertexBinding {
        binding: 0,
        stride: size_of::<UiSdfVertex>() as u32,
        input_rate: 0, // VK_VERTEX_INPUT_RATE_VERTEX
    }
}

pub const fn ui_sdf_vertex_attributes() -> [VertexAttribute; 7] {
    [
        VertexAttribute {
            location: 0,
            binding: 0,
            format: VK_FORMAT_R32G32_SFLOAT,
            offset: 0,
        },
        VertexAttribute {
            location: 1,
            binding: 0,
            format: VK_FORMAT_R32G32_SFLOAT,
            offset: 8,
        },
        VertexAttribute {
            location: 2,
            binding: 0,
            format: VK_FORMAT_R32G32_SFLOAT,
            offset: 16,
        },
        VertexAttribute {
            location: 3,
            binding: 0,
            format: VK_FORMAT_R32G32_SFLOAT,
            offset: 24,
        },
        VertexAttribute {
            location: 4,
            binding: 0,
            format: VK_FORMAT_R32G32B32A32_SFLOAT,
            offset: 32,
        },
        VertexAttribute {
            location: 5,
            binding: 0,
            format: VK_FORMAT_R32G32B32A32_SFLOAT,
            offset: 48,
        },
        VertexAttribute {
            location: 6,
            binding: 0,
            format: VK_FORMAT_R32G32B32A32_SFLOAT,
            offset: 64,
        },
    ]
}

#[cfg(feature = "link-zgraphics")]
extern "C" {
    pub fn ZG_Initialize() -> bool;
    pub fn ZG_CreateWindow(width: u32, height: u32) -> ZgHandle;
    pub fn ZG_DestroyWindow(window: ZgHandle);
    pub fn ZG_CreateSurface(window: ZgHandle, width: u32, height: u32) -> ZgHandle;
    pub fn ZG_DestroySurface(handle: ZgHandle);
    pub fn ZG_PollEvents(window: ZgHandle);
    pub fn ZG_Flush(window: ZgHandle);
    pub fn ZG_ShouldClose(window: ZgHandle) -> bool;
    pub fn ZG_CheckWindowResize(window: ZgHandle, out_w: *mut u32, out_h: *mut u32) -> bool;
    pub fn ZG_RecreateSwapchain(handle: ZgHandle, width: u32, height: u32) -> bool;
    pub fn ZG_Present(handle: ZgHandle);
    pub fn ZG_SetVSync(handle: ZgHandle, enabled: bool);
    pub fn ZG_SetWindowTitle(window: ZgHandle, title: *const std::ffi::c_char);
    pub fn ZG_GetWindowScale(window: ZgHandle) -> f32;
    pub fn ZG_SetWindowScale(window: ZgHandle, scale: f32);
    pub fn ZG_SetWindowUserData(window: ZgHandle, user_data: *mut c_void);
    pub fn ZG_GetWindowUserData(window: ZgHandle) -> *mut c_void;

    pub fn ZG_CreateBuffer(handle: ZgHandle, size: usize, buffer_type: BufferType) -> ZgBuffer;
    pub fn ZG_DestroyBuffer(handle: ZgHandle, buffer: ZgBuffer);
    pub fn ZG_UploadBuffer(
        handle: ZgHandle,
        buffer: ZgBuffer,
        data: *const c_void,
        data_len: usize,
    ) -> bool;

    pub fn ZG_CreateShaderModule(
        handle: ZgHandle,
        spirv: *const u8,
        spirv_len: usize,
    ) -> ZgShaderModule;
    pub fn ZG_DestroyShaderModule(handle: ZgHandle, module: ZgShaderModule);
    pub fn ZG_CreatePipelineWithLayoutDesc(
        handle: ZgHandle,
        vert: ZgShaderModule,
        frag: ZgShaderModule,
        bindings: *const VertexBinding,
        binding_count: u32,
        attributes: *const VertexAttribute,
        attribute_count: u32,
        desc: *const PipelineDesc,
    ) -> ZgPipeline;
    pub fn ZG_DestroyPipeline(handle: ZgHandle, pipeline: ZgPipeline);

    pub fn ZG_CreateTexture(handle: ZgHandle, desc: *const TextureDesc) -> ZgTexture;
    pub fn ZG_DestroyTexture(handle: ZgHandle, texture: ZgTexture);
    pub fn ZG_SetTextureParams(
        handle: ZgHandle,
        texture: ZgTexture,
        min_filter: u32,
        mag_filter: u32,
        wrap_s: u32,
        wrap_t: u32,
    ) -> bool;
    pub fn ZG_UploadTexture(
        handle: ZgHandle,
        texture: ZgTexture,
        data: *const c_void,
        data_len: usize,
    ) -> bool;
    pub fn ZG_UploadTextureRegion(
        surface: ZgHandle,
        texture: ZgTexture,
        x: i32,
        y: u32,
        width: u32,
        height: u32,
        data: *const u8,
        data_len: u64,
        row_stride: u32,
        src_offset_x: u32,
        src_offset_y: u32,
    ) -> bool;

    pub fn ZG_BeginCommandBuffer(handle: ZgHandle) -> ZgCommandBuffer;
    pub fn ZG_SubmitCommandBuffer(handle: ZgHandle, cmd: ZgCommandBuffer);
    pub fn ZG_CmdClearColor(cmd: ZgCommandBuffer, r: f32, g: f32, b: f32, a: f32);
    pub fn ZG_CmdSetViewport(
        cmd: ZgCommandBuffer,
        x: f32,
        y: f32,
        width: f32,
        height: f32,
        min_depth: f32,
        max_depth: f32,
    );
    pub fn ZG_CmdSetScissor(cmd: ZgCommandBuffer, x: i32, y: i32, width: u32, height: u32);
    pub fn ZG_CmdBindPipeline(cmd: ZgCommandBuffer, pipeline: ZgPipeline);
    pub fn ZG_CmdPushConstants(
        cmd: ZgCommandBuffer,
        pipeline: ZgPipeline,
        stage_flags: u32,
        offset: u32,
        size: u32,
        data: *const c_void,
    );
    pub fn ZG_BindTexture(cmd: ZgCommandBuffer, texture: ZgTexture, binding: u32);
    pub fn ZG_CmdBindVertexBuffer(cmd: ZgCommandBuffer, buffer: ZgBuffer, offset: usize);
    pub fn ZG_CmdBindIndexBuffer(
        cmd: ZgCommandBuffer,
        buffer: ZgBuffer,
        offset: u64,
        index_type: u32,
    );
    pub fn ZG_CmdDraw(
        cmd: ZgCommandBuffer,
        vertex_count: u32,
        instance_count: u32,
        first_vertex: u32,
        first_instance: u32,
    );
    pub fn ZG_CmdDrawIndexed(
        cmd: ZgCommandBuffer,
        index_count: u32,
        instance_count: u32,
        first_index: u32,
        vertex_offset: i32,
        first_instance: u32,
    );

    pub fn ZG_SetTextInputCallback(
        window: ZgHandle,
        cb: Option<unsafe extern "C" fn(text: *const u8, len: u32, user_data: *mut c_void)>,
    );
    pub fn ZG_SetKeyExCallback(
        window: ZgHandle,
        cb: Option<
            unsafe extern "C" fn(
                scancode: u32,
                keysym: u32,
                state: u32,
                modifiers: u32,
                user_data: *mut c_void,
            ),
        >,
    );
    pub fn ZG_SetPointerCallback(cb: Option<ZgPointerCallback>);
    pub fn ZG_SetScrollCallback(cb: Option<ZgScrollCallback>);
    pub fn ZG_SetKeyboardCallback(cb: Option<extern "C" fn(u32, u32, u32)>);

    // Android ANativeWindow lifecycle
    pub fn ZG_DetachNativeWindow(handle: ZawraGraphicsHandle);
    pub fn ZG_ReplaceNativeWindow(
        handle: ZawraGraphicsHandle,
        new_window: *mut c_void,
        width: u32,
        height: u32,
    ) -> bool;

    // IME visibility
    pub fn ZG_SetImeVisibilityCallback(
        window: ZawraGraphicsWindow,
        cb: Option<ZgImeVisibilityCallback>,
    );
    pub fn ZG_RequestImeVisibility(window: ZawraGraphicsWindow, visible: bool);

    // Android native window / input dispatch
    pub fn ZG_AndroidWrapNativeWindow(native_window: *mut c_void) -> ZawraGraphicsWindow;
    pub fn ZG_AndroidDispatchTouch(
        window: ZawraGraphicsWindow,
        action: u32,
        x: f32,
        y: f32,
        pointer_cb: Option<ZgPointerCallback>,
        scroll_cb: Option<ZgScrollCallback>,
    );
    pub fn ZG_AndroidDispatchText(window: ZawraGraphicsWindow, text: *const u8, len: u32);
    pub fn ZG_AndroidDispatchKey(
        window: ZawraGraphicsWindow,
        scancode: u32,
        keysym: u32,
        state: u32,
        modifiers: u32,
    );
}
