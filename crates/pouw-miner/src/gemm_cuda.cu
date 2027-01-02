//! Optional CUDA acceleration (`cuda` feature).
//!
//! Compiled only when the `cuda` feature is enabled and the CUDA toolkit (`nvcc`)
//! is installed. Produces bit-identical `INT8 x INT8 -> INT32` GEMM results to
//! `gemm_cpu` / the WGSL kernel: `__dp4a` accumulates in the same wrapping `i32`
//! arithmetic, so association order cannot change results modulo 2^32.

#include <cuda_runtime.h>
#include <cstdint>
#include <cstdlib>
#include <pthread.h>

#define BLOCK 64
#define KTILE 16
#define KG 4 // KTILE / 4 packed i8 groups

// Device scratch is leased for one call and then reused by whichever thread
// calls next. Concurrent callers each get their own buffers and non-blocking
// stream (a single global lock made every batch wait behind the others and left
// most SMs idle). The number of states is the peak number of concurrent calls,
// not the number of threads that ever called: miner threads come and go, and
// per-thread buffers leaked device memory until allocation failed.
//
// Plain pthreads and calloc, because the Rust link does not include the C++
// runtime. States are never freed, so no CUDA call runs during process exit.
template <typename T>
struct Pool {
    static pthread_mutex_t lock;
    static T* idle;
    static int created;
};
template <typename T>
pthread_mutex_t Pool<T>::lock = PTHREAD_MUTEX_INITIALIZER;
template <typename T>
T* Pool<T>::idle = nullptr;
template <typename T>
int Pool<T>::created = 0;

// `state` is null if the host is out of memory.
template <typename T>
struct Lease {
    T* state;

    Lease() {
        pthread_mutex_lock(&Pool<T>::lock);
        state = Pool<T>::idle;
        if (state != nullptr) {
            Pool<T>::idle = state->next;
        } else {
            // All-zero is the empty state of every pooled struct.
            state = static_cast<T*>(calloc(1, sizeof(T)));
            if (state != nullptr) ++Pool<T>::created;
        }
        pthread_mutex_unlock(&Pool<T>::lock);
    }
    ~Lease() {
        if (state == nullptr) return;
        pthread_mutex_lock(&Pool<T>::lock);
        state->next = Pool<T>::idle;
        Pool<T>::idle = state;
        pthread_mutex_unlock(&Pool<T>::lock);
    }
    Lease(const Lease&) = delete;
    Lease& operator=(const Lease&) = delete;
};

struct CudaState {
    int8_t* a = nullptr;
    int8_t* b = nullptr;
    int32_t* c = nullptr;
    // Pinned host staging: pageable cudaMemcpy from a mining loop is slow and
    // dominates the 64x64 batch, which is why the GPU looked idle.
    int8_t* pa = nullptr;
    int8_t* pb = nullptr;
    int32_t* pc = nullptr;
    size_t cap = 0;
    cudaStream_t stream = nullptr;
    CudaState* next = nullptr;
};

static int ensure_stream(CudaState& s) {
    if (s.stream == nullptr) {
        if (cudaStreamCreateWithFlags(&s.stream, cudaStreamNonBlocking) != cudaSuccess)
            return -10;
    }
    return 0;
}

static int ensure_capacity(CudaState& s, size_t need) {
    if (need <= s.cap) return 0;
    if (s.a) cudaFree(s.a);
    if (s.b) cudaFree(s.b);
    if (s.c) cudaFree(s.c);
    if (s.pa) cudaFreeHost(s.pa);
    if (s.pb) cudaFreeHost(s.pb);
    if (s.pc) cudaFreeHost(s.pc);
    s.a = nullptr;
    s.b = nullptr;
    s.c = nullptr;
    s.pa = nullptr;
    s.pb = nullptr;
    s.pc = nullptr;
    s.cap = 0;
    if (cudaMalloc(&s.a, need) != cudaSuccess) return -1;
    if (cudaMalloc(&s.b, need) != cudaSuccess) return -2;
    if (cudaMalloc(&s.c, need * sizeof(int32_t)) != cudaSuccess) return -3;
    if (cudaHostAlloc(&s.pa, need, cudaHostAllocDefault) != cudaSuccess) return -11;
    if (cudaHostAlloc(&s.pb, need, cudaHostAllocDefault) != cudaSuccess) return -12;
    if (cudaHostAlloc(&s.pc, need * sizeof(int32_t), cudaHostAllocDefault) != cudaSuccess)
        return -13;
    s.cap = need;
    return 0;
}

