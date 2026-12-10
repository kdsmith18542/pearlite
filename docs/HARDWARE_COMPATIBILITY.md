# Pearlite Hardware Compatibility & Hashing Unit

Status: **measured where stated, expected otherwise**. Nothing in this table is
a promise until it is reproduced on the named card with `node bench`.

## 1. Consensus floor: GTX 1080 (Pascal, `sm_61`)

Pearlite consensus only requires `INT8 × INT8 → INT32`. That keeps Pascal-class
consumer cards eligible; no FP8, tensor-core, or vendor-specific instruction is
allowed in consensus (AGENTS.md #2).

Measured on a Pascal GTX 1080 (bit-exact match with the CPU reference):

| Backend | Shape | Result |
| :--- | :--- | :--- |
| wgpu/WGSL tiled shared-memory kernel (KTILE 32) | 256×256 | 105.697 GOPS |
| wgpu/WGSL tiled shared-memory kernel (KTILE 32) | 512×512 | 286.304 GOPS |
| CUDA `__dp4a` (4×4 register tile) | 512×512 | 644.694 GOPS |
| CPU reference | any | bit-exact oracle |

`1 GOPS = 10^9 INT8 MAC/s = 10^9 PRLT H/s`. Pearlite reports **PRLT H/s**
(1 H = one INT8 multiply-accumulate); it never quotes Pearl's H/s or an
"equivalent ops" number that hides the MAC definition.

The Pascal peak is far above the measured kernel (~35 TOPS theoretical vs
~0.65 TOPS measured CUDA / ~0.29 TOPS measured WGSL). The gap is the optimization backlog: larger register
tiles and `dp4a` scheduling. `wgpu`/`naga` 22 do **not** expose WGSL
`dot4I8Packed` (checked in the pinned crate sources), so that path stays
blocked until the toolchain adds it; the CUDA `__dp4a` path already uses the
instruction directly.

## 2. Driver/toolkit pinning (Pascal)

- NVIDIA **R580 legacy** is the last driver branch with Pascal support; pin it
  for reproducible GTX 1080 benchmarks.
- Use a CUDA toolkit that still targets `sm_61` (12.x has kept `sm_61`; verify
  before publishing a binary).
- The WGSL/Vulkan path has no CUDA dependency and is the portability fallback.

## 3. VRAM policy

- Consensus mining working set: **≤ 512 MB** (`MAX_MINING_WORKING_SET_BYTES`),
  enforced by a unit test at the fixed 64×64 dimension.
- Paid jobs declare `min_vram_mb`; miners skip jobs above their budget
  (`node run --vram-mb`, default 6000 MB). This leaves roughly 2 GB headroom on
  an 8 GB card.
- 4-6 GB cards remain eligible for fallback mining regardless of job size.

## 4. Cross-vendor status

| Vendor / API | Status | Evidence |
| :--- | :--- | :--- |
| NVIDIA Vulkan (wgpu) | measured | GTX 1080 table above |
| NVIDIA CUDA `dp4a` | measured | GTX 1080 table above |
| AMD ROCm/HIP | **deferred** | needs AMD hardware to build and verify |
| AMD Vulkan (wgpu) | expected | same WGSL kernel, not benchmarked yet |
| Intel Arc (Vulkan) | expected | same WGSL kernel, not benchmarked yet |
| Apple Metal (wgpu) | expected | same WGSL kernel, not benchmarked yet |
| CPU fallback | measured | bit-exact reference on every test run |

Rows that have not been reproduced on real hardware stay **expected**. A benchmark claim without a card, driver, shape, and
bit-exact result is not evidence.

### 4.1 Pool worker parallelism

`pool-mine --threads N` searches nonces on N threads, each with its own backend
and CUDA stream (default 1). At the 64x64 consensus dimension the per-attempt
overhead used to dominate: one unbatched CUDA call cost ~200 us for ~17 us of
real work, so the GPU sat idle. Mining now evaluates a batch of 64 nonces per
launch (the shader and the CUDA kernel index the batch with their z
workgroup/block dimension), the output hash is a single BLAKE3 pass, and
matrices are generated into reused buffers.

Measured on a GTX 1080 (12-core host, 3 s runs):

| Backend | attempts/s | effective PRLT GH/s at 64^3 |
| :--- | :--- | :--- |
| CUDA `dp4a`, 1 thread | 37,000 | 9.7 |
| Vulkan/WGSL, 1 thread | 30,800 | 8.1 |
| unbatched CUDA (before) | 3,600 | 0.95 |

`--threads` above 1 barely raises the share rate: steps 1, 2 and 4 of an attempt
(header hash, BLAKE3 XOF matrix generation, output hash) are CPU work, so extra
threads mostly burn CPU. On a 12-core Ryzen, `--threads 12` held the GPU at
65-70% but pushed the package to 84 C; `--threads 1` is the default for that
reason. For GPU-dominant mining the chain dimension would have to grow (a
consensus change), not the thread count.

## 5. Tensor-path evaluation

Vulkan cooperative-matrix / tensor-core paths are **not** consensus
requirements. They may be added as optional fast paths only if they produce
bit-identical `i32` output to `gemm_cpu`; otherwise they are rejected. wgpu 22
does not expose a portable cooperative-matrix API, so the near-term work is
Pascal `dp4a` and WGSL tiling, not a vendor tensor path.
