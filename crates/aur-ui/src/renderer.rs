//! Minimal `z-graphics` frame renderer loop over `RenderBackend`.
//!
//! - [`MockBackend`] records every GPU command for deterministic unit testing.
//! - [`ZGraphicsBackend`] (behind `#[cfg(feature = "link-zgraphics")]`) calls
//!   the verified `ZG_*` C ABI functions directly.

use crate::atlas::FontAtlas;
use crate::runtime::{Scissor, UiFrame};
use crate::zgraphics_abi::{PushConstants, UiSdfVertex};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RenderError {
    AtlasUploadFailed,
    VertexUploadFailed,
    BeginFrameFailed,
    NullHandle(&'static str),
}

impl std::fmt::Display for RenderError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::AtlasUploadFailed => f.write_str("failed to upload font atlas texture"),
            Self::VertexUploadFailed => f.write_str("failed to upload dynamic vertex buffer"),
            Self::BeginFrameFailed => f.write_str("failed to begin command buffer"),
            Self::NullHandle(what) => write!(f, "z-graphics returned null handle for {what}"),
        }
    }
}

impl std::error::Error for RenderError {}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FrameStats {
    pub atlas_uploaded: bool,
    pub vertex_count: u32,
    pub batch_count: u32,
    pub draw_calls: u32,
}

/// Abstract backend for driving the `aur-ui` UI SDF frame loop.
pub trait RenderBackend {
    fn upload_atlas(&mut self, width: u32, height: u32, r8: &[u8]) -> Result<(), RenderError>;
    fn upload_vertices(&mut self, vertices: &[UiSdfVertex]) -> Result<(), RenderError>;
    fn begin_frame(
        &mut self,
        clear_rgba: [f32; 4],
        viewport_w: f32,
        viewport_h: f32,
    ) -> Result<(), RenderError>;
    fn bind_pipeline(&mut self);
    fn push_constants(&mut self, pc: &PushConstants);
    fn set_scissor(&mut self, scissor: Scissor);
    fn bind_texture(&mut self, tex_id: u32, binding: u32);
    fn draw(
        &mut self,
        vertex_count: u32,
        instance_count: u32,
        first_vertex: u32,
        first_instance: u32,
    );
    fn end_frame(&mut self) -> Result<(), RenderError>;
}

/// Minimal frame renderer coordinating `UiFrame`, `FontAtlas`, and a [`RenderBackend`].
pub struct ZGraphicsRenderer<B: RenderBackend> {
    pub backend: B,
    pub clear_color: [f32; 4],
    pub opacity: f32,
}

impl<B: RenderBackend> ZGraphicsRenderer<B> {
    pub fn new(backend: B) -> Self {
        Self {
            backend,
            clear_color: [0.06, 0.07, 0.09, 1.0],
            opacity: 1.0,
        }
    }

    pub fn set_clear_color(&mut self, rgba: [f32; 4]) {
        self.clear_color = rgba;
    }

    pub fn set_opacity(&mut self, opacity: f32) {
        self.opacity = opacity.clamp(0.0, 1.0);
    }

    /// Executes the full frame loop:
    /// 1. Emit batches with `atlas` (rasterizing any unseen glyphs).
    /// 2. Re-upload the atlas texture only if `atlas.is_dirty()`.
    /// 3. Upload dynamic vertex buffer.
    /// 4. Begin frame, bind pipeline, push 20-byte `PushConstants`.
    /// 5. For each batch: scissor + texture bind (binding 0) + draw.
    /// 6. Submit & present.
    pub fn render_frame(
        &mut self,
        frame: &UiFrame,
        atlas: &mut FontAtlas,
    ) -> Result<FrameStats, RenderError> {
        let batch_out = frame.emit_batches_with_atlas(atlas);

        let atlas_uploaded = if atlas.is_dirty() {
            self.backend
                .upload_atlas(atlas.width(), atlas.height(), atlas.pixels())?;
            atlas.mark_clean();
            true
        } else {
            false
        };

        if !batch_out.vertices.is_empty() {
            self.backend.upload_vertices(&batch_out.vertices)?;
        }

        let sw = (frame.viewport_w * frame.dpi_scale).round().max(1.0);
        let sh = (frame.viewport_h * frame.dpi_scale).round().max(1.0);
        self.backend.begin_frame(self.clear_color, sw, sh)?;
        self.backend.bind_pipeline();

        let pc = frame.push_constants(self.opacity);
        self.backend.push_constants(&pc);

        let mut draw_calls = 0u32;
        for batch in &batch_out.batches {
            if batch.vertex_count == 0 {
                continue;
            }
            self.backend.set_scissor(batch.scissor);
            self.backend.bind_texture(batch.tex_id, 0);
            self.backend
                .draw(batch.vertex_count, 1, batch.vertex_offset, 0);
            draw_calls += 1;
        }

        self.backend.end_frame()?;

        Ok(FrameStats {
            atlas_uploaded,
            vertex_count: batch_out.vertices.len() as u32,
            batch_count: batch_out.batches.len() as u32,
            draw_calls,
        })
    }
}