__global__ void gemm_int8_kernel(const int8_t* __restrict__ a,
                                const int8_t* __restrict__ b,
                                int32_t* __restrict__ c,
                                int n) {
    // `blockIdx.z` selects one of `count` matrices packed back to back, so one
    // launch computes a whole mining batch.
    const size_t off = (size_t)blockIdx.z * (size_t)n * (size_t)n;
    a += off;
    b += off;
    c += off;
    // tile_a: [k-group][BLOCK rows]; tile_b: [k-group][BLOCK cols].
    // Transposed layout lets the inner loop use aligned 128-bit shared loads.
    __align__(16) __shared__ int tile_a[KG * BLOCK];
    __align__(16) __shared__ int tile_b[KG * BLOCK];

    const int tx = threadIdx.x; // 0..15
    const int ty = threadIdx.y; // 0..15
    const int tid = ty * 16 + tx;
    const int row0 = blockIdx.y * BLOCK;
    const int col0 = blockIdx.x * BLOCK;

    int acc[4][4];
#pragma unroll
    for (int i = 0; i < 4; i++)
#pragma unroll
        for (int j = 0; j < 4; j++) acc[i][j] = 0;

    for (int k0 = 0; k0 < n; k0 += KTILE) {
        for (int idx = tid; idx < BLOCK * KG; idx += 256) {
            const int r = idx >> 2;
            const int g = idx & 3;
            const int gr = row0 + r;
            const int base = k0 + g * 4;
            int w = 0;
#pragma unroll
            for (int j = 0; j < 4; j++) {
                const int kk = base + j;
                const int v = (gr < n && kk < n) ? (int)a[gr * n + kk] : 0;
                w |= (v & 0xff) << (j * 8);
            }
            tile_a[g * BLOCK + r] = w;
        }
        for (int idx = tid; idx < BLOCK * KG; idx += 256) {
            const int cix = idx >> 2;
            const int g = idx & 3;
            const int gc = col0 + cix;
            int w = 0;
#pragma unroll
            for (int j = 0; j < 4; j++) {
                const int kk = k0 + g * 4 + j;
                const int v = (kk < n && gc < n) ? (int)b[kk * n + gc] : 0;
                w |= (v & 0xff) << (j * 8);
            }
            tile_b[g * BLOCK + cix] = w;
        }
        __syncthreads();

#pragma unroll
        for (int g = 0; g < KG; g++) {
            const int4 av = *reinterpret_cast<const int4*>(&tile_a[g * BLOCK + ty * 4]);
            const int4 bv = *reinterpret_cast<const int4*>(&tile_b[g * BLOCK + tx * 4]);
            acc[0][0] = __dp4a(av.x, bv.x, acc[0][0]);
            acc[0][1] = __dp4a(av.x, bv.y, acc[0][1]);
            acc[0][2] = __dp4a(av.x, bv.z, acc[0][2]);
            acc[0][3] = __dp4a(av.x, bv.w, acc[0][3]);
            acc[1][0] = __dp4a(av.y, bv.x, acc[1][0]);
            acc[1][1] = __dp4a(av.y, bv.y, acc[1][1]);
            acc[1][2] = __dp4a(av.y, bv.z, acc[1][2]);
            acc[1][3] = __dp4a(av.y, bv.w, acc[1][3]);
            acc[2][0] = __dp4a(av.z, bv.x, acc[2][0]);
            acc[2][1] = __dp4a(av.z, bv.y, acc[2][1]);
            acc[2][2] = __dp4a(av.z, bv.z, acc[2][2]);
            acc[2][3] = __dp4a(av.z, bv.w, acc[2][3]);
            acc[3][0] = __dp4a(av.w, bv.x, acc[3][0]);
            acc[3][1] = __dp4a(av.w, bv.y, acc[3][1]);
            acc[3][2] = __dp4a(av.w, bv.z, acc[3][2]);
            acc[3][3] = __dp4a(av.w, bv.w, acc[3][3]);
        }
        __syncthreads();
    }

#pragma unroll
    for (int i = 0; i < 4; i++) {
        const int r = row0 + ty * 4 + i;
        if (r >= n) continue;
#pragma unroll
        for (int j = 0; j < 4; j++) {
            const int cix = col0 + tx * 4 + j;
            if (cix < n) c[r * n + cix] = acc[i][j];
        }
    }
}

