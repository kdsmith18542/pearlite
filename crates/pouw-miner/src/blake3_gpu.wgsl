// BLAKE3 on the GPU (WGSL), used for mining so the CPU only derives header
// seeds. Mirrors the CUDA kernels and must be bit-identical to the blake3
// crate; `test_gpu_mine_batch_matches_cpu` compares every value.

struct Params {
    dim: u32,
    count: u32,
}

@group(0) @binding(0) var<uniform> params: Params;
@group(0) @binding(1) var<storage, read> seeds: array<u32>;
@group(0) @binding(2) var<storage, read_write> mat_a: array<u32>;
@group(0) @binding(3) var<storage, read_write> mat_b: array<u32>;
@group(0) @binding(4) var<storage, read_write> mat_c: array<i32>;
@group(0) @binding(5) var<storage, read_write> commits: array<u32>;
@group(0) @binding(6) var<storage, read_write> work: array<u32>;

var<private> B3_IV: array<u32, 8> = array<u32, 8>(
    0x6A09E667u, 0xBB67AE85u, 0x3C6EF372u, 0xA54FF53Au,
    0x510E527Fu, 0x9B05688Cu, 0x1F83D9ABu, 0x5BE0CD19u,
);
var<private> B3_SCHED: array<u32, 112> = array<u32, 112>(
    0u, 1u, 2u, 3u, 4u, 5u, 6u, 7u, 8u, 9u, 10u, 11u, 12u, 13u, 14u, 15u,
    2u, 6u, 3u, 10u, 7u, 0u, 4u, 13u, 1u, 11u, 12u, 5u, 9u, 14u, 15u, 8u,
    3u, 4u, 10u, 12u, 13u, 2u, 7u, 14u, 6u, 5u, 9u, 0u, 11u, 15u, 8u, 1u,
    10u, 7u, 12u, 9u, 14u, 3u, 13u, 15u, 4u, 0u, 11u, 2u, 5u, 8u, 1u, 6u,
    12u, 13u, 9u, 11u, 15u, 10u, 14u, 8u, 7u, 2u, 5u, 3u, 0u, 1u, 6u, 4u,
    9u, 14u, 11u, 5u, 8u, 12u, 15u, 1u, 13u, 3u, 0u, 10u, 2u, 6u, 4u, 7u,
    11u, 15u, 5u, 0u, 1u, 9u, 8u, 6u, 14u, 10u, 2u, 12u, 3u, 4u, 7u, 13u,
);

const CS: u32 = 1u;
const CE: u32 = 2u;
const PARENT: u32 = 4u;
const ROOT: u32 = 8u;

fn b3_g(v: ptr<function, array<u32, 16>>, a: u32, b: u32, c: u32, d: u32, mx: u32, my: u32) {
    (*v)[a] = (*v)[a] + (*v)[b] + mx;
    (*v)[d] = ((*v)[d] ^ (*v)[a]) >> 16u | ((*v)[d] ^ (*v)[a]) << 16u;
    (*v)[c] = (*v)[c] + (*v)[d];
    (*v)[b] = ((*v)[b] ^ (*v)[c]) >> 12u | ((*v)[b] ^ (*v)[c]) << 20u;
    (*v)[a] = (*v)[a] + (*v)[b] + my;
    (*v)[d] = ((*v)[d] ^ (*v)[a]) >> 8u | ((*v)[d] ^ (*v)[a]) << 24u;
    (*v)[c] = (*v)[c] + (*v)[d];
    (*v)[b] = ((*v)[b] ^ (*v)[c]) >> 7u | ((*v)[b] ^ (*v)[c]) << 25u;
}

fn b3_compress(
    cvp: ptr<function, array<u32, 8>>,
    mp: ptr<function, array<u32, 16>>,
    counter: u32,
    block_len: u32,
    flags: u32,
    outp: ptr<function, array<u32, 16>>,
) {
    var v: array<u32, 16>;
    for (var i = 0u; i < 8u; i = i + 1u) {
        v[i] = (*cvp)[i];
    }
    v[8] = 0x6A09E667u;
    v[9] = 0xBB67AE85u;
    v[10] = 0x3C6EF372u;
    v[11] = 0xA54FF53Au;
    v[12] = counter;
    v[13] = 0u;
    v[14] = block_len;
    v[15] = flags;
    for (var r = 0u; r < 7u; r = r + 1u) {
        let o = r * 16u;
        b3_g(&v, 0u, 4u, 8u, 12u, (*mp)[B3_SCHED[o + 0u]], (*mp)[B3_SCHED[o + 1u]]);
        b3_g(&v, 1u, 5u, 9u, 13u, (*mp)[B3_SCHED[o + 2u]], (*mp)[B3_SCHED[o + 3u]]);
        b3_g(&v, 2u, 6u, 10u, 14u, (*mp)[B3_SCHED[o + 4u]], (*mp)[B3_SCHED[o + 5u]]);
        b3_g(&v, 3u, 7u, 11u, 15u, (*mp)[B3_SCHED[o + 6u]], (*mp)[B3_SCHED[o + 7u]]);
        b3_g(&v, 0u, 5u, 10u, 15u, (*mp)[B3_SCHED[o + 8u]], (*mp)[B3_SCHED[o + 9u]]);
        b3_g(&v, 1u, 6u, 11u, 12u, (*mp)[B3_SCHED[o + 10u]], (*mp)[B3_SCHED[o + 11u]]);
        b3_g(&v, 2u, 7u, 8u, 13u, (*mp)[B3_SCHED[o + 12u]], (*mp)[B3_SCHED[o + 13u]]);
        b3_g(&v, 3u, 4u, 9u, 14u, (*mp)[B3_SCHED[o + 14u]], (*mp)[B3_SCHED[o + 15u]]);
    }
    for (var i = 0u; i < 8u; i = i + 1u) {
        (*outp)[i] = v[i] ^ v[i + 8u];
        (*outp)[i + 8u] = v[i + 8u] ^ (*cvp)[i];
    }
}

