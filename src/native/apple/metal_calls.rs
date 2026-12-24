//! The Metal calls in `metal_calls.m`, which end the app where an exception
//! was thrown instead of letting it unwind into Rust.

use super::frameworks::*;

#[cfg(test)]
mod tests;

extern "C" {
    #[link_name = "miniquad_metal_new_pipeline"]
    pub(crate) fn new_pipeline(device: ObjcId, descriptor: ObjcId, error: *mut ObjcId) -> ObjcId;
    #[link_name = "miniquad_metal_open_pass"]
    pub(crate) fn open_pass(commands: ObjcId, descriptor: ObjcId) -> ObjcId;
    #[link_name = "miniquad_metal_set_pipeline"]
    pub(crate) fn set_pipeline(encoder: ObjcId, pipeline: ObjcId, depth: ObjcId);
    #[link_name = "miniquad_metal_bind_vertices"]
    pub(crate) fn bind_vertices(encoder: ObjcId, buffer: ObjcId, index: usize);
    #[link_name = "miniquad_metal_bind_texture"]
    pub(crate) fn bind_texture(encoder: ObjcId, texture: ObjcId, sampler: ObjcId, index: usize);
    #[link_name = "miniquad_metal_bind_uniforms"]
    pub(crate) fn bind_uniforms(encoder: ObjcId, buffer: ObjcId, offset: usize);
    #[link_name = "miniquad_metal_draw"]
    pub(crate) fn draw(encoder: ObjcId, indices: ObjcId, count: usize, instances: usize);
    #[link_name = "miniquad_metal_end_encoding"]
    pub(crate) fn end_encoding(encoder: ObjcId);
    #[link_name = "miniquad_metal_present"]
    pub(crate) fn present(commands: ObjcId, drawable: ObjcId);
    #[cfg(target_os = "macos")]
    #[link_name = "miniquad_metal_present_at"]
    pub(crate) fn present_at(commands: ObjcId, drawable: ObjcId, time: f64);
    #[cfg(target_os = "macos")]
    #[link_name = "miniquad_metal_present_after"]
    pub(crate) fn present_after(commands: ObjcId, drawable: ObjcId, duration: f64);
    #[link_name = "miniquad_metal_commit"]
    pub(crate) fn commit(commands: ObjcId);
}