extern "C" int pearlite_cuda_available(void) {
    int count = 0;
    if (cudaGetDeviceCount(&count) != cudaSuccess) return 0;
    return count > 0 ? 1 : 0;
}

// One launch for `count` independent GEMMs. `a`, `b` are count matrices of
// n*n int8 packed back to back; `c` is count matrices of n*n int32. Batch
// amortises the per-call launch/synchronise cost that otherwise dominates at
// the 64x64 consensus dimension.
extern "C" int pearlite_cuda_gemm_batch(const int8_t* a,
                                        const int8_t* b,
                                        int32_t* c,
                                        int n,
                                        int count) {
    Lease<CudaState> lease;
    if (lease.state == nullptr) return -9;
    CudaState& s = *lease.state;
    int rc = ensure_stream(s);
    if (rc != 0) return rc;
    const size_t mat_bytes = (size_t)n * (size_t)n;
    const size_t need = mat_bytes * (size_t)count;
    rc = ensure_capacity(s, need);
    if (rc != 0) return rc;

    memcpy(s.pa, a, need);
    memcpy(s.pb, b, need);
    if (cudaMemcpyAsync(s.a, s.pa, need, cudaMemcpyHostToDevice, s.stream) != cudaSuccess)
        return -4;
    if (cudaMemcpyAsync(s.b, s.pb, need, cudaMemcpyHostToDevice, s.stream) != cudaSuccess)
        return -5;

    const dim3 grid((n + BLOCK - 1) / BLOCK, (n + BLOCK - 1) / BLOCK, (unsigned)count);
    const dim3 block(16, 16);
    gemm_int8_kernel<<<grid, block, 0, s.stream>>>(s.a, s.b, s.c, n);
    // Surface a launch error (including device loss) as a return code instead
    // of letting it turn into a Rust-side panic; the caller falls back to CPU.
    if (cudaGetLastError() != cudaSuccess) return -6;
    if (cudaMemcpyAsync(s.pc, s.c, need * sizeof(int32_t), cudaMemcpyDeviceToHost, s.stream) !=
        cudaSuccess)
        return -7;
    if (cudaStreamSynchronize(s.stream) != cudaSuccess) return -8;
    memcpy(c, s.pc, need * sizeof(int32_t));
    return 0;
}

extern "C" int pearlite_cuda_gemm(const int8_t* a, const int8_t* b, int32_t* c, int n) {
    return pearlite_cuda_gemm_batch(a, b, c, n, 1);
}

// ---------------------------------------------------------------------------
// BLAKE3 on the device (BLAKE3 v1.0, single-key hashing mode).
// Mining at POUW_MATRIX_DIM=64 was CPU-bound: per attempt the CPU generated the
// matrices (BLAKE3 XOF) and hashed the 16 KiB output, while the GPU only did a
// ~17 us GEMM. These kernels move both hashes onto the GPU so mining scales with
// the card instead of the CPU. Results must stay bit-identical to the blake3
// crate; tests compare every value.
// ---------------------------------------------------------------------------

#define B3_CHUNK_START 1u
#define B3_CHUNK_END 2u
#define B3_PARENT 4u
#define B3_ROOT 8u

__device__ __forceinline__ uint32_t b3_rotr(uint32_t x, int n) {
    return (x >> n) | (x << (32 - n));
}

__device__ __forceinline__ void b3_g(uint32_t& a, uint32_t& b, uint32_t& c, uint32_t& d,
                                     uint32_t mx, uint32_t my) {
    a = a + b + mx;
    d = b3_rotr(d ^ a, 16);
    c = c + d;
    b = b3_rotr(b ^ c, 12);
    a = a + b + my;
    d = b3_rotr(d ^ a, 8);
    c = c + d;
    b = b3_rotr(b ^ c, 7);
}

