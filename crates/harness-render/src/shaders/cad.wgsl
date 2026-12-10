// 3D CAD Shaded PBR / Blinn-Phong + Section Clip Plane + Scalar Colormap + Overlays

struct CameraUniform {
    view_proj: mat4x4<f32>,
    // .xyz = camera eye position in world space, .w = shading mode (0.0 = PBR, 1.0 = Blinn-Phong)
    camera_pos: vec4<f32>,
    // .xyz = unit clip plane normal, .w = plane offset d (clip when dot(p, n) + d < 0).
    // Zero normal disables clipping.
    clip_plane: vec4<f32>,
    // .x = min scalar, .y = inv_span (1.0 / (max - min)), .z = colormap id (0..3), .w = enabled (0/1)
    scalar_params: vec4<f32>,
    // .xyz = key light direction (towards light), .w = ambient intensity
    light_dir: vec4<f32>,
    // Section interior fill RGBA
    section_color: vec4<f32>,
};

struct MaterialUniform {
    base_color: vec4<f32>,
    // .x = metallic, .y = roughness, .z = highlight_mix, .w = unused
    pbr_params: vec4<f32>,
};

@group(0) @binding(0)
var<uniform> u_cam: CameraUniform;

@group(1) @binding(0)
var<uniform> u_mat: MaterialUniform;

struct ShadedVertexIn {
    @location(0) position: vec3<f32>,
    @location(1) normal: vec3<f32>,
    @location(2) color: vec3<f32>,
    @location(3) scalar: f32,
};

struct ShadedVertexOut {
    @builtin(position) clip_pos: vec4<f32>,
    @location(0) world_pos: vec3<f32>,
    @location(1) world_normal: vec3<f32>,
    @location(2) vertex_color: vec3<f32>,
    @location(3) scalar: f32,
};

struct LineVertexIn {
    @location(0) position: vec3<f32>,
    @location(1) color: vec4<f32>,
};

struct LineVertexOut {
    @builtin(position) clip_pos: vec4<f32>,
    @location(0) world_pos: vec3<f32>,
    @location(1) color: vec4<f32>,
};

struct CollisionVertexIn {
    @location(0) position: vec3<f32>,
};

struct CollisionVertexOut {
    @builtin(position) clip_pos: vec4<f32>,
    @location(0) world_pos: vec3<f32>,
};

fn clip_enabled() -> bool {
    return dot(u_cam.clip_plane.xyz, u_cam.clip_plane.xyz) > 0.0001;
}

fn is_clipped(world_pos: vec3<f32>) -> bool {
    if (!clip_enabled()) {
        return false;
    }
    return (dot(world_pos, u_cam.clip_plane.xyz) + u_cam.clip_plane.w) < 0.0;
}

fn eval_viridis(t: f32) -> vec3<f32> {
    let c0 = vec3<f32>(0.277727, 0.005407, 0.334099);
    let c1 = vec3<f32>(0.105093, 1.404613, 1.384590);
    let c2 = vec3<f32>(-0.330861, 0.214847, 0.095095);
    let c3 = vec3<f32>(-4.634230, -5.799100, -19.332440);
    let c4 = vec3<f32>(6.228269, 14.179933, 56.690552);
    let c5 = vec3<f32>(4.776384, -13.745145, -65.353032);
    let c6 = vec3<f32>(-5.435455, 4.645852, 26.312435);
    return clamp(c0 + t * (c1 + t * (c2 + t * (c3 + t * (c4 + t * (c5 + t * c6))))), vec3<f32>(0.0), vec3<f32>(1.0));
}

fn eval_inferno(t: f32) -> vec3<f32> {
    let c0 = vec3<f32>(0.000218, 0.001651, -0.019480);
    let c1 = vec3<f32>(0.106513, 0.563956, 3.932712);
    let c2 = vec3<f32>(11.602493, -3.972853, -15.942394);
    let c3 = vec3<f32>(-41.703996, 17.436398, 44.354145);
    let c4 = vec3<f32>(77.162935, -33.402358, -81.807309);
    let c5 = vec3<f32>(-71.319428, 32.626064, 73.209519);
    let c6 = vec3<f32>(25.131126, -12.242668, -23.070325);
    return clamp(c0 + t * (c1 + t * (c2 + t * (c3 + t * (c4 + t * (c5 + t * c6))))), vec3<f32>(0.0), vec3<f32>(1.0));
}

