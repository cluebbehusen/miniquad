#![allow(non_snake_case)]

use crate::native::apple::{
    apple_util::{self, msg_send_},
    frameworks::*,
    metal_calls,
};

use super::*;

// https://developer.apple.com/metal/Metal-Feature-Set-Tables.pdf
const MAX_UNIFORM_BUFFER_SIZE: u64 = 4 * 1024 * 1024;
const MAX_FRAMES_IN_FLIGHT: usize = 3;
/// Larger texture updates get a buffer of their own instead of growing a
/// frame's staging buffer for good.
const MAX_STAGED_UPLOAD: u64 = 8 << 20;
const STAGING_ALIGN: u64 = 256;
const MTL_STORAGE_MODE_PRIVATE: u64 = 2;
// iOS simulator on Apple Silicon Macs (`target_abi = "sim"`) runs
// iOS arm64 code but issues Metal commands against the host Mac's
// GPU — which validates with the 256-byte rule, not iOS arm64's
// 16-byte. Without breaking the simulator out of the iOS-arm64
// branch below, the first draw fails Metal validation on
// uniform-buffer offset alignment.
#[cfg(any(
    target_os = "macos",
    all(
        any(target_os = "ios", target_os = "tvos"),
        any(target_arch = "x86_64", target_abi = "sim"),
    ),
))]
const UNIFORM_BUFFER_ALIGN: u64 = 256;
#[cfg(all(
    any(target_os = "ios", target_os = "tvos"),
    target_arch = "aarch64",
    not(target_abi = "sim"),
))]
const UNIFORM_BUFFER_ALIGN: u64 = 16;

impl From<VertexFormat> for MTLVertexFormat {
    fn from(vf: VertexFormat) -> Self {
        match vf {
            VertexFormat::Float1 => MTLVertexFormat::Float,
            VertexFormat::Float2 => MTLVertexFormat::Float2,
            VertexFormat::Float3 => MTLVertexFormat::Float3,
            VertexFormat::Float4 => MTLVertexFormat::Float4,
            VertexFormat::Byte1 => MTLVertexFormat::UChar,
            VertexFormat::Byte2 => MTLVertexFormat::UChar2,
            VertexFormat::Byte3 => MTLVertexFormat::UChar3,
            VertexFormat::Byte4 => MTLVertexFormat::UChar4,
            VertexFormat::Short1 => MTLVertexFormat::Short,
            VertexFormat::Short2 => MTLVertexFormat::Short2,
            VertexFormat::Short3 => MTLVertexFormat::Short3,
            VertexFormat::Short4 => MTLVertexFormat::Short4,
            VertexFormat::Int1 => MTLVertexFormat::Int,
            VertexFormat::Int2 => MTLVertexFormat::Int2,
            VertexFormat::Int3 => MTLVertexFormat::Int3,
            VertexFormat::Int4 => MTLVertexFormat::Int4,
            VertexFormat::Mat4 => MTLVertexFormat::Float4,
        }
    }
}

impl From<UniformType> for MTLVertexFormat {
    fn from(ut: UniformType) -> Self {
        match ut {
            UniformType::Float1 => MTLVertexFormat::Float,
            UniformType::Float2 => MTLVertexFormat::Float2,
            UniformType::Float3 => MTLVertexFormat::Float3,
            UniformType::Float4 => MTLVertexFormat::Float4,
            UniformType::Int1 => MTLVertexFormat::Int,
            UniformType::Int2 => MTLVertexFormat::Int2,
            UniformType::Int3 => MTLVertexFormat::Int3,
            UniformType::Int4 => MTLVertexFormat::Int4,
            UniformType::Mat4 => MTLVertexFormat::Float4,
        }
    }
}

impl From<Comparison> for MTLCompareFunction {
    fn from(cmp: Comparison) -> Self {
        match cmp {
            Comparison::Never => MTLCompareFunction::Never,
            Comparison::Less => MTLCompareFunction::Less,
            Comparison::LessOrEqual => MTLCompareFunction::LessEqual,
            Comparison::Greater => MTLCompareFunction::Greater,
            Comparison::GreaterOrEqual => MTLCompareFunction::GreaterEqual,
            Comparison::Equal => MTLCompareFunction::Equal,
            Comparison::NotEqual => MTLCompareFunction::NotEqual,
            Comparison::Always => MTLCompareFunction::Always,
        }
    }
}

impl From<BlendFactor> for MTLBlendFactor {
    fn from(factor: BlendFactor) -> Self {
        match factor {
            BlendFactor::Zero => MTLBlendFactor::Zero,
            BlendFactor::One => MTLBlendFactor::One,
            BlendFactor::Value(BlendValue::SourceColor) => MTLBlendFactor::SourceColor,
            BlendFactor::Value(BlendValue::SourceAlpha) => MTLBlendFactor::SourceAlpha,
            BlendFactor::Value(BlendValue::DestinationColor) => MTLBlendFactor::DestinationColor,
            BlendFactor::Value(BlendValue::DestinationAlpha) => MTLBlendFactor::DestinationAlpha,
            BlendFactor::OneMinusValue(BlendValue::SourceColor) => {
                MTLBlendFactor::OneMinusSourceColor
            }
            BlendFactor::OneMinusValue(BlendValue::SourceAlpha) => {
                MTLBlendFactor::OneMinusSourceAlpha
            }
            BlendFactor::OneMinusValue(BlendValue::DestinationColor) => {
                MTLBlendFactor::OneMinusDestinationColor
            }
            BlendFactor::OneMinusValue(BlendValue::DestinationAlpha) => {
                MTLBlendFactor::OneMinusDestinationAlpha
            }
            BlendFactor::SourceAlphaSaturate => MTLBlendFactor::SourceAlphaSaturated,
        }
    }
}

// impl From<StencilOp> for MTLStencilOperation {
//     fn from(op: StencilOp) -> Self {
//         match op {
//             StencilOp::Keep => MTLStencilOperation::Keep,
//             StencilOp::Zero => MTLStencilOperation::Zero,
//             StencilOp::Replace => MTLStencilOperation::Replace,
//             StencilOp::IncrementClamp => MTLStencilOperation::IncrementClamp,
//             StencilOp::DecrementClamp => MTLStencilOperation::DecrementClamp,
//             StencilOp::Invert => MTLStencilOperation::Invert,
//             StencilOp::IncrementWrap => MTLStencilOperation::IncrementWrap,
//             StencilOp::DecrementWrap => MTLStencilOperation::DecrementWrap,
//         }
//     }
// }

impl From<Equation> for MTLBlendOperation {
    fn from(cf: Equation) -> Self {
        match cf {
            Equation::Add => MTLBlendOperation::Add,
            Equation::Subtract => MTLBlendOperation::Subtract,
            Equation::ReverseSubtract => MTLBlendOperation::ReverseSubtract,
        }
    }
}

impl From<CompareFunc> for MTLCompareFunction {
    fn from(cf: CompareFunc) -> Self {
        match cf {
            CompareFunc::Always => MTLCompareFunction::Always,
            CompareFunc::Never => MTLCompareFunction::Never,
            CompareFunc::Less => MTLCompareFunction::Less,
            CompareFunc::Equal => MTLCompareFunction::Equal,
            CompareFunc::LessOrEqual => MTLCompareFunction::LessEqual,
            CompareFunc::Greater => MTLCompareFunction::Greater,
            CompareFunc::NotEqual => MTLCompareFunction::NotEqual,
            CompareFunc::GreaterOrEqual => MTLCompareFunction::GreaterEqual,
        }
    }
}

impl From<VertexStep> for MTLVertexStepFunction {
    fn from(vs: VertexStep) -> Self {
        match vs {
            VertexStep::PerVertex => MTLVertexStepFunction::PerVertex,
            VertexStep::PerInstance => MTLVertexStepFunction::PerInstance,
        }
    }
}

impl From<PrimitiveType> for MTLPrimitiveType {
    fn from(primitive_type: PrimitiveType) -> Self {
        match primitive_type {
            PrimitiveType::Triangles => MTLPrimitiveType::Triangle,
            PrimitiveType::Lines => MTLPrimitiveType::Line,
            PrimitiveType::Points => MTLPrimitiveType::Point,
        }
    }
}

impl From<TextureFormat> for MTLPixelFormat {
    fn from(format: TextureFormat) -> Self {
        match format {
            TextureFormat::RGBA8 => MTLPixelFormat::RGBA8Unorm,
            //TODO: Depth16Unorm ?
            TextureFormat::Depth => MTLPixelFormat::Depth32Float_Stencil8,
            TextureFormat::RGBA16F => MTLPixelFormat::RGBA16Float,
            _ => todo!(),
        }
    }
}

// impl From<CullFace> for MTLCullMode {
//     fn from(cull_face: CullFace) -> Self {
//         match cull_face {
//             CullFace::Back => MTLCullMode::Back,
//             CullFace::Front => MTLCullMode::Front,
//             CullFace::Nothing => MTLCullMode::None,
//         }
//     }
// }