/// Recorded command emitted to [`MockBackend`].
#[derive(Clone, Debug, PartialEq)]
pub enum RecordedCmd {
    UploadAtlas {
        width: u32,
        height: u32,
        byte_len: usize,
    },
    UploadVertices {
        count: usize,
    },
    BeginFrame {
        clear_rgba: [f32; 4],
        viewport_w: f32,
        viewport_h: f32,
    },
    BindPipeline,
    PushConstants(PushConstants),
    SetScissor(Scissor),
    BindTexture {
        tex_id: u32,
        binding: u32,
    },
    Draw {
        vertex_count: u32,
        instance_count: u32,
        first_vertex: u32,
        first_instance: u32,
    },
    EndFrame,
}

/// Deterministic in-memory [`RenderBackend`] for unit and integration testing.
#[derive(Clone, Debug, Default)]
pub struct MockBackend {
    pub commands: Vec<RecordedCmd>,
    pub atlas_uploads: usize,
    pub vertex_uploads: usize,
    pub draw_calls: usize,
    pub total_vertices_drawn: u64,
    pub last_push_constants: Option<PushConstants>,
    pub last_vertices: Vec<UiSdfVertex>,
}

impl MockBackend {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn clear_log(&mut self) {
        self.commands.clear();
    }
}

impl RenderBackend for MockBackend {
    fn upload_atlas(&mut self, width: u32, height: u32, r8: &[u8]) -> Result<(), RenderError> {
        self.atlas_uploads += 1;
        self.commands.push(RecordedCmd::UploadAtlas {
            width,
            height,
            byte_len: r8.len(),
        });
        Ok(())
    }

    fn upload_vertices(&mut self, vertices: &[UiSdfVertex]) -> Result<(), RenderError> {
        self.vertex_uploads += 1;
        self.last_vertices.clear();
        self.last_vertices.extend_from_slice(vertices);
        self.commands.push(RecordedCmd::UploadVertices {
            count: vertices.len(),
        });
        Ok(())
    }

    fn begin_frame(
        &mut self,
        clear_rgba: [f32; 4],
        viewport_w: f32,
        viewport_h: f32,
    ) -> Result<(), RenderError> {
        self.commands.push(RecordedCmd::BeginFrame {
            clear_rgba,
            viewport_w,
            viewport_h,
        });
        Ok(())
    }

    fn bind_pipeline(&mut self) {
        self.commands.push(RecordedCmd::BindPipeline);
    }

    fn push_constants(&mut self, pc: &PushConstants) {
        self.last_push_constants = Some(*pc);
        self.commands.push(RecordedCmd::PushConstants(*pc));
    }

    fn set_scissor(&mut self, scissor: Scissor) {
        self.commands.push(RecordedCmd::SetScissor(scissor));
    }

    fn bind_texture(&mut self, tex_id: u32, binding: u32) {
        self.commands
            .push(RecordedCmd::BindTexture { tex_id, binding });
    }

    fn draw(
        &mut self,
        vertex_count: u32,
        instance_count: u32,
        first_vertex: u32,
        first_instance: u32,
    ) {
        self.draw_calls += 1;
        self.total_vertices_drawn += (vertex_count as u64) * (instance_count as u64);
        self.commands.push(RecordedCmd::Draw {
            vertex_count,
            instance_count,
            first_vertex,
            first_instance,
        });
    }

    fn end_frame(&mut self) -> Result<(), RenderError> {
        self.commands.push(RecordedCmd::EndFrame);
        Ok(())
    }
}

