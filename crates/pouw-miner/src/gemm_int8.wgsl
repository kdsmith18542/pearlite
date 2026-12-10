struct Params {
    dim: u32,
}

@group(0) @binding(0) var<uniform> params: Params;
@group(0) @binding(1) var<storage, read> mat_a: array<i32>;
@group(0) @binding(2) var<storage, read> mat_b: array<i32>;
@group(0) @binding(3) var<storage, read_write> mat_c: array<i32>;

@compute @workgroup_size(16, 16, 1)
fn main(@builtin(global_invocation_id) gid: vec3<u32>) {
    let row = gid.x;
    let col = gid.y;
    let n = params.dim;

    if (row >= n || col >= n) {
        return;
    }

    var acc: i32 = 0;
    for (var k: u32 = 0u; k < n; k = k + 1u) {
        acc = acc + mat_a[row * n + k] * mat_b[k * n + col];
    }
    mat_c[row * n + col] = acc;
}