// impl From<FrontFaceOrder> for MTLWinding {
//     fn from(order: FrontFaceOrder) -> Self {
//         match order {
//             FrontFaceOrder::Clockwise => MTLWinding::Clockwise,
//             FrontFaceOrder::CounterClockwise => MTLWinding::CounterClockwise,
//         }
//     }
// }

#[inline]
fn roundup_ub_buffer(current_buffer: u64) -> u64 {
    ((current_buffer) + ((UNIFORM_BUFFER_ALIGN) - 1)) & !((UNIFORM_BUFFER_ALIGN) - 1)
}

// Per-buffer rotation pool. Metal's `update` doesn't synchronously
// claim ownership, so an update can't rewrite storage that a draw of this
// frame, or of a frame the GPU may still be running, has bound. `raw`
// grows on demand, so memory tracks actual usage rather than a fixed
// worst-case ceiling.
#[derive(Clone, Debug)]
pub struct Buffer {
    raw: Vec<ObjcId>,
    /// The frame that last bound each of `raw`; 0 for never.
    bound: Vec<u64>,
    //buffer_type: BufferType,
    size: usize,
    /// Cached `MTLResourceOptions` for grow-on-demand allocations.
    options: u64,
    //index_type: Option<IndexType>,
    value: usize,
}

/// How a pass starts its color attachment.
#[derive(Clone, Copy)]
enum Load {
    Keep,
    Clear(Option<(f32, f32, f32, f32)>),
}

/// One frame's memory for copying texture updates to the GPU, reused once
/// that frame has finished.
struct Staging {
    buffer: ObjcId,
    size: u64,
    offset: u64,
    frame: u64,
}

#[derive(Debug)]
struct ShaderInternal {
    vertex_function: ObjcId,
    fragment_function: ObjcId,
    //uniforms: Vec<ShaderUniform>,
    // the distance, in bytes, between two uniforms in uniforms buffer
    //stride: u64,
}

struct RenderPassInternal {
    render_pass_desc: ObjcId,
    texture: Vec<TextureId>,
    _depth_texture: Option<TextureId>,
}

#[derive(Clone, Debug)]
struct PipelineInternal {
    pipeline_state: ObjcId,
    depth_stencil_state: ObjcId,
    //layout: Vec<BufferLayout>,
    //attributes: Vec<VertexAttributeInternal>,
    _shader: ShaderId,
    //params: PipelineParams,
}

#[derive(Clone, Copy)]
struct Texture {
    texture: ObjcId,
    sampler: ObjcId,
    sampler_descriptor: ObjcId,
    params: TextureParams,
    /// The last frame whose GPU work reads or writes the texture; 0 for
    /// never.
    bound: u64,
}

impl Texture {
    /// Swaps in a sampler built from the stored descriptor and releases the
    /// old one; command buffers still encoding it keep their own reference.
    unsafe fn rebuild_sampler(&mut self, device: ObjcId) {
        let sampler = msg_send_![device, newSamplerStateWithDescriptor: self.sampler_descriptor];
        msg_send_![self.sampler, release];
        self.sampler = sampler;
    }
}

struct Textures(Vec<Texture>);

impl Textures {
    fn get(&self, texture: TextureId) -> Texture {
        match texture.0 {
            TextureIdInner::Raw(RawId::Metal(_texture)) => unimplemented!(),
            TextureIdInner::Raw(RawId::OpenGl(_)) => panic!("Gl texture in Metal context!"),
            TextureIdInner::Managed(texture) => self.0[texture],
        }
    }

    fn get_mut(&mut self, texture: TextureId) -> &mut Texture {
        match texture.0 {
            TextureIdInner::Raw(RawId::Metal(_texture)) => unimplemented!(),
            TextureIdInner::Raw(RawId::OpenGl(_)) => panic!("Gl texture in Metal context!"),
            TextureIdInner::Managed(texture) => &mut self.0[texture],
        }
    }
}
pub struct MetalContext {
    buffers: Vec<Buffer>,
    shaders: Vec<ShaderInternal>,
    pipelines: Vec<PipelineInternal>,
    textures: Textures,
    passes: Vec<RenderPassInternal>,
    /// Textures to release once this frame is committed, since draws queued
    /// before the deletion have yet to bind them.
    deleted_textures: Vec<TextureId>,
    command_queue: ObjcId,
    command_buffer: Option<ObjcId>,
    render_encoder: Option<ObjcId>,
    /// Active pass's color-attachment dimensions in pixels — pivot
    /// for `apply_scissor_rect`'s Y-flip + clamp.
    current_pass_width: u32,
    current_pass_height: u32,
    // Bookkeeping for the deferred-end pass-merge in `begin_pass`
    // / `end_render_pass`.
    current_pass_target: Option<Option<RenderPass>>,
    pending_end_encoder: bool,
    /// A begun pass with nothing encoded in it yet. Its encoder opens on
    /// first use, so a clear that the next begin on the same target
    /// replaces or continues never becomes a pass of its own.
    unopened: Option<(Option<RenderPass>, Load)>,
    view: ObjcId,
    device: ObjcId,
    /// The frame being encoded, counted from 1.
    frame: u64,
    /// Every frame up to this one has finished on the GPU.
    completed_frame: u64,
    frames_in_flight: usize,
    /// Committed frames the GPU may still be running, oldest first, each
    /// with its retained command buffer.
    in_flight: std::collections::VecDeque<(u64, ObjcId)>,
    /// One per frame in flight, so a frame never rewrites uniforms an
    /// earlier frame's draws still read.
    uniform_buffers: Vec<ObjcId>,
    /// One per frame in flight, like `uniform_buffers`.
    staging: Vec<Staging>,
    /// The view had no drawable for this frame, so its screen passes draw to
    /// `stand_in` and it presents nothing.
    screen_missing: bool,
    /// A render pass on a one-pixel texture.
    stand_in: ObjcId,
    // cached index_buffer from apply_bindings
    index_buffer: Option<ObjcId>,
    // cached pipeline from apply_pipeline
    current_pipeline: Option<Pipeline>,
    current_ub_offset: u64,
}

/// A render pass on one pixel, for a frame whose view has no drawable. Every
/// pipeline fits it, since it takes its format and sample count from the view
/// as they do. It is made at startup, because a drawable can be missing for
/// want of memory.
unsafe fn new_stand_in(device: ObjcId, view: ObjcId) -> ObjcId {
    let format: MTLPixelFormat = msg_send![view, colorPixelFormat];
    let samples: u64 = msg_send![view, sampleCount];
    let texture = msg_send_![class!(MTLTextureDescriptor), new];
    msg_send_![texture, setPixelFormat: format];
    msg_send_![texture, setWidth: 1u64];
    msg_send_![texture, setHeight: 1u64];
    msg_send_![texture, setUsage: MTLTextureUsage::RenderTarget as u64];
    msg_send_![texture, setStorageMode: MTLStorageMode::Private];
    if samples > 1 {
        msg_send_![texture, setTextureType: MTLTextureType::D2Multisample];
        msg_send_![texture, setSampleCount: samples];
    }
    let target = msg_send_![device, newTextureWithDescriptor: texture];
    assert!(!target.is_null(), "Metal made no one-pixel texture");
    msg_send_![texture, release];
    let pass = msg_send_![class!(MTLRenderPassDescriptor), new];
    let attachment = msg_send_![msg_send_![pass, colorAttachments], objectAtIndexedSubscript: 0u64];
    // The pass keeps the texture.
    msg_send_![attachment, setTexture: target];
    msg_send_![target, release];
    pass
}

impl Default for MetalContext {
    fn default() -> Self {
        Self::new()
    }
}