__device__ void b3_compress(const uint32_t cv[8], const uint32_t m[16], unsigned long long counter,
                            uint32_t block_len, uint32_t flags, uint32_t out[16]) {
    uint32_t v[16];
#pragma unroll
    for (int i = 0; i < 8; i++) v[i] = cv[i];
    v[8] = 0x6A09E667u;
    v[9] = 0xBB67AE85u;
    v[10] = 0x3C6EF372u;
    v[11] = 0xA54FF53Au;
    v[12] = 0x510E527Fu;
    v[13] = 0x9B05688Cu;
    v[14] = 0x1F83D9ABu;
    v[15] = 0x5BE0CD19u;
    // The counter, block length and flags replace the last four words (the IV
    // tail is only used by the compression rounds, so restore the standard
    // layout here).
    v[12] = (uint32_t)counter;
    v[13] = (uint32_t)(counter >> 32);
    v[14] = block_len;
    v[15] = flags;

    static __device__ const uint8_t SCHED[7][16] = {
        {0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15},
        {2, 6, 3, 10, 7, 0, 4, 13, 1, 11, 12, 5, 9, 14, 15, 8},
        {3, 4, 10, 12, 13, 2, 7, 14, 6, 5, 9, 0, 11, 15, 8, 1},
        {10, 7, 12, 9, 14, 3, 13, 15, 4, 0, 11, 2, 5, 8, 1, 6},
        {12, 13, 9, 11, 15, 10, 14, 8, 7, 2, 5, 3, 0, 1, 6, 4},
        {9, 14, 11, 5, 8, 12, 15, 1, 13, 3, 0, 10, 2, 6, 4, 7},
        {11, 15, 5, 0, 1, 9, 8, 6, 14, 10, 2, 12, 3, 4, 7, 13}};

    for (int r = 0; r < 7; r++) {
        const uint8_t* s = SCHED[r];
        b3_g(v[0], v[4], v[8], v[12], m[s[0]], m[s[1]]);
        b3_g(v[1], v[5], v[9], v[13], m[s[2]], m[s[3]]);
        b3_g(v[2], v[6], v[10], v[14], m[s[4]], m[s[5]]);
        b3_g(v[3], v[7], v[11], v[15], m[s[6]], m[s[7]]);
        b3_g(v[0], v[5], v[10], v[15], m[s[8]], m[s[9]]);
        b3_g(v[1], v[6], v[11], v[12], m[s[10]], m[s[11]]);
        b3_g(v[2], v[7], v[8], v[13], m[s[12]], m[s[13]]);
        b3_g(v[3], v[4], v[9], v[14], m[s[14]], m[s[15]]);
    }
#pragma unroll
    for (int i = 0; i < 8; i++) {
        out[i] = v[i] ^ v[i + 8];
        out[i + 8] = v[i + 8] ^ cv[i];
    }
}

__device__ const uint32_t B3_IV[8] = {0x6A09E667u, 0xBB67AE85u, 0x3C6EF372u, 0xA54FF53Au,
                                      0x510E527Fu, 0x9B05688Cu, 0x1F83D9ABu, 0x5BE0CD19u};

// Load up to 64 bytes into 16 little-endian words, zero padded.
__device__ void b3_load_block(const uint8_t* p, uint32_t len, uint32_t m[16]) {
    uint8_t buf[64];
#pragma unroll
    for (int i = 0; i < 64; i++) buf[i] = (i < (int)len) ? p[i] : 0;
#pragma unroll
    for (int i = 0; i < 16; i++) {
        m[i] = (uint32_t)buf[i * 4] | ((uint32_t)buf[i * 4 + 1] << 8) |
               ((uint32_t)buf[i * 4 + 2] << 16) | ((uint32_t)buf[i * 4 + 3] << 24);
    }
}

__device__ void b3_write32(uint8_t* p, const uint32_t w[16]) {
#pragma unroll
    for (int i = 0; i < 8; i++) {
        p[i * 4] = (uint8_t)w[i];
        p[i * 4 + 1] = (uint8_t)(w[i] >> 8);
        p[i * 4 + 2] = (uint8_t)(w[i] >> 16);
        p[i * 4 + 3] = (uint8_t)(w[i] >> 24);
    }
}