// --- matrix XOF input: "POUW_INT8_GEMM_V1" || seed (49 bytes) ---
var<private> XOF_PREFIX: array<u32, 17> = array<u32, 17>(
    80u, 79u, 85u, 87u, 95u, 73u, 78u, 84u, 56u, 95u, 71u, 69u, 77u, 77u, 95u, 86u, 49u,
);

fn xof_byte(attempt: u32, idx: u32) -> u32 {
    if (idx < 17u) {
        return XOF_PREFIX[idx];
    }
    let j = idx - 17u;
    if (j < 32u) {
        let w = seeds[attempt * 8u + (j >> 2u)];
        return (w >> ((j & 3u) * 8u)) & 0xffu;
    }
    return 0u;
}

fn b3_word_from_xof(attempt: u32, base: u32) -> u32 {
    var w = 0u;
    for (var j = 0u; j < 4u; j = j + 1u) {
        w = w | (xof_byte(attempt, base + j) << (j * 8u));
    }
    return w;
}

@compute @workgroup_size(64)
fn xof_main(@builtin(global_invocation_id) gid: vec3<u32>) {
    let attempt = gid.y;
    let blocks = (2u * params.dim * params.dim + 63u) / 64u;
    let block = gid.x;
    if (attempt >= params.count || block >= blocks) {
        return;
    }
    // XOF output: every 64-byte output block re-compresses the same 49-byte
    // input block as root, with the output block index as the counter.
    var m: array<u32, 16>;
    for (var i = 0u; i < 16u; i = i + 1u) {
        m[i] = b3_word_from_xof(attempt, i * 4u);
    }
    var cv = B3_IV;
    var o: array<u32, 16>;
    b3_compress(&cv, &m, block, 49u, CS | CE | ROOT, &o);
    let within = block * 64u;
    // Packed matrices: 4 bytes per word. Block bases are 64-byte aligned.
    for (var i = 0u; i < 16u; i = i + 1u) {
        store_word(attempt, within, i, o[i]);
    }
}

fn store_word(attempt: u32, within: u32, i: u32, word: u32) {
    let mat = params.dim * params.dim;
    let mw = mat / 4u;
    let base = within / 4u;
    if (within < mat) {
        mat_a[attempt * mw + base + i] = word;
    } else {
        // `mat_b` is its own buffer, one `mw`-word matrix per attempt.
        mat_b[attempt * mw + (base - mw) + i] = word;
    }
}

// --- output commitment: "PRLT-I32-OUTPUT-V1" || output (16402 bytes, 17 chunks) ---
var<private> OUT_PREFIX: array<u32, 18> = array<u32, 18>(
    80u, 82u, 76u, 84u, 45u, 73u, 51u, 50u, 45u, 79u, 85u, 84u, 80u, 85u, 84u, 45u, 86u, 49u,
);
const OUT_TOTAL: u32 = 16402u;
const OUT_CHUNKS: u32 = 17u;

fn out_byte(attempt: u32, idx: u32) -> u32 {
    if (idx < 18u) {
        return OUT_PREFIX[idx];
    }
    let j = idx - 18u;
    let w = bitcast<u32>(mat_c[attempt * 4096u + (j >> 2u)]);
    return (w >> ((j & 3u) * 8u)) & 0xffu;
}

fn b3_word_from_out(attempt: u32, base: u32) -> u32 {
    var w = 0u;
    for (var j = 0u; j < 4u; j = j + 1u) {
        w = w | (out_byte(attempt, base + j) << (j * 8u));
    }
    return w;
}