fn eval_turbo(t: f32) -> vec3<f32> {
    let r4 = vec4<f32>(0.135721, 4.615392, -42.660322, 132.131082);
    let r2 = vec2<f32>(-152.942393, 59.286379);
    let g4 = vec4<f32>(0.091402, 2.194188, 4.842966, -14.185033);
    let g2 = vec2<f32>(4.277298, 2.829566);
    let b4 = vec4<f32>(0.106673, 12.641946, -60.582048, 110.362767);
    let b2 = vec2<f32>(-89.903109, 27.348249);
    let v4 = vec4<f32>(1.0, t, t * t, t * t * t);
    let v2 = v4.zw * (t * t);
    return clamp(vec3<f32>(
        dot(v4, r4) + dot(v2, r2),
        dot(v4, g4) + dot(v2, g2),
        dot(v4, b4) + dot(v2, b2),
    ), vec3<f32>(0.0), vec3<f32>(1.0));
}

fn eval_coolwarm(t: f32) -> vec3<f32> {
    let cold = vec3<f32>(0.230, 0.299, 0.754);
    let mid = vec3<f32>(0.865, 0.865, 0.865);
    let warm = vec3<f32>(0.706, 0.016, 0.150);
    if (t < 0.5) {
        return mix(cold, mid, t * 2.0);
    }
    return mix(mid, warm, (t - 0.5) * 2.0);
}

fn eval_colormap(t_in: f32, id: u32) -> vec3<f32> {
    let t = clamp(t_in, 0.0, 1.0);
    if (id == 0u) {
        return eval_viridis(t);
    } else if (id == 1u) {
        return eval_inferno(t);
    } else if (id == 2u) {
        return eval_turbo(t);
    }
    return eval_coolwarm(t);
}

fn fresnel_schlick(cos_theta: f32, f0: vec3<f32>) -> vec3<f32> {
    return f0 + (vec3<f32>(1.0) - f0) * pow(clamp(1.0 - cos_theta, 0.0, 1.0), 5.0);
}

fn distribution_ggx(n_dot_h: f32, roughness: f32) -> f32 {
    let a = roughness * roughness;
    let a2 = a * a;
    let denom = n_dot_h * n_dot_h * (a2 - 1.0) + 1.0;
    return a2 / max(3.14159265 * denom * denom, 0.0001);
}

fn geometry_schlick(n_dot_v: f32, roughness: f32) -> f32 {
    let r = roughness + 1.0;
    let k = (r * r) / 8.0;
    return n_dot_v / max(n_dot_v * (1.0 - k) + k, 0.0001);
}

@vertex
fn vs_shaded(in: ShadedVertexIn) -> ShadedVertexOut {
    var out: ShadedVertexOut;
    out.clip_pos = u_cam.view_proj * vec4<f32>(in.position, 1.0);
    out.world_pos = in.position;
    out.world_normal = in.normal;
    out.vertex_color = in.color;
    out.scalar = in.scalar;
    return out;
}