// Matrix XOF: input is "POUW_INT8_GEMM_V1" || seed (49 bytes, one block, one
// chunk). Output block i is compress(IV, block, i, 64, CHUNK_START|CHUNK_END|ROOT).
__global__ void b3_xof_kernel(const uint8_t* seeds, int n, int count, uint8_t* dst) {
    int attempt = blockIdx.y;
    int block = blockIdx.x * blockDim.x + threadIdx.x;
    const size_t mat = (size_t)n * (size_t)n;
    const int blocks = (int)((2 * mat + 63) / 64);
    if (block >= blocks) return;

    uint8_t input[64];
    const char* domain = "POUW_INT8_GEMM_V1";
#pragma unroll
    for (int i = 0; i < 17; i++) input[i] = (uint8_t)domain[i];
#pragma unroll
    for (int i = 0; i < 32; i++) input[17 + i] = seeds[attempt * 32 + i];
#pragma unroll
    for (int i = 49; i < 64; i++) input[i] = 0;

    uint32_t m[16];
    b3_load_block(input, 49, m);
    uint32_t out[16];
    // Root output uses the final block's real length (49), not BLOCK_LEN.
    b3_compress(B3_IV, m, (unsigned long long)block, 49,
                B3_CHUNK_START | B3_CHUNK_END | B3_ROOT, out);

    // Layout expected by the GEMM kernel: all A matrices, then all B matrices.
    const size_t within = (size_t)block * 64;
    size_t offset;
    if (within < mat) {
        offset = (size_t)attempt * mat + within;
    } else {
        offset = (size_t)count * mat + (size_t)attempt * mat + (within - mat);
    }
    size_t remaining = 2 * mat - within;
    int bytes = remaining < 64 ? (int)remaining : 64;
    uint8_t buf[64];
    b3_write32(buf, out);
    b3_write32(buf + 32, out + 8);
    for (int i = 0; i < bytes; i++) dst[offset + i] = buf[i];
}

// Output commitment: BLAKE3("PRLT-I32-OUTPUT-V1" || output-as-LE-i32), fixed
// 64x64 shape: 16402 bytes = 16 full chunks + 18-byte chunk 16.
#define B3_OUT_PREFIX_LEN 18
#define B3_OUT_TOTAL (B3_OUT_PREFIX_LEN + 16384)
#define B3_OUT_CHUNKS 17

__device__ __forceinline__ uint8_t b3_out_byte(const uint8_t* out, int idx) {
    const char* prefix = "PRLT-I32-OUTPUT-V1";
    return idx < B3_OUT_PREFIX_LEN ? (uint8_t)prefix[idx] : out[idx - B3_OUT_PREFIX_LEN];
}

__global__ void b3_out_hash_kernel(const int32_t* c_all, int count, uint8_t* commitments) {
    int attempt = blockIdx.x;
    int chunk = threadIdx.x;
    __shared__ uint32_t cvs[B3_OUT_CHUNKS][8];
    if (chunk < B3_OUT_CHUNKS) {
        const uint8_t* out = (const uint8_t*)(c_all + (size_t)attempt * 4096);
        int base = chunk * 1024;
        int len = B3_OUT_TOTAL - base;
        if (len > 1024) len = 1024;
        int blocks = (len + 63) / 64;
        uint32_t cv[8];
#pragma unroll
        for (int i = 0; i < 8; i++) cv[i] = B3_IV[i];
        for (int b = 0; b < blocks; b++) {
            uint8_t bytes[64];
            int blen = len - b * 64;
            if (blen > 64) blen = 64;
#pragma unroll
            for (int i = 0; i < 64; i++) {
                bytes[i] = i < blen ? b3_out_byte(out, base + b * 64 + i) : 0;
            }
            uint32_t m[16];
            b3_load_block(bytes, 64, m);
            uint32_t flags = 0;
            if (b == 0) flags |= B3_CHUNK_START;
            if (b + 1 == blocks) flags |= B3_CHUNK_END;
            uint32_t o[16];
            b3_compress(cv, m, (unsigned long long)chunk, (uint32_t)blen, flags, o);
#pragma unroll
            for (int i = 0; i < 8; i++) cv[i] = o[i];
        }
#pragma unroll
        for (int i = 0; i < 8; i++) cvs[chunk][i] = cv[i];
    }
    __syncthreads();
    if (chunk != 0) return;

    // Merge chunks 0..15 (a perfect binary tree), then pair with chunk 16.
    uint32_t level[16][8];
#pragma unroll
    for (int i = 0; i < 16; i++)
#pragma unroll
        for (int j = 0; j < 8; j++) level[i][j] = cvs[i][j];
    int n = 16;
    while (n > 1) {
        int half = n / 2;
        for (int i = 0; i < half; i++) {
            uint32_t m[16];
#pragma unroll
            for (int j = 0; j < 8; j++) {
                m[j] = level[2 * i][j];
                m[8 + j] = level[2 * i + 1][j];
            }
            uint32_t o[16];
            b3_compress(B3_IV, m, 0, 64, B3_PARENT, o);
#pragma unroll
            for (int j = 0; j < 8; j++) level[i][j] = o[j];
        }
        n = half;
    }
    uint32_t m[16];
#pragma unroll
    for (int j = 0; j < 8; j++) {
        m[j] = level[0][j];
        m[8 + j] = cvs[16][j];
    }
    uint32_t o[16];
    b3_compress(B3_IV, m, 0, 64, B3_PARENT | B3_ROOT, o);
    b3_write32(commitments + (size_t)attempt * 32, o);
}

