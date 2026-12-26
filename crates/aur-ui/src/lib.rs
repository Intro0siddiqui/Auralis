//! `aur-ui` — Minimal static AOT UI DSL compiler and flat-arena runtime targeting
//! `Intro0siddiqui/z-graphics` (`shaders/ui_sdf.{vert,frag}` + `ZG_*` C ABI).
//!
//! Zero proc-macros, zero external dependencies (`std` only).

pub mod atlas;
pub mod codegen;
#[cfg(feature = "ttf-fonts")]
pub mod fontdue_rasterizer;
pub mod renderer;
pub mod runtime;
pub mod window;
pub mod zgraphics_abi;