/// Real `z-graphics` FFI backend targeting `ZG_*` C ABI.
///
/// Ownership: `surface` and `pipeline` are borrowed (caller creates & destroys them
/// after dropping this backend, obeying `z-graphics`'s parent-outlives-children rule).
#[cfg(feature = "link-zgraphics")]
pub struct ZGraphicsBackend {
    surface: crate::zgraphics_abi::ZgHandle,
    pipeline: crate::zgraphics_abi::ZgPipeline,
    vertex_buffer: crate::zgraphics_abi::ZgBuffer,
    vertex_capacity_bytes: usize,
    fallback_texture: crate::zgraphics_abi::ZgTexture,
    atlas_texture: crate::zgraphics_abi::ZgTexture,
    atlas_w: u32,
    atlas_h: u32,
    textures: std::collections::HashMap<u32, crate::zgraphics_abi::ZgTexture>,
    active_cmd: crate::zgraphics_abi::ZgCommandBuffer,
}

#[cfg(feature = "link-zgraphics")]
impl ZGraphicsBackend {
    /// Creates a backend bound to an existing `surface` and `ui_sdf` `pipeline`.
    #[allow(clippy::not_unsafe_ptr_arg_deref)]
    pub fn new(
        surface: crate::zgraphics_abi::ZgHandle,
        pipeline: crate::zgraphics_abi::ZgPipeline,
        initial_vertex_capacity: usize,
    ) -> Result<Self, RenderError> {
        use crate::runtime::TEX_NONE;
        use crate::zgraphics_abi::{
            BufferType, TextureDesc, TextureFormat, ZG_CreateBuffer, ZG_CreateTexture,
            ZG_DestroyBuffer, ZG_DestroyTexture, ZG_SetTextureParams, ZG_UploadTexture,
            ZG_FILTER_NEAREST, ZG_WRAP_CLAMP_TO_EDGE,
        };
        use std::ffi::c_void;
        if surface.is_null() {
            return Err(RenderError::NullHandle("surface"));
        }
        if pipeline.is_null() {
            return Err(RenderError::NullHandle("pipeline"));
        }
        let cap_bytes = initial_vertex_capacity
            .max(1024)
            .saturating_mul(std::mem::size_of::<UiSdfVertex>());
        let vertex_buffer = unsafe { ZG_CreateBuffer(surface, cap_bytes, BufferType::Vertex) };
        if vertex_buffer.is_null() {
            return Err(RenderError::NullHandle("vertex_buffer"));
        }

        // Create a 1x1 opaque white fallback texture bound to TEX_NONE (0) so
        // every vkCmdDraw for ui_sdf.frag has a valid VkDescriptorSet bound at
        // set 0 / binding 0 (avoiding NULL descriptor deref SIGSEGV on Mesa).
        let fallback_desc = TextureDesc {
            format: TextureFormat::R8G8B8A8Unorm,
            width: 1,
            height: 1,
            external_handle: std::ptr::null_mut(),
        };
        let fallback_texture = unsafe { ZG_CreateTexture(surface, &fallback_desc) };
        if fallback_texture.is_null() {
            unsafe { ZG_DestroyBuffer(surface, vertex_buffer) };
            return Err(RenderError::NullHandle("fallback_texture"));
        }
        let white_pixel: [u8; 4] = [255, 255, 255, 255];
        let uploaded = unsafe {
            ZG_SetTextureParams(
                surface,
                fallback_texture,
                ZG_FILTER_NEAREST,
                ZG_FILTER_NEAREST,
                ZG_WRAP_CLAMP_TO_EDGE,
                ZG_WRAP_CLAMP_TO_EDGE,
            );
            ZG_UploadTexture(
                surface,
                fallback_texture,
                white_pixel.as_ptr() as *const c_void,
                white_pixel.len(),
            )
        };
        if !uploaded {
            unsafe {
                ZG_DestroyTexture(surface, fallback_texture);
                ZG_DestroyBuffer(surface, vertex_buffer);
            }
            return Err(RenderError::AtlasUploadFailed);
        }

        let mut textures = std::collections::HashMap::new();
        textures.insert(TEX_NONE, fallback_texture);

        Ok(Self {
            surface,
            pipeline,
            vertex_buffer,
            vertex_capacity_bytes: cap_bytes,
            fallback_texture,
            atlas_texture: std::ptr::null_mut(),
            atlas_w: 0,
            atlas_h: 0,
            textures,
            active_cmd: std::ptr::null_mut(),
        })
    }