// Work hash: BLAKE3(seed || commitment), 64-byte input.
__global__ void b3_work_hash_kernel(const uint8_t* seeds, const uint8_t* commitments, int count,
                                    uint8_t* work) {
    int attempt = blockIdx.x;
    uint8_t input[64];
#pragma unroll
    for (int i = 0; i < 32; i++) {
        input[i] = seeds[attempt * 32 + i];
        input[32 + i] = commitments[attempt * 32 + i];
    }
    uint32_t m[16];
    b3_load_block(input, 64, m);
    uint32_t o[16];
    b3_compress(B3_IV, m, 0, 64, B3_CHUNK_START | B3_CHUNK_END | B3_ROOT, o);
    b3_write32(work + (size_t)attempt * 32, o);
}

// Scratch for the full mining pipeline.
struct MineState {
    int8_t* ab = nullptr;      // count * 2 * n * n  (A matrices, then B matrices)
    int32_t* c = nullptr;      // count * n * n
    uint8_t* seeds = nullptr;  // count * 32
    uint8_t* commit = nullptr; // count * 32
    uint8_t* work = nullptr;   // count * 32
    int n = 0;
    int count = 0;
    MineState* next = nullptr;
};

static int ensure_mine_capacity(MineState& s, int n, int count) {
    if (s.n == n && s.count >= count) return 0;
    if (s.ab) cudaFree(s.ab);
    if (s.c) cudaFree(s.c);
    if (s.seeds) cudaFree(s.seeds);
    if (s.commit) cudaFree(s.commit);
    if (s.work) cudaFree(s.work);
    s.ab = nullptr;
    s.c = nullptr;
    s.seeds = nullptr;
    s.commit = nullptr;
    s.work = nullptr;
    s.n = 0;
    s.count = 0;
    const size_t mat = (size_t)n * (size_t)n;
    if (cudaMalloc(&s.ab, 2 * mat * (size_t)count) != cudaSuccess) return -21;
    if (cudaMalloc(&s.c, mat * (size_t)count * sizeof(int32_t)) != cudaSuccess) return -22;
    if (cudaMalloc(&s.seeds, (size_t)count * 32) != cudaSuccess) return -23;
    if (cudaMalloc(&s.commit, (size_t)count * 32) != cudaSuccess) return -24;
    if (cudaMalloc(&s.work, (size_t)count * 32) != cudaSuccess) return -25;
    s.n = n;
    s.count = count;
    return 0;
}