impl MetalContext {
    pub fn new() -> MetalContext {
        unsafe {
            let view = crate::window::apple_view();
            assert!(!view.is_null());
            let device: ObjcId = msg_send![view, device];
            assert!(!device.is_null());
            let command_queue: ObjcId = msg_send![device, newCommandQueue];

            if false {
                let capture_manager = msg_send_![class![MTLCaptureManager], sharedCaptureManager];
                assert!(!capture_manager.is_null());

                let MTLCaptureDestinationGPUTraceDocument = 2u64;
                if !msg_send![
                    capture_manager,
                    supportsDestination: MTLCaptureDestinationGPUTraceDocument
                ] {
                    // put this into Info.plist near the binary (in target/debug/whatever/whatever, not in the working directory)
                    /*
                    <?xml version="1.0" encoding="UTF-8"?>
                    <!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
                    <plist version="1.0">
                    <dict>
                        <key>MetalCaptureEnabled</key>
                        <true/>
                    </dict>
                    </plist>
                    */
                    panic!("capture failed (probably missing Info.plist, read the comment near this panic)");
                }

                let capture_descriptor =
                    msg_send_![msg_send_![class![MTLCaptureDescriptor], alloc], init];
                msg_send_![capture_descriptor, setCaptureObject: device];
                msg_send_![
                    capture_descriptor,
                    setDestination: MTLCaptureDestinationGPUTraceDocument
                ];
                let path = apple_util::str_to_nsstring("/Users/fedor/wtf1.gputrace");
                let url = msg_send_![class!(NSURL), fileURLWithPath: path];
                msg_send_![capture_descriptor, setOutputURL: url];

                let mut error: ObjcId = nil;
                if !msg_send![capture_manager, startCaptureWithDescriptor:capture_descriptor
                              error:&mut error]
                {
                    let description: ObjcId = msg_send![error, localizedDescription];
                    let string = apple_util::nsstring_to_string(description);
                    panic!("Capture error: {}", string);
                }
            }

            #[cfg(target_os = "macos")]
            let options = {
                MTLResourceOptions::CPUCacheModeWriteCombined
                    | MTLResourceOptions::StorageModeManaged
            };
            #[cfg(any(target_os = "ios", target_os = "tvos"))]
            let options = { MTLResourceOptions::CPUCacheModeWriteCombined };

            let frames_in_flight =
                crate::window::metal_frames_in_flight().clamp(1, MAX_FRAMES_IN_FLIGHT);
            let uniform_buffers = (0..frames_in_flight)
                .map(|_| {
                    msg_send![device, newBufferWithLength:MAX_UNIFORM_BUFFER_SIZE
                              options:options]
                })
                .collect();

            MetalContext {
                command_queue,
                command_buffer: None,
                render_encoder: None,
                current_pass_width: 0,
                current_pass_height: 0,
                current_pass_target: None,
                pending_end_encoder: false,
                unopened: None,
                view,
                device,
                buffers: vec![],
                shaders: vec![],
                pipelines: vec![],
                textures: Textures(Vec::new()),
                passes: vec![],
                deleted_textures: vec![],
                screen_missing: false,
                stand_in: new_stand_in(device, view),
                index_buffer: None,
                current_pipeline: None,
                uniform_buffers,
                staging: (0..frames_in_flight)
                    .map(|_| Staging {
                        buffer: nil,
                        size: 0,
                        offset: 0,
                        frame: 0,
                    })
                    .collect(),
                frame: 1,
                completed_frame: 0,
                frames_in_flight,
                in_flight: std::collections::VecDeque::new(),
                current_ub_offset: 0,
            }
        }
    }

    /// Copies `bytes` into memory the GPU can copy from until this frame
    /// finishes: the buffer, the offset, and whether the caller must
    /// release the buffer once it has encoded the copy.
    fn stage(&mut self, bytes: &[u8]) -> (ObjcId, u64, bool) {
        let length = bytes.len() as u64;
        unsafe {
            if length > MAX_STAGED_UPLOAD {
                let buffer: ObjcId = msg_send![self.device,
                                               newBufferWithBytes: bytes.as_ptr()
                                               length: length
                                               options: MTLResourceOptions::StorageModeShared];
                return (buffer, 0, true);
            }
            let frame = self.frame;
            let slot = &mut self.staging[frame as usize % self.frames_in_flight];
            if slot.frame != frame {
                slot.frame = frame;
                slot.offset = 0;
            }
            let mut offset = slot.offset.div_ceil(STAGING_ALIGN) * STAGING_ALIGN;
            if slot.buffer.is_null() || offset + length > slot.size {
                if !slot.buffer.is_null() {
                    // Command buffers keep it while their copies need it.
                    msg_send_![slot.buffer, release];
                }
                slot.size = (slot.size * 2).max(length.next_power_of_two()).max(1 << 20);
                slot.buffer = msg_send![self.device,
                                        newBufferWithLength: slot.size
                                        options: MTLResourceOptions::StorageModeShared];
                offset = 0;
            }
            let contents: *mut u8 = msg_send![slot.buffer, contents];
            std::ptr::copy_nonoverlapping(
                bytes.as_ptr(),
                contents.add(offset as usize),
                bytes.len(),
            );
            slot.offset = offset + length;
            (slot.buffer, offset, false)
        }
    }

    /// Waits for the oldest committed frame the GPU may still be running.
    fn wait_for_oldest_frame(&mut self) {
        if let Some((frame, command_buffer)) = self.in_flight.pop_front() {
            unsafe {
                msg_send_![command_buffer, waitUntilCompleted];
                msg_send_![command_buffer, release];
            }
            self.completed_frame = frame;
        }
    }

    fn wait_for_frames_in_flight(&mut self) {
        while !self.in_flight.is_empty() {
            self.wait_for_oldest_frame();
        }
    }

    /// The render pass that draws to the screen, or its stand-in once the view
    /// has no drawable to give. The rest of the frame then runs as usual, so
    /// its texture updates and offscreen passes still happen. The view isn't
    /// asked again that frame, since each try can wait a second.
    unsafe fn screen_pass(&mut self) -> ObjcId {
        if !self.screen_missing {
            let descriptor = msg_send_![self.view, currentRenderPassDescriptor];
            if !descriptor.is_null() {
                return descriptor;
            }
            self.screen_missing = true;
        }
        self.stand_in
    }

    /// Opens a render encoder for `pass` on the frame's command buffer.
    fn encode_pass(&mut self, pass: Option<RenderPass>, load: Load) {
        unsafe {
            if self.command_buffer.is_none() {
                self.command_buffer = Some(msg_send![self.command_queue, commandBuffer]);
            }

            let (descriptor, width_px, height_px) = match pass {
                None => {
                    // Read dimensions from the actual pass attachment
                    // texture, not `screen_size()`. MTKView's
                    // `drawableSize` and our cached screen size can
                    // both transition to the new size one frame before
                    // `currentDrawable`'s texture is recreated; reading
                    // the attachment directly avoids the gap.
                    let descriptor = self.screen_pass();
                    let color_attachments: ObjcId = msg_send_![descriptor, colorAttachments];
                    let attachment: ObjcId =
                        msg_send_![color_attachments, objectAtIndexedSubscript: 0u64];
                    let texture: ObjcId = msg_send_![attachment, texture];
                    let width: u64 = msg_send![texture, width];
                    let height: u64 = msg_send![texture, height];
                    (descriptor, width as u32, height as u32)
                }
                Some(pass) => {
                    let pass = &self.passes[pass.0];
                    // new_render_pass will panic with both color and depth components none
                    // so unwrap is safe here
                    let texture = pass
                        .texture
                        .first()
                        .copied()
                        //.or(pass.depth_texture)
                        .unwrap();

                    (
                        pass.render_pass_desc,
                        self.textures.get(texture).params.width,
                        self.textures.get(texture).params.height,
                    )
                }
            };
            assert!(!descriptor.is_null());
            self.current_pass_width = width_px;
            self.current_pass_height = height_px;

            let color_attachments = msg_send_![descriptor, colorAttachments];
            let color_attachment = msg_send_![color_attachments, objectAtIndexedSubscript: 0u64];

            // If the attachment has a resolve texture, use
            // `StoreAndMultisampleResolve` (not just
            // `MultisampleResolve`) so the multisample texture
            // survives target-switch boundaries within a frame —
            // a later `Load` on the same target would otherwise
            // read discarded memory.
            let resolve_texture: ObjcId = msg_send![color_attachment, resolveTexture];
            let store_action = if resolve_texture.is_null() {
                MTLStoreAction::Store
            } else {
                MTLStoreAction::StoreAndMultisampleResolve
            };
            msg_send_![color_attachment, setStoreAction: store_action];

            match load {
                Load::Clear(color) => {
                    msg_send_![color_attachment, setLoadAction: MTLLoadAction::Clear];

                    if let Some(color) = color {
                        msg_send_![color_attachment, setClearColor:MTLClearColor::new(color.0 as _, color.1 as _, color.2 as _, color.3 as _)];
                    }
                }
                Load::Keep => {
                    msg_send_![color_attachment, setLoadAction: MTLLoadAction::Load];
                }
            }

            let render_encoder =
                metal_calls::open_pass(self.command_buffer.unwrap(), descriptor);

            // render_encoder.set_viewport(MTLViewport {
            //     originX: 0.0,
            //     originY: 0.0,
            //     width: w,
            //     height: h,
            //     znear: 0.0,
            //     zfar: 1.0,
            // });
            // render_encoder.set_scissor_rect(MTLScissorRect {
            //     x: 0,
            //     y: 0,
            //     width: w as u64,
            //     height: h as u64,
            // });

            self.render_encoder = Some(render_encoder);
        }
    }

    /// Releases the textures deleted during the frame just committed, whose
    /// command buffer keeps those it still needs.
    fn release_deleted_textures(&mut self) {
        for texture in std::mem::take(&mut self.deleted_textures) {
            let texture = self.textures.get_mut(texture);
            unsafe {
                msg_send_![texture.texture, release];
                msg_send_![texture.sampler, release];
                msg_send_![texture.sampler_descriptor, release];
            }
            texture.texture = nil;
            texture.sampler = nil;
            texture.sampler_descriptor = nil;
        }
    }

