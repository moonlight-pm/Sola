// Planar YUV420/YUV422 (3x R8Unorm) video quad with BT.601/BT.709,
// limited/full range, 90-degree rotation, and sRGB target encoding.

struct Uniforms {
    // Letterboxed video quad in clip space: left, top, right, bottom.
    rect: vec4<f32>,
    // 0 = BT.601, 1 = BT.709.
    matrix: u32,
    // 0 = limited range (16..235 / 16..240), 1 = full range (0..255).
    full_range: u32,
    // Display clockwise rotation in 90-degree steps: 0, 1, 2, 3.
    rotation: u32,
    // Nonzero when the target encodes linear output to sRGB itself.
    srgb_target: u32,
}

@group(0) @binding(0) var<uniform> u: Uniforms;
@group(0) @binding(1) var y_plane: texture_2d<f32>;
@group(0) @binding(2) var u_plane: texture_2d<f32>;
@group(0) @binding(3) var v_plane: texture_2d<f32>;
@group(0) @binding(4) var video_sampler: sampler;

struct VertexOut {
    @builtin(position) position: vec4<f32>,
    @location(0) uv: vec2<f32>,
}

@vertex
fn vs(@builtin(vertex_index) index: u32) -> VertexOut {
    let corners = array<vec2<f32>, 6>(
        vec2(0.0, 0.0), vec2(1.0, 0.0), vec2(0.0, 1.0),
        vec2(0.0, 1.0), vec2(1.0, 0.0), vec2(1.0, 1.0),
    );
    let c = corners[index];
    var out: VertexOut;
    out.position = vec4(mix(u.rect.x, u.rect.z, c.x), mix(u.rect.y, u.rect.w, c.y), 0.0, 1.0);
    out.uv = c;
    return out;
}

fn rotate_uv(uv: vec2<f32>, rot: u32) -> vec2<f32> {
    if rot == 1u {
        return vec2(uv.y, 1.0 - uv.x);
    } else if rot == 2u {
        return vec2(1.0 - uv.x, 1.0 - uv.y);
    } else if rot == 3u {
        return vec2(1.0 - uv.y, uv.x);
    }
    return uv;
}

fn to_linear(c: vec3<f32>) -> vec3<f32> {
    let low = c / 12.92;
    let high = pow((c + vec3(0.055)) / 1.055, vec3(2.4));
    return select(high, low, c <= vec3(0.04045));
}

@fragment
fn fs(in: VertexOut) -> @location(0) vec4<f32> {
    let uv = rotate_uv(in.uv, u.rotation);
    let y_raw = textureSample(y_plane, video_sampler, uv).r;
    let u_raw = textureSample(u_plane, video_sampler, uv).r;
    let v_raw = textureSample(v_plane, video_sampler, uv).r;

    var y: f32;
    var cb: f32;
    var cr: f32;
    if u.full_range != 0u {
        y = y_raw;
        cb = u_raw - 128.0 / 255.0;
        cr = v_raw - 128.0 / 255.0;
    } else {
        y = (y_raw - 16.0 / 255.0) * (255.0 / 219.0);
        cb = (u_raw - 128.0 / 255.0) * (255.0 / 224.0);
        cr = (v_raw - 128.0 / 255.0) * (255.0 / 224.0);
    }

    var rgb: vec3<f32>;
    if u.matrix == 1u {
        // BT.709
        rgb = vec3(
            y + 1.5748 * cr,
            y - 0.187324 * cb - 0.468124 * cr,
            y + 1.8556 * cb,
        );
    } else {
        // BT.601
        rgb = vec3(
            y + 1.402 * cr,
            y - 0.344136 * cb - 0.714136 * cr,
            y + 1.772 * cb,
        );
    }

    rgb = clamp(rgb, vec3(0.0), vec3(1.0));
    if u.srgb_target != 0u {
        rgb = to_linear(rgb);
    }
    return vec4(rgb, 1.0);
}
