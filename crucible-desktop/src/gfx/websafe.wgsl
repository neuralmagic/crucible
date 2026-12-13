// An 8-bit display over what an effect slot covers: the backdrop snapped to the 216 web-safe
// colours, ordered-dithered at half strength so only the tones between two of them stipple.

struct U {
  // The slot in pass pixels: x, y, w, h.
  rect: vec4f,
  // time, animate (0 or 1), device pixels per point, 1 when the target stores linear light
  p: vec4f,
};
@group(0) @binding(0) var bd: texture_2d<f32>;
@group(0) @binding(1) var<uniform> u: U;

struct VOut { @builtin(position) pos: vec4f };

@vertex
fn vs(@builtin(vertex_index) i: u32) -> VOut {
  var xy = array<vec2f, 3>(vec2f(-1.0, -1.0), vec2f(3.0, -1.0), vec2f(-1.0, 3.0));
  var o: VOut;
  o.pos = vec4f(xy[i], 0.0, 1.0);
  return o;
}

fn tap(p: vec2i) -> vec3f {
  let size = vec2i(textureDimensions(bd));
  return textureLoad(bd, clamp(p, vec2i(0), size - vec2i(1)), 0).rgb;
}

fn encode(c: vec3f) -> vec3f {
  return select(1.055 * pow(c, vec3f(1.0 / 2.4)) - 0.055, c * 12.92, c <= vec3f(0.0031308));
}

fn decode(c: vec3f) -> vec3f {
  return select(pow((c + 0.055) / 1.055, vec3f(2.4)), c / 12.92, c <= vec3f(0.04045));
}

fn bayer(p: vec2i) -> f32 {
  var m = array<f32, 16>(
    0.0, 8.0, 2.0, 10.0,
    12.0, 4.0, 14.0, 6.0,
    3.0, 11.0, 1.0, 9.0,
    15.0, 7.0, 13.0, 5.0,
  );
  return (m[(p.y & 3) * 4 + (p.x & 3)] + 0.5) / 16.0;
}

@fragment
fn fs(in: VOut) -> @location(0) vec4f {
  let at = vec2i(in.pos.xy);
  var col = clamp(tap(at), vec3f(0.0), vec3f(1.0));
  if (u.p.w > 0.5) { col = encode(col); }
  col = floor(col * 5.0 + 0.5 + (bayer(at) - 0.5) * 0.5) / 5.0;
  if (u.p.w > 0.5) { col = decode(col); }
  return vec4f(col, 1.0);
}