    /// Opens the encoder of a pass begun with nothing encoded yet.
    fn open_encoder(&mut self) {
        if let Some((pass, load)) = self.unopened.take() {
            self.encode_pass(pass, load);
        }
    }

    /// Actually call `endEncoding` and clear deferred-end state.
    /// `end_render_pass` defers this so consecutive same-target
    /// begin/end pairs can collapse into one Metal pass.
    fn really_end_encoder(&mut self) {
        // A pass that only cleared still has to clear.
        self.open_encoder();
        if let Some(render_encoder) = self.render_encoder.take() {
            unsafe { metal_calls::end_encoding(render_encoder) };
        }
        self.current_pass_target = None;
        self.pending_end_encoder = false;
    }
}

impl RenderingBackend for MetalContext {
    fn info(&self) -> ContextInfo {
        ContextInfo {
            backend: Backend::Metal,
            gl_version_string: Default::default(),
            glsl_support: Default::default(),
            features: Features {
                instancing: true,
                resolve_attachments: false,
            },
        }
    }
    fn buffer_size(&mut self, buffer: BufferId) -> usize {
        let buffer = &self.buffers[buffer.0];
        buffer.size
    }
    // Deleted entries stay in their tables but hold no freed pointer, so a
    // deleted handle used later cannot message a deallocated object: a
    // buffer refuses with a panic, and a texture's messages go to nil from
    // the next frame on.
    fn delete_buffer(&mut self, buffer: BufferId) {
        let buffer = &mut self.buffers[buffer.0];
        unsafe {
            for buffer in buffer.raw.drain(..) {
                msg_send_![buffer, release];
            }
        }
        buffer.bound.clear();
    }
    fn delete_texture(&mut self, texture: TextureId) {
        self.deleted_textures.push(texture);
    }
    fn apply_viewport(&mut self, _x: i32, _y: i32, _w: i32, _h: i32) {}
    fn apply_scissor_rect(&mut self, x: i32, y: i32, w: i32, h: i32) {
        self.open_encoder();
        assert!(self.render_encoder.is_some());

        if self.screen_missing && self.current_pass_target == Some(None) {
            // The stand-in is one pixel, which a clip could leave empty.
            return;
        }

        // Flip against the active pass height, not the screen —
        // they diverge for off-screen targets at high DPI. Then
        // clamp into `[0, pass_size]` on both axes: callers
        // (macroquad) can briefly request a scissor sized against
        // a stale screen cache (e.g. mid-rotation, where the
        // caller's `screen_size()` lags MTKView's drawable
        // dimensions by a frame), and an unclamped scissor would
        // trip Metal validation.
        let pass_width = self.current_pass_width as i32;
        let pass_height = self.current_pass_height as i32;
        let x_clamped = x.clamp(0, pass_width);
        let y_metal = (pass_height - (y + h)).clamp(0, pass_height);
        let w_clamped = (pass_width - x_clamped).clamp(0, w.max(0));
        let h_clamped = (pass_height - y_metal).clamp(0, h.max(0));
        let r = MTLScissorRect {
            x: x_clamped as u64,
            y: y_metal as u64,
            width: w_clamped as u64,
            height: h_clamped as u64,
        };
        unsafe { msg_send_![self.render_encoder.unwrap(), setScissorRect: r] };
    }
    fn texture_set_min_filter(
        &mut self,
        texture: TextureId,
        filter: FilterMode,
        mipmap_filter: MipmapFilterMode,
    ) {
        let texture = self.textures.get_mut(texture);

        let filter = match filter {
            FilterMode::Nearest => MTLSamplerMinMagFilter::Nearest,
            FilterMode::Linear => MTLSamplerMinMagFilter::Linear,
        };

        let mipmap_filter = match mipmap_filter {
            MipmapFilterMode::None => MTLSamplerMipFilter::NotMipmapped,
            MipmapFilterMode::Nearest => MTLSamplerMipFilter::Nearest,
            MipmapFilterMode::Linear => MTLSamplerMipFilter::Linear,
        };

        // The stored descriptor keeps the change: `texture_set_mag_filter`
        // rebuilds the sampler from it.
        unsafe {
            msg_send_![texture.sampler_descriptor, setMinFilter: filter];
            msg_send_![texture.sampler_descriptor, setMipFilter: mipmap_filter];
            texture.rebuild_sampler(self.device);
        }
    }
    fn texture_set_mag_filter(&mut self, texture: TextureId, filter: FilterMode) {
        let texture = self.textures.get_mut(texture);

        let filter = match filter {
            FilterMode::Nearest => MTLSamplerMinMagFilter::Nearest,
            FilterMode::Linear => MTLSamplerMinMagFilter::Linear,
        };

        unsafe {
            msg_send_![texture.sampler_descriptor, setMagFilter: filter];
            texture.rebuild_sampler(self.device);
        }
    }
    fn texture_set_wrap(&mut self, texture: TextureId, wrap_x: TextureWrap, wrap_y: TextureWrap) {
        let texture = self.textures.get_mut(texture);

        let wrap_s = match wrap_x {
            TextureWrap::Repeat => MTLSamplerAddressMode::Repeat,
            TextureWrap::Mirror => MTLSamplerAddressMode::MirrorRepeat,
            TextureWrap::Clamp => MTLSamplerAddressMode::ClampToEdge,
        };

        let wrap_t = match wrap_y {
            TextureWrap::Repeat => MTLSamplerAddressMode::Repeat,
            TextureWrap::Mirror => MTLSamplerAddressMode::MirrorRepeat,
            TextureWrap::Clamp => MTLSamplerAddressMode::ClampToEdge,
        };

        unsafe {
            //msg_send_![texture.sampler_descriptor, setRAddressMode: wrap];
            msg_send_![texture.sampler_descriptor, setSAddressMode: wrap_s];
            msg_send_![texture.sampler_descriptor, setTAddressMode: wrap_t];
            texture.rebuild_sampler(self.device);
        }
    }
    fn texture_resize(
        &mut self,
        _texture: TextureId,
        _width: u32,
        _height: u32,
        _bytes: Option<&[u8]>,
    ) {
        unimplemented!()
    }
    fn texture_read_pixels(&mut self, texture: TextureId, bytes: &mut [u8]) {
        let texture = self.textures.get(texture);
        let params = texture.params;
        assert!(
            params.sample_count <= 1,
            "texture_read_pixels not yet implemented for multisampled textures"
        );
        // Render targets take the view's pixel format, usually BGRA8,
        // whatever `params.format` asked for.
        let raw_format: MTLPixelFormat = unsafe { msg_send![texture.texture, pixelFormat] };
        let swap_red_blue = match (params.format, raw_format) {
            (TextureFormat::RGBA8, MTLPixelFormat::RGBA8Unorm) => false,
            (TextureFormat::RGBA8, MTLPixelFormat::BGRA8Unorm) => true,
            (TextureFormat::RGBA16F, MTLPixelFormat::RGBA16Float) => false,
            (format, raw_format) => unimplemented!(
                "texture_read_pixels for {:?} stored as {:?}",
                format,
                raw_format
            ),
        };
        let bytes_per_row = params.format.size(params.width, 1) as usize;
        let len = bytes_per_row * params.height as usize;
        assert!(bytes.len() >= len);

        // Render targets live in private storage the CPU can't read, so
        // copy through a shared buffer. Encoding the copy on the frame's
        // command buffer orders it after any rendering into the texture.
        self.really_end_encoder();
        unsafe {
            let command_buffer = match self.command_buffer {
                Some(command_buffer) => command_buffer,
                None => msg_send![self.command_queue, commandBuffer],
            };
            let buffer = msg_send_![self.device, newBufferWithLength: len as u64
                                    options: MTLResourceOptions::StorageModeShared];
            let encoder = msg_send_![command_buffer, blitCommandEncoder];
            msg_send_![encoder, copyFromTexture: texture.texture
                       sourceSlice: 0u64
                       sourceLevel: 0u64
                       sourceOrigin: MTLOrigin { x: 0, y: 0, z: 0 }
                       sourceSize: MTLSize {
                           width: params.width as u64,
                           height: params.height as u64,
                           depth: 1,
                       }
                       toBuffer: buffer
                       destinationOffset: 0u64
                       destinationBytesPerRow: bytes_per_row as u64
                       destinationBytesPerImage: len as u64];
            metal_calls::end_encoding(encoder);
            metal_calls::commit(command_buffer);
            msg_send_![command_buffer, waitUntilCompleted];
            // `commit_frame` presents with whatever command buffer is
            // current, so the rest of the frame needs a fresh one.
            self.command_buffer = Some(msg_send![self.command_queue, commandBuffer]);

            let contents: *const u8 = msg_send![buffer, contents];
            bytes[..len].copy_from_slice(std::slice::from_raw_parts(contents, len));
            msg_send_![buffer, release];
        }
        if swap_red_blue {
            for pixel in bytes[..len].chunks_exact_mut(4) {
                pixel.swap(0, 2);
            }
        }
    }
    fn screen_read_pixels(&mut self, x: u32, y: u32, width: u32, height: u32) -> Option<Vec<u8>> {
        if self.screen_missing {
            return None;
        }
        unsafe {
            let framebuffer_only: BOOL = msg_send![self.view, framebufferOnly];
            if framebuffer_only != NO {
                return None;
            }
            let drawable: ObjcId = msg_send![self.view, currentDrawable];
            if drawable.is_null() {
                return None;
            }
            let texture: ObjcId = msg_send![drawable, texture];
            let screen_width: u64 = msg_send![texture, width];
            let screen_height: u64 = msg_send![texture, height];
            let (x, y, width, height) = (x as u64, y as u64, width as u64, height as u64);
            if width == 0 || height == 0 || x + width > screen_width || y + height > screen_height {
                return None;
            }
            let raw_format: MTLPixelFormat = msg_send![texture, pixelFormat];
            let swap_red_blue = match raw_format {
                MTLPixelFormat::BGRA8Unorm => true,
                MTLPixelFormat::RGBA8Unorm => false,
                _ => return None,
            };
            // Only a readback that will happen ends the pass in progress.
            self.really_end_encoder();
            let bytes_per_row = width as usize * 4;
            let len = bytes_per_row * height as usize;
            // Copied on the frame's command buffer, after everything drawn
            // to the screen so far, through a buffer the CPU can read.
            let command_buffer = match self.command_buffer {
                Some(command_buffer) => command_buffer,
                None => msg_send![self.command_queue, commandBuffer],
            };
            let buffer = msg_send_![self.device, newBufferWithLength: len as u64
                                    options: MTLResourceOptions::StorageModeShared];
            let encoder = msg_send_![command_buffer, blitCommandEncoder];
            // Metal counts rows from the top.
            msg_send_![encoder, copyFromTexture: texture
                       sourceSlice: 0u64
                       sourceLevel: 0u64
                       sourceOrigin: MTLOrigin { x, y: screen_height - y - height, z: 0 }
                       sourceSize: MTLSize { width, height, depth: 1 }
                       toBuffer: buffer
                       destinationOffset: 0u64
                       destinationBytesPerRow: bytes_per_row as u64
                       destinationBytesPerImage: len as u64];
            metal_calls::end_encoding(encoder);
            metal_calls::commit(command_buffer);
            msg_send_![command_buffer, waitUntilCompleted];
            // `commit_frame` presents with whatever command buffer is
            // current, so the rest of the frame needs a fresh one.
            self.command_buffer = Some(msg_send![self.command_queue, commandBuffer]);

            let contents: *const u8 = msg_send![buffer, contents];
            let rows = std::slice::from_raw_parts(contents, len);
            let mut bytes = Vec::with_capacity(len);
            for row in rows.chunks_exact(bytes_per_row).rev() {
                bytes.extend_from_slice(row);
            }
            msg_send_![buffer, release];
            if swap_red_blue {
                for pixel in bytes.chunks_exact_mut(4) {
                    pixel.swap(0, 2);
                }
            }
            Some(bytes)
        }
    }
    fn texture_generate_mipmaps(&mut self, id: TextureId) {
        let texture = self.textures.get(id);
        // Catch the bug at the call site instead of letting Metal
        // assert on `mipmapLevelCount > 1` deep inside the blit
        // encoder. Set `TextureParams::allocate_mipmaps = true` at
        // creation to use this entry point.
        assert!(
            texture.params.allocate_mipmaps,
            "texture_generate_mipmaps called on a texture allocated without mipmaps",
        );
        // Close any deferred render encoder before opening a blit
        // encoder on the same command buffer — Metal asserts
        // "encoding in progress" otherwise.
        self.really_end_encoder();
        unsafe {
            if self.command_buffer.is_none() {
                self.command_buffer = Some(msg_send![self.command_queue, commandBuffer]);
            }
            let command_buffer = self.command_buffer.unwrap();
            let encoder = msg_send_![command_buffer, blitCommandEncoder];
            msg_send_![encoder, generateMipmapsForTexture: texture.texture];
            metal_calls::end_encoding(encoder);
        }
        self.textures.get_mut(id).bound = self.frame;
    }
    fn texture_params(&self, texture: TextureId) -> TextureParams {
        let texture = self.textures.get(texture);
        texture.params
    }
    unsafe fn texture_raw_id(&self, texture: TextureId) -> RawId {
        let texture = self.textures.get(texture);
        RawId::Metal(texture.texture)
    }

