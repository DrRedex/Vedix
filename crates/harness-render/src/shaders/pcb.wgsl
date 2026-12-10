// 2D PCB Instanced SDF + Filled Polygon Shader

struct PcbCameraUniform {
    ortho_proj: mat4x4<f32>,
    // .x = zoom_px_per_mm, .y = inv_viewport_w, .z = inv_viewport_h, .w = unused
    viewport_params: vec4<f32>,
};

@group(0) @binding(0)
var<uniform> u_pcb: PcbCameraUniform;

struct PcbInstance {
    // kind 0 (capsule/track): (x0, y0, x1, y1)
    // kind 1 (roundrect/rect pad): (cx, cy, half_w, half_h)
    // kind 2 (circle/oval pad): (cx, cy, half_w, half_h)
    // kind 3 (via+drill): (cx, cy, outer_r, drill_r)
    // kind 4 (marker pin): (cx, cy, screen_radius_px, 0.0)
    @location(0) p0_p1: vec4<f32>,
    // .x = kind, .y = radius / corner_r / half_width, .z = drill_radius, .w = rotation_rad
    @location(1) params: vec4<f32>,
    // Layer / element RGBA
    @location(2) color: vec4<f32>,
    // .x = layer_id, .y = net_id, .z = selected (0/1), .w = unused
    @location(3) flags: vec4<u32>,
};

struct SdfVertexOut {
    @builtin(position) clip_pos: vec4<f32>,
    @location(0) world_pos: vec2<f32>,
    @location(1) p0_p1: vec4<f32>,
    @location(2) params: vec4<f32>,
    @location(3) color: vec4<f32>,
    @location(4) flags: vec4<u32>,
};

struct PolyVertexIn {
    @location(0) position: vec2<f32>,
    @location(1) color: vec4<f32>,
};

struct PolyVertexOut {
    @builtin(position) clip_pos: vec4<f32>,
    @location(0) color: vec4<f32>,
};

fn rotate_2d(p: vec2<f32>, angle: f32) -> vec2<f32> {
    let c = cos(angle);
    let s = sin(angle);
    return vec2<f32>(p.x * c - p.y * s, p.x * s + p.y * c);
}

fn sd_segment(p: vec2<f32>, a: vec2<f32>, b: vec2<f32>) -> f32 {
    let pa = p - a;
    let ba = b - a;
    let denom = max(dot(ba, ba), 1e-8);
    let h = clamp(dot(pa, ba) / denom, 0.0, 1.0);
    return length(pa - ba * h);
}

fn sd_round_box(p: vec2<f32>, b: vec2<f32>, r: f32) -> f32 {
    let q = abs(p) - b + vec2<f32>(r);
    return length(max(q, vec2<f32>(0.0))) + min(max(q.x, q.y), 0.0) - r;
}

@vertex
fn vs_sdf(
    @builtin(vertex_index) vert_idx: u32,
    inst: PcbInstance,
) -> SdfVertexOut {
    // 6-vertex unit quad in [-1, 1]^2
    var corners = array<vec2<f32>, 6>(
        vec2<f32>(-1.0, -1.0),
        vec2<f32>( 1.0, -1.0),
        vec2<f32>( 1.0,  1.0),
        vec2<f32>(-1.0, -1.0),
        vec2<f32>( 1.0,  1.0),
        vec2<f32>(-1.0,  1.0),
    );
    let corner = corners[vert_idx];
    let aa_pad_mm = 2.5 / max(u_pcb.viewport_params.x, 0.01);
    let kind = u32(inst.params.x + 0.5);

    var world = vec2<f32>(0.0);
    if (kind == 0u) {
        // Capsule/track segment
        let bmin = min(inst.p0_p1.xy, inst.p0_p1.zw) - vec2<f32>(inst.params.y + aa_pad_mm);
        let bmax = max(inst.p0_p1.xy, inst.p0_p1.zw) + vec2<f32>(inst.params.y + aa_pad_mm);
        let center = (bmin + bmax) * 0.5;
        let half = (bmax - bmin) * 0.5;
        world = center + corner * half;
    } else if (kind == 3u) {
        // Via + drill
        let r = max(inst.p0_p1.z, inst.p0_p1.w) + aa_pad_mm;
        world = inst.p0_p1.xy + corner * r;
    } else if (kind == 4u) {
        // Screen-space sized ERC/DRC marker pin
        let r_mm = inst.p0_p1.z / max(u_pcb.viewport_params.x, 0.01) + aa_pad_mm;
        world = inst.p0_p1.xy + corner * r_mm;
    } else {
        // Pad (roundrect/rect or circle/oval) - expand around rotated extents
        let hw = inst.p0_p1.z;
        let hh = inst.p0_p1.w;
        let c = abs(cos(inst.params.w));
        let s = abs(sin(inst.params.w));
        let ext = vec2<f32>(hw * c + hh * s, hw * s + hh * c) + vec2<f32>(aa_pad_mm);
        world = inst.p0_p1.xy + corner * ext;
    }

    var out: SdfVertexOut;
    out.clip_pos = u_pcb.ortho_proj * vec4<f32>(world, 0.0, 1.0);
    out.world_pos = world;
    out.p0_p1 = inst.p0_p1;
    out.params = inst.params;
    out.color = inst.color;
    out.flags = inst.flags;
    return out;
}