extern "C" int pearlite_cuda_mine_batch(const uint8_t* seeds_host, int n, int count,
                                        uint8_t* commitments_out, uint8_t* work_out) {
    if (n != 64) return -30;  // fast path is defined for the consensus dimension
    Lease<MineState> mine_lease;
    if (mine_lease.state == nullptr) return -37;
    MineState& s = *mine_lease.state;
    int rc = ensure_mine_capacity(s, n, count);
    if (rc != 0) return rc;
    Lease<CudaState> lease;
    if (lease.state == nullptr) return -38;
    CudaState& cs = *lease.state;
    rc = ensure_stream(cs);
    if (rc != 0) return rc;

    const size_t mat = (size_t)n * (size_t)n;
    if (cudaMemcpyAsync(s.seeds, seeds_host, (size_t)count * 32, cudaMemcpyHostToDevice, cs.stream) !=
        cudaSuccess)
        return -31;

    const int blocks = (int)((2 * mat + 63) / 64);
    dim3 xof_grid((blocks + 127) / 128, count);
    b3_xof_kernel<<<xof_grid, 128, 0, cs.stream>>>(s.seeds, n, count, (uint8_t*)s.ab);

    dim3 gemm_grid((n + BLOCK - 1) / BLOCK, (n + BLOCK - 1) / BLOCK, (unsigned)count);
    dim3 gemm_block(16, 16);
    int8_t* a = s.ab;
    int8_t* b = s.ab + mat * (size_t)count;
    gemm_int8_kernel<<<gemm_grid, gemm_block, 0, cs.stream>>>(a, b, s.c, n);

    b3_out_hash_kernel<<<count, B3_OUT_CHUNKS, 0, cs.stream>>>(s.c, count, s.commit);
    b3_work_hash_kernel<<<count, 1, 0, cs.stream>>>(s.seeds, s.commit, count, s.work);

    if (cudaGetLastError() != cudaSuccess) return -36;
    if (cudaStreamSynchronize(cs.stream) != cudaSuccess) return -32;
    if (cudaMemcpyAsync(commitments_out, s.commit, (size_t)count * 32, cudaMemcpyDeviceToHost,
                        cs.stream) != cudaSuccess)
        return -33;
    if (cudaMemcpyAsync(work_out, s.work, (size_t)count * 32, cudaMemcpyDeviceToHost,
                        cs.stream) != cudaSuccess)
        return -34;
    if (cudaStreamSynchronize(cs.stream) != cudaSuccess) return -35;
    return 0;
}

// Test hook: how many mining scratch states have ever been allocated.
extern "C" int pearlite_cuda_debug_mine_states(void) {
    pthread_mutex_lock(&Pool<MineState>::lock);
    const int n = Pool<MineState>::created;
    pthread_mutex_unlock(&Pool<MineState>::lock);
    return n;
}

// Test hooks: expose the two hash kernels so the Rust tests can compare them
// against the blake3 crate directly.
extern "C" int pearlite_cuda_debug_xof(const uint8_t* seed, int n, uint8_t* out_host) {
    // The XOF packing assumes whole u32 words and consensus shape.
    if (n != 64 || n % 64 != 0) return -98;
    const size_t bytes = 2 * (size_t)n * (size_t)n;
    uint8_t* dev = nullptr;
    uint8_t* dseed = nullptr;
    if (cudaMalloc(&dev, bytes) != cudaSuccess) return -1;
    if (cudaMalloc(&dseed, 32) != cudaSuccess) return -2;
    if (cudaMemcpy(dseed, seed, 32, cudaMemcpyHostToDevice) != cudaSuccess) return -3;
    const int blocks = (int)((bytes + 63) / 64);
    dim3 grid((blocks + 127) / 128, 1);
    b3_xof_kernel<<<grid, 128>>>(dseed, n, 1, dev);
    if (cudaDeviceSynchronize() != cudaSuccess) return -4;
    if (cudaMemcpy(out_host, dev, bytes, cudaMemcpyDeviceToHost) != cudaSuccess) return -5;
    cudaFree(dev);
    cudaFree(dseed);
    return 0;
}

extern "C" int pearlite_cuda_debug_hash(const int32_t* c_host, uint8_t* out_host) {
    int32_t* dev = nullptr;
    uint8_t* dcommit = nullptr;
    if (cudaMalloc(&dev, 4096 * sizeof(int32_t)) != cudaSuccess) return -1;
    if (cudaMalloc(&dcommit, 32) != cudaSuccess) return -2;
    if (cudaMemcpy(dev, c_host, 4096 * sizeof(int32_t), cudaMemcpyHostToDevice) != cudaSuccess)
        return -3;
    b3_out_hash_kernel<<<1, 17>>>(dev, 1, dcommit);
    if (cudaDeviceSynchronize() != cudaSuccess) return -4;
    if (cudaMemcpy(out_host, dcommit, 32, cudaMemcpyDeviceToHost) != cudaSuccess) return -5;
    cudaFree(dev);
    cudaFree(dcommit);
    return 0;
}

__global__ void b3_debug_kernel(const uint8_t* in64, uint8_t* out32) {
    uint32_t m[16];
    b3_load_block(in64, 64, m);
    uint32_t o[16];
    b3_compress(B3_IV, m, 0, 64, B3_CHUNK_START | B3_CHUNK_END | B3_ROOT, o);
    b3_write32(out32, o);
}