    fn clear(
        &mut self,
        color: Option<(f32, f32, f32, f32)>,
        depth: Option<f32>,
        stencil: Option<i32>,
    ) {
        // TODO: begin_pass/end_pass works, but is far from optimal
        self.begin_default_pass(PassAction::Clear {
            color,
            depth,
            stencil,
        });
        self.end_render_pass();
    }

    fn new_render_pass_mrt(
        &mut self,
        color_img: &[TextureId],
        resolve_img: Option<&[TextureId]>,
        depth_img: Option<TextureId>,
    ) -> RenderPass {
        if let Some(resolve_img) = resolve_img {
            assert_eq!(
                resolve_img.len(),
                color_img.len(),
                "resolve_img must have one entry per color attachment"
            );
        }
        unsafe {
            let render_pass_desc =
                msg_send_![class!(MTLRenderPassDescriptor), renderPassDescriptor];
            msg_send_![render_pass_desc, retain];
            assert!(!render_pass_desc.is_null());
            for (i, color_img) in color_img.iter().enumerate() {
                let color_texture = self.textures.get(*color_img).texture;
                let color_attachment = msg_send_![msg_send_![render_pass_desc, colorAttachments], objectAtIndexedSubscript:i];
                msg_send_![color_attachment, setTexture: color_texture];
                msg_send_![color_attachment, setLoadAction: MTLLoadAction::Clear];
                // Multisample resolve: when the caller passes a resolve
                // texture for this attachment, downsample into it on
                // store. Required for any MSAA render target.
                if let Some(resolve_img) = resolve_img {
                    let resolve_texture = self.textures.get(resolve_img[i]).texture;
                    msg_send_![color_attachment, setResolveTexture: resolve_texture];
                    msg_send_![
                        color_attachment,
                        setStoreAction: MTLStoreAction::MultisampleResolve
                    ];
                } else {
                    msg_send_![color_attachment, setStoreAction: MTLStoreAction::Store];
                }
            }
            if let Some(depth_img) = depth_img {
                let depth_texture = self.textures.get(depth_img).texture;

                let depth_attachment = msg_send_![render_pass_desc, depthAttachment];
                msg_send_![depth_attachment, setTexture: depth_texture];
                msg_send_![depth_attachment, setLoadAction: MTLLoadAction::Clear];
                msg_send_![depth_attachment, setStoreAction: MTLStoreAction::Store];
                msg_send_![depth_attachment, setClearDepth:1.];

                let stencil_attachment = msg_send_![render_pass_desc, stencilAttachment];
                msg_send_![stencil_attachment, setTexture: depth_texture];
            }
            let pass = RenderPassInternal {
                render_pass_desc,
                texture: color_img.to_vec(),
                _depth_texture: depth_img,
            };

            self.passes.push(pass);

            RenderPass(self.passes.len() - 1)
        }
    }

    fn delete_render_pass(&mut self, render_pass: RenderPass) {
        let render_pass = &self.passes[render_pass.0];
        unsafe {
            msg_send_![render_pass.render_pass_desc, release];
        }
    }

    fn render_pass_color_attachments(&self, render_pass: RenderPass) -> &[TextureId] {
        &self.passes[render_pass.0].texture
    }

    fn new_buffer(&mut self, _: BufferType, _usage: BufferUsage, data: BufferSource) -> BufferId {
        let size = match &data {
            BufferSource::Slice(data) => data.size,
            BufferSource::Empty { size, .. } => *size,
        };
        // Cached on the `Buffer` so grow-on-demand allocations in
        // `buffer_update` match the original storage mode.
        let options = if matches!(data, BufferSource::Slice(_)) {
            MTLResourceOptions::StorageModeShared
        } else {
            #[cfg(target_os = "macos")]
            {
                MTLResourceOptions::CPUCacheModeWriteCombined
                    | MTLResourceOptions::StorageModeManaged
            }
            #[cfg(any(target_os = "ios", target_os = "tvos"))]
            {
                MTLResourceOptions::CPUCacheModeWriteCombined
            }
        };
        let buffer: ObjcId = if let BufferSource::Slice(data) = &data {
            debug_assert!(data.is_slice);
            let size = data.size as u64;
            unsafe {
                msg_send![self.device,
                          newBufferWithBytes:data.ptr
                          length:size
                          options:options]
            }
        } else {
            unsafe {
                msg_send![self.device,
                          newBufferWithLength:size
                          options:options]
            }
        };
        let buffer = Buffer {
            raw: vec![buffer],
            bound: vec![0],
            size,
            options,
            value: 0,
        };
        self.buffers.push(buffer);
        BufferId(self.buffers.len() - 1)
    }

