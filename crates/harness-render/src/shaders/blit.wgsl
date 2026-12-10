// Fullscreen textured triangle blit from off-screen 3D CAD render target into egui render pass

@group(0) @binding(0)
var t_blit: texture_2d<f32>;
@group(0) @binding(1)
var s_blit: sampler;

struct BlitVertexOut {
    @builtin(position) clip_pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

@vertex
fn vs_blit(@builtin(vertex_index) vertex_idx: u32) -> BlitVertexOut {
    var out: BlitVertexOut;
    let x = f32((vertex_idx << 1u) & 2u) * 2.0 - 1.0;
    let y = f32(vertex_idx & 2u) * 2.0 - 1.0;
    out.clip_pos = vec4<f32>(x, y, 0.0, 1.0);
    out.uv = vec2<f32>(x * 0.5 + 0.5, 0.5 - y * 0.5);
    return out;
}

@fragment
fn fs_blit(in: BlitVertexOut) -> @location(0) vec4<f32> {
    return textureSample(t_blit, s_blit, in.uv);
}
