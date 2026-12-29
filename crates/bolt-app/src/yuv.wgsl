// Converts broadcast video to RGB, and separates the fields of interlaced video.

struct Params {
    // Field to show: 0 for the upper, 1 for the lower, -1 for progressive video.
    field: i32,
    // Samples take two bytes and hold ten bits.
    wide: u32,
    // BT.709 colours rather than BT.601.
    hd: u32,
    unused: u32,
}

@group(0) @binding(0) var<uniform> params: Params;
@group(0) @binding(1) var luma_plane: texture_2d<f32>;
@group(0) @binding(2) var cb_plane: texture_2d<f32>;
@group(0) @binding(3) var cr_plane: texture_2d<f32>;
@group(0) @binding(4) var smooth_sampler: sampler;

@vertex
fn vertex(@builtin(vertex_index) index: u32) -> @builtin(position) vec4<f32> {
    // One triangle that covers the whole target.
    let corner = vec2<f32>(f32((index << 1u) & 2u), f32(index & 2u));
    return vec4<f32>(corner * 2.0 - 1.0, 0.0, 1.0);
}

fn value(texel: vec4<f32>) -> f32 {
    if params.wide != 0u {
        return (texel.r * 255.0 + texel.g * 65280.0) / 1023.0;
    }
    return texel.r;
}

// The outermost lines of standard definition are often partly black, left over
// from analogue television, and would flicker as the fields alternate. This
// gives the nearest line of the same field that holds picture.
fn picture_line(line: i32) -> i32 {
    let last = i32(textureDimensions(luma_plane).y) - 1;
    if params.hd != 0u || last < 4 { return line; }
    if line == 0 { return 2; }
    if line == last { return last - 2; }
    return line;
}

fn luma_line(x: i32, line: i32) -> f32 {
    return value(textureLoad(luma_plane, vec2<i32>(x, picture_line(line)), 0));
}

fn luma(at: vec2<i32>) -> f32 {
    if params.field < 0 || (at.y & 1) == params.field {
        return luma_line(at.x, at.y);
    }
    // This line belongs to the other field, so fill it from its neighbours.
    let last = i32(textureDimensions(luma_plane).y) - 1;
    var above = at.y - 1;
    var below = at.y + 1;
    if above < 0 { above = below; }
    if below > last { below = above; }
    return 0.5 * (luma_line(at.x, above) + luma_line(at.x, below));
}

fn chroma(plane: texture_2d<f32>, uv: vec2<f32>, line: f32) -> f32 {
    let rows = f32(textureDimensions(plane).y);
    // Colour lines at the edge of standard definition are affected as well.
    let edge = select(0.0, 1.0, params.hd == 0u && rows > 8.0);
    if params.field < 0 {
        let v = clamp(uv.y, (edge + 0.5) / rows, 1.0 - (edge + 0.5) / rows);
        return value(textureSampleLevel(plane, smooth_sampler, vec2<f32>(uv.x, v), 0.0));
    }
    // Colour lines alternate between the fields too, at half the density.
    let field = f32(params.field);
    let position = clamp((line - field) * 0.25 - 0.25, edge, rows * 0.5 - 1.0 - edge);
    let first = floor(position);
    let second = min(first + 1.0, rows * 0.5 - 1.0);
    let a = textureSampleLevel(plane, smooth_sampler, vec2<f32>(uv.x, (first * 2.0 + field + 0.5) / rows), 0.0);
    let b = textureSampleLevel(plane, smooth_sampler, vec2<f32>(uv.x, (second * 2.0 + field + 0.5) / rows), 0.0);
    return mix(value(a), value(b), position - first);
}

@fragment
fn fragment(@builtin(position) position: vec4<f32>) -> @location(0) vec4<f32> {
    let at = vec2<i32>(position.xy);
    let uv = position.xy / vec2<f32>(textureDimensions(luma_plane));
    let y = (luma(at) - 16.0 / 255.0) * 255.0 / 219.0;
    let cb = (chroma(cb_plane, uv, f32(at.y)) - 128.0 / 255.0) * 255.0 / 224.0;
    let cr = (chroma(cr_plane, uv, f32(at.y)) - 128.0 / 255.0) * 255.0 / 224.0;
    var rgb: vec3<f32>;
    if params.hd != 0u {
        rgb = vec3<f32>(y + 1.5748 * cr, y - 0.1873 * cb - 0.4681 * cr, y + 1.8556 * cb);
    } else {
        rgb = vec3<f32>(y + 1.402 * cr, y - 0.3441 * cb - 0.7141 * cr, y + 1.772 * cb);
    }
    return vec4<f32>(clamp(rgb, vec3<f32>(0.0), vec3<f32>(1.0)), 1.0);
}