    fn buffer_update(&mut self, buffer: BufferId, data: BufferSource) {
        let data = match data {
            BufferSource::Slice(data) => data,
            _ => panic!("buffer_update expects BufferSource::slice"),
        };
        let completed_frame = self.completed_frame;
        let buffer = &mut self.buffers[buffer.0];
        assert!(!buffer.raw.is_empty(), "buffer_update on a deleted buffer");
        assert!(data.size <= buffer.size);

        // Storage no draw may still read: the current one if it is free,
        // else any free one, else a new one.
        let free = |slot: usize| buffer.bound[slot] <= completed_frame;
        let slot = if free(buffer.value) {
            buffer.value
        } else if let Some(slot) = (0..buffer.raw.len()).find(|&slot| free(slot)) {
            slot
        } else {
            let new_slot: ObjcId = unsafe {
                msg_send![self.device,
                          newBufferWithLength:buffer.size
                          options:buffer.options]
            };
            buffer.raw.push(new_slot);
            buffer.bound.push(0);
            buffer.raw.len() - 1
        };

        unsafe {
            let dest: *mut std::ffi::c_void = msg_send![buffer.raw[slot], contents];
            std::ptr::copy(data.ptr, dest, data.size);

            #[cfg(target_os = "macos")]
            msg_send_![buffer.raw[slot], didModifyRange:NSRange::new(0, data.size as u64)];
        }
        buffer.value = slot;
    }

    fn new_shader(
        &mut self,
        shader: ShaderSource,
        _meta: ShaderMeta,
    ) -> Result<ShaderId, ShaderError> {
        unsafe {
            let program = match shader {
                ShaderSource::Msl { program } => program,
                _ => panic!("OpenGl source on Metal context"),
            };
            let shader = apple_util::str_to_nsstring(program);
            let mut error: ObjcId = nil;
            let library: ObjcId = msg_send![
                self.device,
                newLibraryWithSource: shader
                options:nil
                error: &mut error
            ];
            if library.is_null() {
                let description: ObjcId = msg_send![error, localizedDescription];
                let string = apple_util::nsstring_to_string(description);
                panic!("Shader {}", string);
            }

            let vertex_function: ObjcId = msg_send![library, newFunctionWithName: apple_util::str_to_nsstring("vertexShader")];
            assert!(!vertex_function.is_null());
            let fragment_function: ObjcId = msg_send![library, newFunctionWithName: apple_util::str_to_nsstring("fragmentShader")];
            assert!(!fragment_function.is_null());
            let shader = ShaderInternal {
                vertex_function,
                fragment_function,
            };
            self.shaders.push(shader);
            Ok(ShaderId(self.shaders.len() - 1))
        }
    }

    fn new_texture(
        &mut self,
        access: TextureAccess,
        bytes: TextureSource,
        params: TextureParams,
    ) -> TextureId {
        let descriptor = unsafe {
            msg_send_![class!(MTLTextureDescriptor),
                       texture2DDescriptorWithPixelFormat:MTLPixelFormat::from(params.format)
                       width: params.width as u64
                       height: params.height as u64
                       mipmapped: params.allocate_mipmaps as BOOL]
        };

        // unsafe {
        //     msg_send_![descriptor, retain];
        // }
        unsafe {
            msg_send_![descriptor, setCpuCacheMode: MTLCPUCacheMode::DefaultCache];

            if access == TextureAccess::RenderTarget {
                if params.format != TextureFormat::Depth {
                    // Match the view's `colorPixelFormat` — pipelines
                    // bake it and reject mismatched attachments, and
                    // MTKView's presentable formats are all `BGRA*` /
                    // `RGBA16Float` so honoring `RGBA8` literally
                    // would break every offscreen color target.
                    let view_pixel_format: MTLPixelFormat =
                        msg_send![self.view, colorPixelFormat];
                    msg_send_![descriptor, setPixelFormat: view_pixel_format];
                }
                msg_send_![descriptor, setStorageMode: MTLStorageMode::Private];
                if params.sample_count > 1 {
                    // MSAA target — render-only, no mipmaps, no
                    // shader-sample (the resolve texture is sampled
                    // instead).
                    msg_send_![
                        descriptor,
                        setTextureType: MTLTextureType::D2Multisample
                    ];
                    msg_send_![descriptor, setSampleCount: params.sample_count as u64];
                    msg_send_![descriptor, setMipmapLevelCount: 1u64];
                    msg_send_![
                        descriptor,
                        setUsage: MTLTextureUsage::RenderTarget as u64
                    ];
                } else {
                    msg_send_![
                        descriptor,
                        setUsage: MTLTextureUsage::RenderTarget as u64
                            | MTLTextureUsage::ShaderRead as u64
                            | MTLTextureUsage::ShaderWrite as u64
                    ];
                }
            } else {
                #[cfg(target_os = "macos")]
                {
                    msg_send_![descriptor, setUsage: MTLTextureUsage::ShaderRead];
                    msg_send_![descriptor, setStorageMode: MTLStorageMode::Managed];
                    msg_send_![
                        descriptor,
                        setResourceOptions: MTLResourceOptions::StorageModeManaged
                    ];
                }
                #[cfg(any(target_os = "ios", target_os = "tvos"))]
                {
                    msg_send_![descriptor, setStorageMode: MTLStorageMode::Shared];
                    msg_send_![
                        descriptor,
                        setResourceOptions: MTLResourceOptions::StorageModeShared
                    ];
                }
            }
        };

        match params.kind {
            TextureKind::Texture2D => {
                // on metal textureType2D is the default, nothing to do here
            }
            TextureKind::CubeMap => unsafe {
                msg_send_![descriptor, setTextureType: MTLTextureType::CubeArray];
            },
        }

        let texture = unsafe {
            // Objects from `new…` arrive owned: `delete_texture` releases
            // the descriptor, sampler and texture once each.
            let sampler_descriptor = msg_send_![class!(MTLSamplerDescriptor), new];
            let min_filter = match params.min_filter {
                FilterMode::Nearest => MTLSamplerMinMagFilter::Nearest,
                FilterMode::Linear => MTLSamplerMinMagFilter::Linear,
            };

            let mag_filter = match params.mag_filter {
                FilterMode::Nearest => MTLSamplerMinMagFilter::Nearest,
                FilterMode::Linear => MTLSamplerMinMagFilter::Linear,
            };

            let mipmap_filter = match params.mipmap_filter {
                MipmapFilterMode::None => MTLSamplerMipFilter::NotMipmapped,
                MipmapFilterMode::Nearest => MTLSamplerMipFilter::Nearest,
                MipmapFilterMode::Linear => MTLSamplerMipFilter::Linear,
            };
            msg_send_![sampler_descriptor, setMinFilter: min_filter];
            msg_send_![sampler_descriptor, setMagFilter: mag_filter];
            msg_send_![sampler_descriptor, setMipFilter: mipmap_filter];

            let sampler_state = msg_send_![
                self.device,
                newSamplerStateWithDescriptor: sampler_descriptor
            ];
            let raw_texture = msg_send_![self.device, newTextureWithDescriptor: descriptor];
            self.textures.0.push(Texture {
                sampler: sampler_state,
                texture: raw_texture,
                sampler_descriptor,
                params,
                bound: 0,
            });
            TextureId(TextureIdInner::Managed(self.textures.0.len() - 1))
        };

        match bytes {
            TextureSource::Empty => {}
            TextureSource::Bytes(bytes) => {
                assert_eq!(
                    params.format.size(params.width, params.height) as usize,
                    bytes.len()
                );

                self.texture_update_part(
                    texture,
                    0,
                    0,
                    params.width as _,
                    params.height as _,
                    bytes,
                );
            }
            TextureSource::Array(array) => {
                for (n, face) in array.iter().enumerate() {
                    for (mipmap_level, bytes) in face.iter().enumerate() {
                        let raw_texture = self.textures.get(texture).texture;
                        let region = MTLRegion {
                            origin: MTLOrigin {
                                x: 0_u64,
                                y: 0_u64,
                                z: 0,
                            },
                            size: MTLSize {
                                width: params.width as u64,
                                height: params.height as u64,
                                depth: 1,
                            },
                        };
                        assert!(bytes.len() as u32 == params.width * params.height * 4);
                        unsafe {
                            msg_send_![raw_texture, replaceRegion:region
                                  mipmapLevel:mipmap_level
                                  slice: n
                                  withBytes:bytes.as_ptr()
                                  bytesPerRow:(params.width * 4) as u64
                                  bytesPerImage:0u64
                            ];
                        }
                    }
                }
            }
        }
        texture
    }