extern "C" int pearlite_cuda_debug_blake3_64(const uint8_t* in64, uint8_t* out32) {
    uint8_t* din = nullptr;
    uint8_t* dout = nullptr;
    if (cudaMalloc(&din, 64) != cudaSuccess) return -1;
    if (cudaMalloc(&dout, 32) != cudaSuccess) return -2;
    if (cudaMemcpy(din, in64, 64, cudaMemcpyHostToDevice) != cudaSuccess) return -3;
    b3_debug_kernel<<<1, 1>>>(din, dout);
    if (cudaDeviceSynchronize() != cudaSuccess) return -4;
    if (cudaMemcpy(out32, dout, 32, cudaMemcpyDeviceToHost) != cudaSuccess) return -5;
    cudaFree(din);
    cudaFree(dout);
    return 0;
}

// Fixed-shape BLAKE3 for the commitment input (16402 bytes: 16 full chunks +
// 18-byte chunk 16). No recursion: CUDA device code cannot recurse.
__global__ void b3_hash_17_kernel(const uint8_t* in, uint8_t* out32) {
    int chunk = threadIdx.x;
    __shared__ uint32_t cvs[B3_OUT_CHUNKS][8];
    if (chunk < B3_OUT_CHUNKS) {
        int base = chunk * 1024;
        int len = B3_OUT_TOTAL - base;
        if (len > 1024) len = 1024;
        int blocks = (len + 63) / 64;
        uint32_t cv[8];
#pragma unroll
        for (int i = 0; i < 8; i++) cv[i] = B3_IV[i];
        for (int b = 0; b < blocks; b++) {
            int blen = len - b * 64;
            if (blen > 64) blen = 64;
            uint32_t m[16];
            b3_load_block(in + base + b * 64, blen, m);
            uint32_t flags = 0;
            if (b == 0) flags |= B3_CHUNK_START;
            if (b + 1 == blocks) flags |= B3_CHUNK_END;
            uint32_t o[16];
            b3_compress(cv, m, (unsigned long long)chunk, (uint32_t)blen, flags, o);
#pragma unroll
            for (int i = 0; i < 8; i++) cv[i] = o[i];
        }
#pragma unroll
        for (int i = 0; i < 8; i++) cvs[chunk][i] = cv[i];
    }
    __syncthreads();
    if (chunk != 0) return;

    uint32_t level[16][8];
#pragma unroll
    for (int i = 0; i < 16; i++)
#pragma unroll
        for (int j = 0; j < 8; j++) level[i][j] = cvs[i][j];
    int n = 16;
    while (n > 1) {
        int half = n / 2;
        for (int i = 0; i < half; i++) {
            uint32_t m[16];
#pragma unroll
            for (int j = 0; j < 8; j++) {
                m[j] = level[2 * i][j];
                m[8 + j] = level[2 * i + 1][j];
            }
            uint32_t o[16];
            b3_compress(B3_IV, m, 0, 64, B3_PARENT, o);
#pragma unroll
            for (int j = 0; j < 8; j++) level[i][j] = o[j];
        }
        n = half;
    }
    uint32_t m[16];
#pragma unroll
    for (int j = 0; j < 8; j++) {
        m[j] = level[0][j];
        m[8 + j] = cvs[16][j];
    }
    uint32_t o[16];
    b3_compress(B3_IV, m, 0, 64, B3_PARENT | B3_ROOT, o);
    b3_write32(out32, o);
}

extern "C" int pearlite_cuda_debug_hash_bytes(const uint8_t* in, int len, uint8_t* out32) {
    if (len != B3_OUT_TOTAL) return -99;
    uint8_t* din = nullptr;
    uint8_t* dout = nullptr;
    if (cudaMalloc(&din, len) != cudaSuccess) return -1;
    if (cudaMalloc(&dout, 32) != cudaSuccess) return -2;
    if (cudaMemcpy(din, in, len, cudaMemcpyHostToDevice) != cudaSuccess) return -3;
    b3_hash_17_kernel<<<1, B3_OUT_CHUNKS>>>(din, dout);
    {
        cudaError_t e = cudaDeviceSynchronize();
        if (e != cudaSuccess) return -1000 - (int)e;
    }
    if (cudaMemcpy(out32, dout, 32, cudaMemcpyDeviceToHost) != cudaSuccess) return -5;
    cudaFree(din);
    cudaFree(dout);
    return 0;
}