@fragment
fn fs_shaded(in: ShadedVertexOut, @builtin(front_facing) is_front: bool) -> @location(0) vec4<f32> {
    if (is_clipped(in.world_pos)) {
        discard;
    }

    // Back-face interior section hatching when clipping plane is enabled.
    if (!is_front && clip_enabled()) {
        let diag = abs(fract((in.world_pos.x + in.world_pos.y + in.world_pos.z) * 18.0) - 0.5);
        let stripe = select(0.78, 1.0, diag > 0.14);
        return vec4<f32>(u_cam.section_color.rgb * stripe, u_cam.section_color.a);
    }

    var n = normalize(in.world_normal);
    if (!is_front) {
        n = -n;
    }
    let v = normalize(u_cam.camera_pos.xyz - in.world_pos);
    let l_key = normalize(u_cam.light_dir.xyz);
    let l_fill = normalize(vec3<f32>(-u_cam.light_dir.x, 0.35, -u_cam.light_dir.z));

    var albedo = u_mat.base_color.rgb * in.vertex_color;
    if (u_cam.scalar_params.w > 0.5) {
        let t = (in.scalar - u_cam.scalar_params.x) * u_cam.scalar_params.y;
        let cmap_id = u32(clamp(u_cam.scalar_params.z + 0.5, 0.0, 3.0));
        albedo = eval_colormap(t, cmap_id);
    }

    let ambient_strength = u_cam.light_dir.w;
    let hemi = mix(vec3<f32>(0.22, 0.24, 0.28), vec3<f32>(0.95, 0.97, 1.0), n.y * 0.5 + 0.5);
    var color = albedo * hemi * ambient_strength;

    if (u_cam.camera_pos.w > 0.5) {
        // Blinn-Phong mode
        let diff_key = max(dot(n, l_key), 0.0);
        let diff_fill = max(dot(n, l_fill), 0.0) * 0.35;
        let h_key = normalize(l_key + v);
        let shininess = mix(128.0, 12.0, clamp(u_mat.pbr_params.y, 0.04, 1.0));
        let spec = pow(max(dot(n, h_key), 0.0), shininess) * 0.35;
        color += albedo * (diff_key + diff_fill) + vec3<f32>(spec);
    } else {
        // Metallic-Roughness GGX PBR mode
        let metallic = clamp(u_mat.pbr_params.x, 0.0, 1.0);
        let roughness = clamp(u_mat.pbr_params.y, 0.06, 1.0);
        let f0 = mix(vec3<f32>(0.04), albedo, metallic);

        let n_dot_v = max(dot(n, v), 0.001);
        let n_dot_l = max(dot(n, l_key), 0.0);
        let h = normalize(v + l_key);
        let n_dot_h = max(dot(n, h), 0.0);
        let h_dot_v = max(dot(h, v), 0.0);

        let d = distribution_ggx(n_dot_h, roughness);
        let g = geometry_schlick(n_dot_v, roughness) * geometry_schlick(n_dot_l, roughness);
        let f = fresnel_schlick(h_dot_v, f0);
        let spec = (d * g * f) / max(4.0 * n_dot_v * n_dot_l, 0.001);
        let kd = (vec3<f32>(1.0) - f) * (1.0 - metallic);
        let key_radiance = vec3<f32>(1.05, 1.03, 1.0);
        color += (kd * albedo / 3.14159265 + spec) * key_radiance * n_dot_l;

        // Soft secondary fill light
        let fill_n_dot_l = max(dot(n, l_fill), 0.0);
        color += albedo * (1.0 - metallic * 0.5) * 0.28 * fill_n_dot_l;
    }

    // Optional entity highlight tint
    color = mix(color, vec3<f32>(0.25, 0.65, 1.0), clamp(u_mat.pbr_params.z, 0.0, 0.5));
    // Soft Reinhard tone mapping
    color = color / (color + vec3<f32>(1.0));
    return vec4<f32>(color, u_mat.base_color.a);
}

@vertex
fn vs_line(in: LineVertexIn) -> LineVertexOut {
    var out: LineVertexOut;
    var clip = u_cam.view_proj * vec4<f32>(in.position, 1.0);
    // Subtle clip-space depth bias so wireframe/AABB lines sit cleanly over solid surfaces.
    clip.z = clip.z - 0.0005 * clip.w;
    out.clip_pos = clip;
    out.world_pos = in.position;
    out.color = in.color;
    return out;
}

@fragment
fn fs_line(in: LineVertexOut) -> @location(0) vec4<f32> {
    if (is_clipped(in.world_pos)) {
        discard;
    }
    return in.color;
}

@vertex
fn vs_collision(in: CollisionVertexIn) -> CollisionVertexOut {
    var out: CollisionVertexOut;
    out.clip_pos = u_cam.view_proj * vec4<f32>(in.position, 1.0);
    out.world_pos = in.position;
    return out;
}

@fragment
fn fs_collision(in: CollisionVertexOut) -> @location(0) vec4<f32> {
    if (is_clipped(in.world_pos)) {
        discard;
    }
    return vec4<f32>(0.95, 0.14, 0.16, 0.85);
}