    fn texture_update_part(
        &mut self,
        texture: TextureId,
        x_offset: i32,
        y_offset: i32,
        width: i32,
        height: i32,
        bytes: &[u8],
    ) {
        let Texture {
            texture: raw_texture,
            bound,
            ..
        } = self.textures.get(texture);
        let region = MTLRegion {
            origin: MTLOrigin {
                x: x_offset as u64,
                y: y_offset as u64,
                z: 0,
            },
            size: MTLSize {
                width: width as u64,
                height: height as u64,
                depth: 1,
            },
        };
        let bytes_per_row = (width * 4) as u64;
        let storage_mode: u64 = unsafe { msg_send![raw_texture, storageMode] };
        let mid_pass =
            (self.render_encoder.is_some() || self.unopened.is_some()) && !self.pending_end_encoder;
        let in_use = bound > self.completed_frame;
        // Writing from the CPU would change what draws this frame, or a frame
        // the GPU may still be running, have already sampled. Copying on the
        // GPU orders the write after them.
        if (in_use || storage_mode == MTL_STORAGE_MODE_PRIVATE) && !mid_pass {
            self.really_end_encoder();
            let length = bytes_per_row * height as u64;
            let (staging, offset, owned) = self.stage(&bytes[..length as usize]);
            unsafe {
                if self.command_buffer.is_none() {
                    self.command_buffer = Some(msg_send![self.command_queue, commandBuffer]);
                }
                let command_buffer = self.command_buffer.unwrap();
                let encoder = msg_send_![command_buffer, blitCommandEncoder];
                msg_send_![encoder, copyFromBuffer: staging
                           sourceOffset: offset
                           sourceBytesPerRow: bytes_per_row
                           sourceBytesPerImage: length
                           sourceSize: region.size
                           toTexture: raw_texture
                           destinationSlice: 0u64
                           destinationLevel: 0u64
                           destinationOrigin: region.origin];
                metal_calls::end_encoding(encoder);
                if owned {
                    // The command buffer keeps it until the copy runs.
                    msg_send_![staging, release];
                }
            }
            // Later updates stay ordered after this copy until it has run.
            self.textures.get_mut(texture).bound = self.frame;
            return;
        }
        // A copy can't start inside a render pass, so let earlier frames
        // finish before writing from the CPU.
        if in_use {
            self.wait_for_frames_in_flight();
        }
        unsafe {
            msg_send_![raw_texture, replaceRegion:region
                       mipmapLevel:0u64
                       withBytes:bytes.as_ptr()
                       bytesPerRow:bytes_per_row];
        }
    }

    fn new_pipeline(
        &mut self,
        buffer_layout: &[BufferLayout],
        attributes: &[VertexAttribute],
        shader: ShaderId,
        params: PipelineParams,
    ) -> Pipeline {
        unsafe {
            let shader_internal = &self.shaders[shader.0];

            let vertex_descriptor: ObjcId =
                msg_send![class!(MTLVertexDescriptor), vertexDescriptor];

            let attribute = |i, buffer_index, offset, format: MTLVertexFormat| {
                let mtl_attribute_desc = msg_send_![
                    msg_send_![vertex_descriptor, attributes],
                    objectAtIndexedSubscript: i
                ];
                msg_send_![mtl_attribute_desc, setBufferIndex: buffer_index];
                msg_send_![mtl_attribute_desc, setOffset: offset];
                msg_send_![mtl_attribute_desc, setFormat: format];
            };
            let layout = |i, step_func: VertexStep, stride, step_rate| {
                let mtl_buffer_desc = msg_send_![
                    msg_send_![vertex_descriptor, layouts],
                    objectAtIndexedSubscript: i
                ];
                let step_func: MTLVertexStepFunction = step_func.into();
                msg_send_![mtl_buffer_desc, setStride: stride];
                msg_send_![mtl_buffer_desc, setStepFunction: step_func];
                msg_send_![mtl_buffer_desc, setStepRate: step_rate];
            };

            let mut offsets = [0u64; 50];
            for (i, a) in attributes.iter().enumerate() {
                let offset = &mut offsets[a.buffer_index];
                attribute(
                    i as u64,
                    a.buffer_index as u64 + 1,
                    *offset,
                    a.format.into(),
                );
                *offset += a.format.size_bytes() as u64;
            }
            for (i, buffer) in buffer_layout.iter().enumerate() {
                layout(
                    i as u64 + 1,
                    buffer.step_func,
                    if buffer.stride == 0 {
                        offsets[i]
                    } else {
                        buffer.stride as u64
                    },
                    buffer.step_rate as u64,
                );
            }

            let descriptor = msg_send_![class!(MTLRenderPipelineDescriptor), new];
            msg_send_![descriptor, setVertexFunction:shader_internal.vertex_function];
            msg_send_![descriptor, setFragmentFunction:shader_internal.fragment_function];
            msg_send_![descriptor, setVertexDescriptor: vertex_descriptor];
            // Only attachment 0 — the backend has no MRT path and
            // setting attachment 1 to a non-Invalid pixelFormat
            // fails Metal validation when no texture is bound.
            let color_attachments = msg_send_![descriptor, colorAttachments];
            for i in 0..1usize {
                let color_attachment = msg_send_![color_attachments, objectAtIndexedSubscript: i];
                let view_pixel_format: MTLPixelFormat = msg_send![self.view, colorPixelFormat];
                msg_send_![color_attachment, setPixelFormat: view_pixel_format];
                if let Some(color_blend) = params.color_blend {
                    msg_send_![color_attachment, setBlendingEnabled: true];

                    let BlendState {
                        equation: eq_rgb,
                        sfactor: src_rgb,
                        dfactor: dst_rgb,
                    } = color_blend;
                    let BlendState {
                        equation: eq_alpha,
                        sfactor: src_alpha,
                        dfactor: dst_alpha,
                    } = color_blend;
                    msg_send_![
                        color_attachment,
                        setRgbBlendOperation: MTLBlendOperation::from(eq_rgb)
                    ];
                    msg_send_![
                        color_attachment,
                        setAlphaBlendOperation: MTLBlendOperation::from(eq_alpha)
                    ];
                    msg_send_![
                        color_attachment,
                        setSourceRGBBlendFactor: MTLBlendFactor::from(src_rgb)
                    ];
                    msg_send_![
                        color_attachment,
                        setSourceRGBBlendFactor: MTLBlendFactor::from(src_rgb)
                    ];
                    msg_send_![
                        color_attachment,
                        setSourceAlphaBlendFactor: MTLBlendFactor::from(src_alpha)
                    ];
                    msg_send_![
                        color_attachment,
                        setDestinationRGBBlendFactor: MTLBlendFactor::from(dst_rgb)
                    ];
                    msg_send_![
                        color_attachment,
                        setDestinationAlphaBlendFactor: MTLBlendFactor::from(dst_alpha)
                    ];
                }
            }
            // Pipeline depth/stencil formats must match whatever
            // render pass uses this pipeline. MTKView reports
            // `Invalid` when no depth/stencil is configured —
            // leave the descriptor's defaults (also `Invalid`)
            // alone in that case; otherwise mirror the view.
            let view_depth_stencil_format: MTLPixelFormat =
                msg_send![self.view, depthStencilPixelFormat];
            if view_depth_stencil_format != MTLPixelFormat::Invalid {
                msg_send_![
                    descriptor,
                    setDepthAttachmentPixelFormat: view_depth_stencil_format
                ];
                msg_send_![
                    descriptor,
                    setStencilAttachmentPixelFormat: view_depth_stencil_format
                ];
            }
            // Pipeline sampleCount must match every render-pass
            // color attachment it binds to; use the view's as the
            // canonical app-wide value.
            let view_sample_count: u64 = msg_send![self.view, sampleCount];
            msg_send_![descriptor, setSampleCount: view_sample_count];

            let mut error: ObjcId = nil;
            let pipeline_state = metal_calls::new_pipeline(self.device, descriptor, &mut error);
            if pipeline_state.is_null() {
                let description: ObjcId = msg_send![error, localizedDescription];
                let string = apple_util::nsstring_to_string(description);
                panic!("newRenderPipelineStateWithDescriptor error: {}", string);
            }

            let depth_stencil_desc = msg_send_![class!(MTLDepthStencilDescriptor), new];
            msg_send_![depth_stencil_desc, setDepthWriteEnabled: BOOL::from(params.depth_write)];
            msg_send_![depth_stencil_desc, setDepthCompareFunction: MTLCompareFunction::from(params.depth_test)];

            // if let Some(stencil_test) = params.stencil_test {
            //     let back_face_stencil_desc = StencilDescriptor::new();
            //     back_face_stencil_desc.set_stencil_compare_function(stencil_test.back.test_func.into());
            //     back_face_stencil_desc.set_stencil_failure_operation(stencil_test.back.fail_op.into());
            //     back_face_stencil_desc
            //         .set_depth_failure_operation(stencil_test.back.depth_fail_op.into());
            //     back_face_stencil_desc.set_read_mask(stencil_test.back.test_mask);
            //     back_face_stencil_desc.set_write_mask(stencil_test.back.write_mask);

            //     depth_stencil_desc.set_back_face_stencil(Some(back_face_stencil_desc.as_ref()));

            //     let front_face_stencil_desc = StencilDescriptor::new();
            //     front_face_stencil_desc
            //         .set_stencil_compare_function(stencil_test.front.test_func.into());
            //     front_face_stencil_desc
            //         .set_stencil_failure_operation(stencil_test.front.fail_op.into());
            //     front_face_stencil_desc
            //         .set_depth_failure_operation(stencil_test.front.depth_fail_op.into());
            //     front_face_stencil_desc.set_read_mask(stencil_test.front.test_mask);
            //     front_face_stencil_desc.set_write_mask(stencil_test.front.write_mask);

            //     depth_stencil_desc.set_front_face_stencil(Some(front_face_stencil_desc.as_ref()))
            // }

            let depth_stencil_state = msg_send_![
                self.device,
                newDepthStencilStateWithDescriptor: depth_stencil_desc
            ];

            let pipeline = PipelineInternal {
                pipeline_state,
                depth_stencil_state,
                //layout: buffer_layout.to_vec(),
                //attributes: vertex_layout,
                _shader: shader,
                //params,
            };

            self.pipelines.push(pipeline);

            Pipeline(self.pipelines.len() - 1)
        }
    }

