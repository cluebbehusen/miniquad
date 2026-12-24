// The Metal calls that throw when a GPU lacks what they ask for.
//
// An exception that unwinds into Rust aborts at the nearest callback, and the
// crash report shows neither the exception nor the call that threw it. Caught
// here, it ends the app as an uncaught exception does in an Objective-C app,
// so the report holds the stack it was thrown from, and may hold its name and
// reason. One that Metal catches for itself never gets this far.
//
// Rust holds what these return as plain pointers, so this file is compiled
// without ARC.

#import <Metal/Metal.h>
#import <QuartzCore/CAMetalLayer.h>
#import <objc/objc-exception.h>

#define OR_TERMINATE(...)        \
    @try {                       \
        __VA_ARGS__;             \
    } @catch (id exception) {    \
        objc_terminate();        \
    }

NS_RETURNS_RETAINED
id<MTLRenderPipelineState> miniquad_metal_new_pipeline(
    id<MTLDevice> device, MTLRenderPipelineDescriptor *descriptor, NSError **error) {
    OR_TERMINATE(return [device newRenderPipelineStateWithDescriptor:descriptor error:error])
}

id<MTLRenderCommandEncoder> miniquad_metal_open_pass(id<MTLCommandBuffer> commands,
                                                     MTLRenderPassDescriptor *descriptor) {
    OR_TERMINATE(return [commands renderCommandEncoderWithDescriptor:descriptor])
}

void miniquad_metal_set_pipeline(id<MTLRenderCommandEncoder> encoder,
                                 id<MTLRenderPipelineState> pipeline,
                                 id<MTLDepthStencilState> depth) {
    OR_TERMINATE([encoder setRenderPipelineState:pipeline];
                 [encoder setDepthStencilState:depth])
}

void miniquad_metal_bind_vertices(id<MTLRenderCommandEncoder> encoder, id<MTLBuffer> buffer,
                                  NSUInteger index) {
    OR_TERMINATE([encoder setVertexBuffer:buffer offset:0 atIndex:index])
}

void miniquad_metal_bind_texture(id<MTLRenderCommandEncoder> encoder, id<MTLTexture> texture,
                                 id<MTLSamplerState> sampler, NSUInteger index) {
    OR_TERMINATE([encoder setFragmentSamplerState:sampler atIndex:index];
                 [encoder setFragmentTexture:texture atIndex:index])
}

void miniquad_metal_bind_uniforms(id<MTLRenderCommandEncoder> encoder, id<MTLBuffer> buffer,
                                  NSUInteger offset) {
    OR_TERMINATE([encoder setVertexBuffer:buffer offset:offset atIndex:0];
                 [encoder setFragmentBuffer:buffer offset:offset atIndex:0])
}

// Not the variant that takes a base vertex and instance: GPUs before Apple3,
// such as the Apple TV HD's A8, throw at it even when both are zero.
void miniquad_metal_draw(id<MTLRenderCommandEncoder> encoder, id<MTLBuffer> indices,
                         NSUInteger count, NSUInteger instances) {
    OR_TERMINATE([encoder drawIndexedPrimitives:MTLPrimitiveTypeTriangle
                                     indexCount:count
                                      indexType:MTLIndexTypeUInt16
                                    indexBuffer:indices
                              indexBufferOffset:0
                                  instanceCount:instances])
}

void miniquad_metal_end_encoding(id<MTLCommandEncoder> encoder) {
    OR_TERMINATE([encoder endEncoding])
}

void miniquad_metal_present(id<MTLCommandBuffer> commands, id<CAMetalDrawable> drawable) {
    OR_TERMINATE([commands presentDrawable:drawable])
}

#if TARGET_OS_OSX
void miniquad_metal_present_at(id<MTLCommandBuffer> commands, id<CAMetalDrawable> drawable,
                               CFTimeInterval time) {
    OR_TERMINATE([commands presentDrawable:drawable atTime:time])
}

void miniquad_metal_present_after(id<MTLCommandBuffer> commands, id<CAMetalDrawable> drawable,
                                  CFTimeInterval duration) {
    OR_TERMINATE([commands presentDrawable:drawable afterMinimumDuration:duration])
}
#endif

void miniquad_metal_commit(id<MTLCommandBuffer> commands) {
    OR_TERMINATE([commands commit])
}
