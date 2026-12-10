struct Params {
    dim: u32,
}

@group(0) @binding(0) var<uniform> params: Params;
@group(0) @binding(1) var<storage, read> mat_a: array<u32>;
@group(0) @binding(2) var<storage, read> mat_b: array<u32>;
@group(0) @binding(3) var<storage, read_write> mat_c: array<i32>;

// Workgroup computes a BLOCK x BLOCK output tile: 16 x 16 threads, each thread
// produces a 4 x 4 sub-tile (4 x 4 = 16 accumulators) to maximize shared-memory reuse.
const BLOCK: u32 = 64u;
const KTILE: u32 = 32u;

var<workgroup> tile_a: array<i32, 2048>; // [BLOCK][KTILE]
var<workgroup> tile_b: array<i32, 2048>; // [KTILE][BLOCK]

// `wid.z` selects one of `count` independent matrices packed back to back, so a
// single dispatch evaluates a mining batch (one extra launch instead of one per
// nonce).
fn read_packed_a(base: u32, idx: u32) -> i32 {
    let p = base + idx;
    let word = mat_a[p >> 2u];
    let shift = (p & 3u) * 8u;
    return extractBits(i32(word), shift, 8u);
}

fn read_packed_b(base: u32, idx: u32) -> i32 {
    let p = base + idx;
    let word = mat_b[p >> 2u];
    let shift = (p & 3u) * 8u;
    return extractBits(i32(word), shift, 8u);
}

fn store4(base: u32, row: u32, col: u32, n: u32, acc: vec4<i32>) {
    // `acc` holds four consecutive rows for a single output column.
    if (col < n) {
        if (row < n) {
            mat_c[base + row * n + col] = acc.x;
        }
        if (row + 1u < n) {
            mat_c[base + (row + 1u) * n + col] = acc.y;
        }
        if (row + 2u < n) {
            mat_c[base + (row + 2u) * n + col] = acc.z;
        }
        if (row + 3u < n) {
            mat_c[base + (row + 3u) * n + col] = acc.w;
        }
    }
}

@compute @workgroup_size(16, 16, 1)
fn main(
    @builtin(local_invocation_id) lid: vec3<u32>,
    @builtin(workgroup_id) wid: vec3<u32>,
) {
    let n = params.dim;
    let base = wid.z * n * n;
    let tid = lid.y * 16u + lid.x;
    let row0 = wid.y * BLOCK;
    let col0 = wid.x * BLOCK;
    let base_r = row0 + lid.y * 4u;
    let base_c = col0 + lid.x * 4u;

    var acc0 = vec4<i32>(0);
    var acc1 = vec4<i32>(0);
    var acc2 = vec4<i32>(0);
    var acc3 = vec4<i32>(0);

    let num_tiles = (n + KTILE - 1u) / KTILE;

    for (var t: u32 = 0u; t < num_tiles; t = t + 1u) {
        let k0 = t * KTILE;

        // Cooperative load of the A (BLOCK x KTILE) and B (KTILE x BLOCK) panels.
        for (var idx = tid; idx < 2048u; idx = idx + 256u) {
            let r = idx / KTILE;
            let kk = idx % KTILE;
            let gr = row0 + r;
            let gk = k0 + kk;
            if (gr < n && gk < n) {
                tile_a[idx] = read_packed_a(base, gr * n + gk);
            } else {
                tile_a[idx] = 0;
            }
        }
        for (var idx = tid; idx < 2048u; idx = idx + 256u) {
            let kk = idx / BLOCK;
            let c = idx % BLOCK;
            let gk = k0 + kk;
            let gc = col0 + c;
            if (gk < n && gc < n) {
                tile_b[idx] = read_packed_b(base, gk * n + gc);
            } else {
                tile_b[idx] = 0;
            }
        }

        workgroupBarrier();

        for (var k: u32 = 0u; k < KTILE; k = k + 1u) {
            let av = vec4<i32>(
                tile_a[(lid.y * 4u) * KTILE + k],
                tile_a[(lid.y * 4u + 1u) * KTILE + k],
                tile_a[(lid.y * 4u + 2u) * KTILE + k],
                tile_a[(lid.y * 4u + 3u) * KTILE + k],
            );
            let bv = vec4<i32>(
                tile_b[k * BLOCK + lid.x * 4u],
                tile_b[k * BLOCK + lid.x * 4u + 1u],
                tile_b[k * BLOCK + lid.x * 4u + 2u],
                tile_b[k * BLOCK + lid.x * 4u + 3u],
            );
            acc0 = acc0 + av * bv.x;
            acc1 = acc1 + av * bv.y;
            acc2 = acc2 + av * bv.z;
            acc3 = acc3 + av * bv.w;
        }

        workgroupBarrier();
    }

    store4(base, base_r, base_c, n, acc0);
    store4(base, base_r, base_c + 1u, n, acc1);
    store4(base, base_r, base_c + 2u, n, acc2);
    store4(base, base_r, base_c + 3u, n, acc3);
}