    fn apply_pipeline(&mut self, pipeline: &Pipeline) {
        self.open_encoder();
        assert!(
            self.render_encoder.is_some(),
            "apply_pipeline before begin_pass"
        );
        let render_encoder = self.render_encoder.unwrap();

        unsafe {
            self.current_pipeline = Some(*pipeline);
            let pipeline = &self.pipelines[pipeline.0];

            metal_calls::set_pipeline(
                render_encoder,
                pipeline.pipeline_state,
                pipeline.depth_stencil_state,
            );
            // render_encoder.set_front_facing_winding(pipeline.params.front_face_order.into());
            // render_encoder.set_cull_mode(pipeline.params.cull_face.into());
        }
    }

    fn apply_bindings_from_slice(
        &mut self,
        vertex_buffers: &[BufferId],
        index_buffer: BufferId,
        textures: &[TextureId],
    ) {
        self.open_encoder();
        assert!(
            self.render_encoder.is_some(),
            "apply_bindings before begin_pass"
        );

        unsafe {
            let render_encoder = self.render_encoder.unwrap();
            for (index, vertex_buffer) in vertex_buffers.iter().enumerate() {
                let buffer = &mut self.buffers[vertex_buffer.0];
                assert!(!buffer.raw.is_empty(), "apply_bindings with a deleted buffer");
                metal_calls::bind_vertices(render_encoder, buffer.raw[buffer.value], index + 1);
                buffer.bound[buffer.value] = self.frame;
            }
            let index_buffer = &mut self.buffers[index_buffer.0];
            assert!(!index_buffer.raw.is_empty(), "apply_bindings with a deleted buffer");
            self.index_buffer = Some(index_buffer.raw[index_buffer.value]);
            index_buffer.bound[index_buffer.value] = self.frame;

            let img_count = textures.len();
            if img_count > 0 {
                for (n, img) in textures.iter().enumerate() {
                    let entry = self.textures.get_mut(*img);
                    entry.bound = self.frame;
                    let Texture {
                        sampler, texture, ..
                    } = *entry;
                    metal_calls::bind_texture(render_encoder, texture, sampler, n);
                }
            }
        }
    }

    fn apply_uniforms_from_bytes(&mut self, uniform_ptr: *const u8, size: usize) {
        assert!(
            self.current_pipeline.is_some(),
            "apply_uniforms before apply_pipeline"
        );
        self.open_encoder();
        assert!(
            self.render_encoder.is_some(),
            "apply_uniforms before begin_pass"
        );

        let render_encoder = self.render_encoder.unwrap();

        assert!(size < MAX_UNIFORM_BUFFER_SIZE as usize);

        assert!(self.current_ub_offset + size as u64 <= MAX_UNIFORM_BUFFER_SIZE);

        let buffer = self.uniform_buffers[self.frame as usize % self.frames_in_flight];
        unsafe {
            let dest: *mut std::ffi::c_void = msg_send![buffer, contents];
            std::ptr::copy(
                uniform_ptr as _,
                dest.add(self.current_ub_offset as usize),
                size,
            );

            #[cfg(target_os = "macos")]
            msg_send_![buffer, didModifyRange:NSRange::new(self.current_ub_offset, size as u64)];

            metal_calls::bind_uniforms(render_encoder, buffer, self.current_ub_offset as usize);
        }
        self.current_ub_offset = roundup_ub_buffer(self.current_ub_offset + size as u64);
    }

    fn begin_default_pass(&mut self, action: PassAction) {
        self.begin_pass(None, action)
    }

    fn begin_pass(&mut self, pass: Option<RenderPass>, action: PassAction) {
        let load = match action {
            PassAction::Clear { color, .. } => Load::Clear(color),
            PassAction::Nothing => Load::Keep,
        };
        // An ended pass with nothing encoded on the same target merges
        // with this one: a later clear replaces its load, and keeping
        // the contents keeps its clear.
        if self.pending_end_encoder && self.current_pass_target == Some(pass) {
            if let Some((_, pending)) = self.unopened.as_mut() {
                if let Load::Clear(_) = load {
                    *pending = load;
                }
                self.pending_end_encoder = false;
                return;
            }
        }
        // Reuse the deferred encoder if this begin continues the
        // same target with a load-style action — collapses the
        // per-draw-call begin/end pattern (e.g. macroquad's) into
        // one Metal pass, avoiding a store + (for MSAA) resolve
        // per draw on tile-based GPUs.
        if self.pending_end_encoder
            && self.current_pass_target == Some(pass)
            && matches!(load, Load::Keep)
        {
            self.pending_end_encoder = false;
            return;
        }
        if self.pending_end_encoder {
            self.really_end_encoder();
        }
        self.unopened = Some((pass, load));
        self.current_pass_target = Some(pass);
        self.pending_end_encoder = false;
    }

    fn end_render_pass(&mut self) {
        assert!(
            self.render_encoder.is_some() || self.unopened.is_some(),
            "end_render_pass unpaired with begin_render_pass!"
        );

        // Defer `endEncoding`; see `begin_pass` for the reuse rule.
        // Anything that breaks the merge invariant runs
        // `really_end_encoder` first.
        self.pending_end_encoder = true;
        self.index_buffer = None;
    }
    fn draw(&self, base_element: i32, num_elements: i32, num_instances: i32) {
        assert!(self.render_encoder.is_some(), "draw before begin_pass!");
        let render_encoder = self.render_encoder.unwrap();
        assert!(self.index_buffer.is_some());
        let index_buffer = self.index_buffer.unwrap();

        assert!(base_element == 0); // TODO: figure indexBufferOffset/baseVertex
        unsafe {
            metal_calls::draw(
                render_encoder,
                index_buffer,
                num_elements as usize,
                num_instances as usize,
            );
        }
    }

    fn delete_shader(&mut self, _shader: ShaderId) {
        // TODO: place holder
    }
    fn delete_pipeline(&mut self, _pipeline: Pipeline) {
        // TODO: place holder
    }

    fn commit_frame(&mut self) {
        // Flush the deferred `endEncoding` from the last
        // `end_render_pass`, and encode a pass that only cleared.
        if self.pending_end_encoder || self.unopened.is_some() {
            self.really_end_encoder();
        }
        unsafe {
            assert!(!self.command_queue.is_null());
            let drawable = if self.screen_missing {
                nil
            } else {
                msg_send_![self.view, currentDrawable]
            };
            //msg_send_![drawable, retain];
            let command_buffer = self.command_buffer.unwrap();
            if !drawable.is_null() {
                #[cfg(not(target_os = "macos"))]
                metal_calls::present(command_buffer, drawable);
                // A frame with a target time is shown at it. Otherwise a frame
                // paced to every `n`th refresh holds for all `n`, so a late one
                // doesn't leave its neighbours on screen unevenly.
                #[cfg(target_os = "macos")]
                {
                    let (at, hold) = {
                        let d = crate::native_display().lock().unwrap();
                        (d.present_at, d.present_min_duration)
                    };
                    match (at, hold) {
                        (Some(time), _) => {
                            metal_calls::present_at(command_buffer, drawable, time);
                        }
                        (None, Some(duration)) => {
                            metal_calls::present_after(command_buffer, drawable, duration);
                        }
                        (None, None) => metal_calls::present(command_buffer, drawable),
                    }
                }
            }
            metal_calls::commit(command_buffer);
            msg_send_![command_buffer, retain];
            self.in_flight.push_back((self.frame, command_buffer));
            // The next frame reuses the oldest frame's uniform buffer, so
            // that frame has to be finished first.
            while self.in_flight.len() >= self.frames_in_flight {
                self.wait_for_oldest_frame();
            }
        }
        self.frame += 1;
        self.current_ub_offset = 0;
        self.current_pipeline = None;
        self.command_buffer = None;
        self.screen_missing = false;
        self.release_deleted_textures();
    }
}