    /// Registers an external texture handle (e.g. album art) for a `aur-ui` `tex_id`.
    pub fn register_texture(&mut self, tex_id: u32, tex: crate::zgraphics_abi::ZgTexture) {
        self.textures.insert(tex_id, tex);
    }

    fn ensure_vertex_capacity(&mut self, needed_bytes: usize) -> Result<(), RenderError> {
        use crate::zgraphics_abi::{BufferType, ZG_CreateBuffer, ZG_DestroyBuffer};
        if needed_bytes <= self.vertex_capacity_bytes {
            return Ok(());
        }
        let new_cap = needed_bytes.next_power_of_two();
        let new_buf = unsafe { ZG_CreateBuffer(self.surface, new_cap, BufferType::Vertex) };
        if new_buf.is_null() {
            return Err(RenderError::NullHandle("vertex_buffer"));
        }
        if !self.vertex_buffer.is_null() {
            unsafe { ZG_DestroyBuffer(self.surface, self.vertex_buffer) };
        }
        self.vertex_buffer = new_buf;
        self.vertex_capacity_bytes = new_cap;
        Ok(())
    }
}

#[cfg(feature = "link-zgraphics")]
impl RenderBackend for ZGraphicsBackend {
    fn upload_atlas(&mut self, width: u32, height: u32, r8: &[u8]) -> Result<(), RenderError> {
        use crate::runtime::TEX_FONT_ATLAS;
        use crate::zgraphics_abi::{
            TextureDesc, TextureFormat, ZG_CreateTexture, ZG_DestroyTexture, ZG_SetTextureParams,
            ZG_UploadTexture, ZG_FILTER_LINEAR, ZG_WRAP_CLAMP_TO_EDGE,
        };
        use std::ffi::c_void;

        if self.atlas_texture.is_null() || self.atlas_w != width || self.atlas_h != height {
            if !self.atlas_texture.is_null() {
                unsafe { ZG_DestroyTexture(self.surface, self.atlas_texture) };
            }
            let desc = TextureDesc {
                format: TextureFormat::R8Unorm,
                width,
                height,
                external_handle: std::ptr::null_mut(),
            };
            let tex = unsafe { ZG_CreateTexture(self.surface, &desc) };
            if tex.is_null() {
                return Err(RenderError::AtlasUploadFailed);
            }
            unsafe {
                ZG_SetTextureParams(
                    self.surface,
                    tex,
                    ZG_FILTER_LINEAR,
                    ZG_FILTER_LINEAR,
                    ZG_WRAP_CLAMP_TO_EDGE,
                    ZG_WRAP_CLAMP_TO_EDGE,
                );
            }
            self.atlas_texture = tex;
            self.atlas_w = width;
            self.atlas_h = height;
            self.textures.insert(TEX_FONT_ATLAS, tex);
        }

        let ok = unsafe {
            ZG_UploadTexture(
                self.surface,
                self.atlas_texture,
                r8.as_ptr() as *const c_void,
                r8.len(),
            )
        };
        if !ok {
            return Err(RenderError::AtlasUploadFailed);
        }
        Ok(())
    }

    fn upload_vertices(&mut self, vertices: &[UiSdfVertex]) -> Result<(), RenderError> {
        use crate::zgraphics_abi::ZG_UploadBuffer;
        use std::ffi::c_void;

        let byte_len = std::mem::size_of_val(vertices);
        self.ensure_vertex_capacity(byte_len)?;
        let ok = unsafe {
            ZG_UploadBuffer(
                self.surface,
                self.vertex_buffer,
                vertices.as_ptr() as *const c_void,
                byte_len,
            )
        };
        if !ok {
            return Err(RenderError::VertexUploadFailed);
        }
        Ok(())
    }