@fragment
fn fs_sdf(in: SdfVertexOut) -> @location(0) vec4<f32> {
    let kind = u32(in.params.x + 0.5);
    var dist = 0.0;
    var out_color = in.color;

    if (kind == 0u) {
        dist = sd_segment(in.world_pos, in.p0_p1.xy, in.p0_p1.zw) - in.params.y;
    } else if (kind == 1u) {
        let local = rotate_2d(in.world_pos - in.p0_p1.xy, -in.params.w);
        dist = sd_round_box(local, in.p0_p1.zw, in.params.y);
        if (in.params.z > 0.0) {
            let hole = length(local) - in.params.z;
            if (hole < 0.0) {
                out_color = vec4<f32>(0.06, 0.07, 0.09, out_color.a);
            }
        }
    } else if (kind == 2u) {
        let local = rotate_2d(in.world_pos - in.p0_p1.xy, -in.params.w);
        let half = max(in.p0_p1.zw, vec2<f32>(1e-5));
        let min_r = min(half.x, half.y);
        dist = sd_round_box(local, half, min_r);
        if (in.params.z > 0.0) {
            let hole = length(local) - in.params.z;
            if (hole < 0.0) {
                out_color = vec4<f32>(0.06, 0.07, 0.09, out_color.a);
            }
        }
    } else if (kind == 3u) {
        let r_len = length(in.world_pos - in.p0_p1.xy);
        dist = r_len - in.p0_p1.z;
        let drill_d = r_len - in.p0_p1.w;
        if (drill_d < 0.0) {
            out_color = vec4<f32>(0.05, 0.06, 0.08, out_color.a);
        }
    } else {
        // ERC/DRC marker pin: diamond/ring with bright core
        let r_mm = in.p0_p1.z / max(u_pcb.viewport_params.x, 0.01);
        let d_len = length(in.world_pos - in.p0_p1.xy);
        dist = d_len - r_mm;
        let inner = abs(d_len - r_mm * 0.65) - r_mm * 0.14;
        let center_dot = d_len - r_mm * 0.28;
        if (inner > 0.0 && center_dot > 0.0) {
            out_color.a *= 0.28;
        }
    }

    if (in.flags.z != 0u) {
        out_color = mix(out_color, vec4<f32>(1.0, 0.95, 0.35, out_color.a), 0.5);
    }

    let aa = max(fwidth(dist), 1e-5);
    let alpha = 1.0 - smoothstep(-aa * 0.5, aa * 0.5, dist);
    if (alpha <= 0.005) {
        discard;
    }
    return vec4<f32>(out_color.rgb, out_color.a * alpha);
}

@vertex
fn vs_poly(in: PolyVertexIn) -> PolyVertexOut {
    var out: PolyVertexOut;
    out.clip_pos = u_pcb.ortho_proj * vec4<f32>(in.position, 0.0, 1.0);
    out.color = in.color;
    return out;
}

@fragment
fn fs_poly(in: PolyVertexOut) -> @location(0) vec4<f32> {
    return in.color;
}
