struct Params { src: vec2u, dst: vec2u, height: u32, flip: u32, premultiply: u32, srgb: u32 };
@group(0) @binding(0) var plane: texture_2d<f32>;
@group(0) @binding(1) var<uniform> p: Params;
@vertex fn vs(@builtin(vertex_index) i: u32) -> @builtin(position) vec4f {
    let xy = array(vec2f(-1,-1), vec2f(3,-1), vec2f(-1,3));
    return vec4f(xy[i], 0, 1);
}
@fragment fn fs(@builtin(position) pos: vec4f) -> @location(0) vec4f {
    var xy = vec2u(pos.xy) - p.dst;
    if p.flip != 0 { xy.y = p.height - 1u - xy.y; }
    let color = textureLoad(plane, p.src + xy, 0);
    var rgb = color.rgb;
    if p.premultiply != 0 { rgb *= color.a; }
    if p.srgb != 0 {
        rgb = select(pow((rgb + 0.055) / 1.055, vec3f(2.4)), rgb / 12.92, rgb <= vec3f(0.04045));
    }
    return vec4f(rgb, color.a);
}