    fn begin_frame(
        &mut self,
        clear_rgba: [f32; 4],
        viewport_w: f32,
        viewport_h: f32,
    ) -> Result<(), RenderError> {
        use crate::zgraphics_abi::{
            ZG_BeginCommandBuffer, ZG_CmdBindVertexBuffer, ZG_CmdClearColor, ZG_CmdSetViewport,
        };
        let cmd = unsafe { ZG_BeginCommandBuffer(self.surface) };
        if cmd.is_null() {
            return Err(RenderError::BeginFrameFailed);
        }
        self.active_cmd = cmd;
        unsafe {
            ZG_CmdClearColor(
                cmd,
                clear_rgba[0],
                clear_rgba[1],
                clear_rgba[2],
                clear_rgba[3],
            );
            ZG_CmdSetViewport(cmd, 0.0, 0.0, viewport_w, viewport_h, 0.0, 1.0);
            ZG_CmdBindVertexBuffer(cmd, self.vertex_buffer, 0);
        }
        Ok(())
    }

    fn bind_pipeline(&mut self) {
        use crate::zgraphics_abi::ZG_CmdBindPipeline;
        if !self.active_cmd.is_null() {
            unsafe { ZG_CmdBindPipeline(self.active_cmd, self.pipeline) };
        }
    }

    fn push_constants(&mut self, pc: &PushConstants) {
        use crate::zgraphics_abi::{ZG_CmdPushConstants, VK_SHADER_STAGE_VERTEX_AND_FRAGMENT};
        use std::ffi::c_void;
        if !self.active_cmd.is_null() {
            unsafe {
                ZG_CmdPushConstants(
                    self.active_cmd,
                    self.pipeline,
                    VK_SHADER_STAGE_VERTEX_AND_FRAGMENT,
                    0,
                    std::mem::size_of::<PushConstants>() as u32,
                    (pc as *const PushConstants) as *const c_void,
                );
            }
        }
    }

    fn set_scissor(&mut self, scissor: Scissor) {
        use crate::zgraphics_abi::ZG_CmdSetScissor;
        if !self.active_cmd.is_null() {
            unsafe {
                ZG_CmdSetScissor(self.active_cmd, scissor.x, scissor.y, scissor.w, scissor.h)
            };
        }
    }

    fn bind_texture(&mut self, tex_id: u32, binding: u32) {
        use crate::zgraphics_abi::ZG_BindTexture;
        if self.active_cmd.is_null() {
            return;
        }
        let tex = self
            .textures
            .get(&tex_id)
            .copied()
            .filter(|p| !p.is_null())
            .unwrap_or(self.fallback_texture);
        if !tex.is_null() {
            unsafe { ZG_BindTexture(self.active_cmd, tex, binding) };
        }
    }

    fn draw(
        &mut self,
        vertex_count: u32,
        instance_count: u32,
        first_vertex: u32,
        first_instance: u32,
    ) {
        use crate::zgraphics_abi::ZG_CmdDraw;
        if !self.active_cmd.is_null() {
            unsafe {
                ZG_CmdDraw(
                    self.active_cmd,
                    vertex_count,
                    instance_count,
                    first_vertex,
                    first_instance,
                );
            }
        }
    }

    fn end_frame(&mut self) -> Result<(), RenderError> {
        use crate::zgraphics_abi::{ZG_Present, ZG_SubmitCommandBuffer};
        if !self.active_cmd.is_null() {
            let cmd = self.active_cmd;
            self.active_cmd = std::ptr::null_mut();
            unsafe {
                ZG_SubmitCommandBuffer(self.surface, cmd);
                ZG_Present(self.surface);
            }
        }
        Ok(())
    }
}

#[cfg(feature = "link-zgraphics")]
impl Drop for ZGraphicsBackend {
    fn drop(&mut self) {
        use crate::zgraphics_abi::{ZG_DestroyBuffer, ZG_DestroyTexture};
        if !self.atlas_texture.is_null() {
            unsafe { ZG_DestroyTexture(self.surface, self.atlas_texture) };
            self.atlas_texture = std::ptr::null_mut();
        }
        if !self.fallback_texture.is_null() {
            unsafe { ZG_DestroyTexture(self.surface, self.fallback_texture) };
            self.fallback_texture = std::ptr::null_mut();
        }
        if !self.vertex_buffer.is_null() {
            unsafe { ZG_DestroyBuffer(self.surface, self.vertex_buffer) };
            self.vertex_buffer = std::ptr::null_mut();
        }
    }
}
