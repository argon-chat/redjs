@group(0) @binding(0) var<storage, read_write> output_0: array<u32, 4>;

@compute @workgroup_size(4)
fn main(@builtin(global_invocation_id) id: vec3<u32>) {
    output_0[id.x] = id.x * 7u + 3u;
}