fn parent_cv(lp: ptr<function, array<u32, 8>>, rp: ptr<function, array<u32, 8>>, outp: ptr<function, array<u32, 8>>) {
    var m: array<u32, 16>;
    for (var i = 0u; i < 8u; i = i + 1u) {
        m[i] = (*lp)[i];
        m[8u + i] = (*rp)[i];
    }
    var cv = B3_IV;
    var o: array<u32, 16>;
    b3_compress(&cv, &m, 0u, 64u, PARENT, &o);
    for (var i = 0u; i < 8u; i = i + 1u) {
        (*outp)[i] = o[i];
    }
}

var<workgroup> chunk_cvs: array<u32, 136>;

@compute @workgroup_size(17)
fn commit_main(@builtin(local_invocation_id) lid: vec3<u32>, @builtin(workgroup_id) wid: vec3<u32>) {
    let attempt = wid.x;
    let chunk = lid.x;
    if (attempt < params.count && chunk < OUT_CHUNKS) {
        let base = chunk * 1024u;
        var len = OUT_TOTAL - base;
        if (len > 1024u) {
            len = 1024u;
        }
        let blocks = (len + 63u) / 64u;
        var cv: array<u32, 8>;
        for (var i = 0u; i < 8u; i = i + 1u) {
            cv[i] = B3_IV[i];
        }
        for (var b = 0u; b < blocks; b = b + 1u) {
            var blen = len - b * 64u;
            if (blen > 64u) {
                blen = 64u;
            }
            var m: array<u32, 16>;
            for (var i = 0u; i < 16u; i = i + 1u) {
                var word = 0u;
                for (var j = 0u; j < 4u; j = j + 1u) {
                    // Pad by the offset within this block, not within the chunk.
                    let k = i * 4u + j;
                    let byte = select(0u, out_byte(attempt, base + b * 64u + k), k < blen);
                    word = word | (byte << (j * 8u));
                }
                m[i] = word;
            }
            var flags = 0u;
            if (b == 0u) {
                flags = flags | CS;
            }
            if (b + 1u == blocks) {
                flags = flags | CE;
            }
            var cvs: array<u32, 8>;
            for (var i = 0u; i < 8u; i = i + 1u) {
                cvs[i] = cv[i];
            }
            var o: array<u32, 16>;
            b3_compress(&cvs, &m, chunk, blen, flags, &o);
            for (var i = 0u; i < 8u; i = i + 1u) {
                cv[i] = o[i];
            }
        }
        for (var i = 0u; i < 8u; i = i + 1u) {
            chunk_cvs[chunk * 8u + i] = cv[i];
        }
    }
    workgroupBarrier();
    if (chunk != 0u) {
        return;
    }
    var level: array<u32, 128>;
    for (var i = 0u; i < 16u; i = i + 1u) {
        for (var j = 0u; j < 8u; j = j + 1u) {
            level[i * 8u + j] = chunk_cvs[i * 8u + j];
        }
    }
    var n = 16u;
    while (n > 1u) {
        let half = n / 2u;
        for (var i = 0u; i < half; i = i + 1u) {
            var l: array<u32, 8>;
            var r: array<u32, 8>;
            for (var j = 0u; j < 8u; j = j + 1u) {
                l[j] = level[(2u * i) * 8u + j];
                r[j] = level[(2u * i + 1u) * 8u + j];
            }
            var cv: array<u32, 8>;
            parent_cv(&l, &r, &cv);
            for (var j = 0u; j < 8u; j = j + 1u) {
                level[i * 8u + j] = cv[j];
            }
        }
        n = half;
    }
    var l: array<u32, 8>;
    var r: array<u32, 8>;
    for (var j = 0u; j < 8u; j = j + 1u) {
        l[j] = level[j];
        r[j] = chunk_cvs[16u * 8u + j];
    }
    var m: array<u32, 16>;
    for (var i = 0u; i < 8u; i = i + 1u) {
        m[i] = l[i];
        m[8u + i] = r[i];
    }
    var cv = B3_IV;
    var o: array<u32, 16>;
    b3_compress(&cv, &m, 0u, 64u, PARENT | ROOT, &o);
    for (var i = 0u; i < 8u; i = i + 1u) {
        commits[attempt * 8u + i] = o[i];
    }
}

// --- work hash: BLAKE3(seed || commitment) ---
@compute @workgroup_size(1)
fn work_main(@builtin(workgroup_id) wid: vec3<u32>) {
    let attempt = wid.x;
    if (attempt >= params.count) {
        return;
    }
    var m: array<u32, 16>;
    for (var i = 0u; i < 8u; i = i + 1u) {
        m[i] = seeds[attempt * 8u + i];
        m[8u + i] = commits[attempt * 8u + i];
    }
    var cv = B3_IV;
    var o: array<u32, 16>;
    b3_compress(&cv, &m, 0u, 64u, CS | CE | ROOT, &o);
    for (var i = 0u; i < 8u; i = i + 1u) {
        work[attempt * 8u + i] = o[i];
    }
}
