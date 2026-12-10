struct Params {
    dim: u32,
}

@group(0) @binding(0) var<uniform> params: Params;
@group(0) @binding(1) var<storage, read> mat_a: array<u32>;
@group(0) @binding(2) var<storage, read> mat_b: array<u32>;
@group(0) @binding(3) var<storage, read_write> mat_c: array<i32>;

const TILE: u32 = 16u;

var<workgroup> tile_a: array<i32, 256>;
var<workgroup> tile_b: array<i32, 256>;

fn read_packed_a(idx: u32) -> i32 {
    let word = mat_a[idx >> 2u];
    let shift = (idx & 3u) * 8u;
    return extractBits(i32(word), shift, 8u);
}

fn read_packed_b(idx: u32) -> i32 {
    let word = mat_b[idx >> 2u];
    let shift = (idx & 3u) * 8u;
    return extractBits(i32(word), shift, 8u);
}

@compute @workgroup_size(16, 16, 1)
fn main(
    @builtin(global_invocation_id) gid: vec3<u32>,
    @builtin(local_invocation_id) lid: vec3<u32>,
) {
    let row = gid.x;
    let col = gid.y;
    let lr = lid.x;
    let lc = lid.y;
    let n = params.dim;

    var acc: i32 = 0;
    let num_tiles = (n + TILE - 1u) / TILE;

    for (var t: u32 = 0u; t < num_tiles; t = t + 1u) {
        let a_col = t * TILE + lc;
        let b_row = t * TILE + lr;

        if (row < n && a_col < n) {
            tile_a[lr * TILE + lc] = read_packed_a(row * n + a_col);
        } else {
            tile_a[lr * TILE + lc] = 0;
        }

        if (b_row < n && col < n) {
            tile_b[lr * TILE + lc] = read_packed_b(b_row * n + col);
        } else {
            tile_b[lr * TILE + lc] = 0;
        }

        workgroupBarrier();

        for (var k: u32 = 0u; k < TILE; k = k + 1u) {
            acc = acc + tile_a[lr * TILE + k] * tile_b[k * TILE + lc];
        }

        workgroupBarrier();
    }

    if (row < n && col < n) {
        mat_c[row * n + col] = acc;
    }
}
