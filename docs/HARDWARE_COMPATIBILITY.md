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
and CUDA stream (default 1). Mining runs the whole attempt on the card: matrix
generation (BLAKE3 XOF), the `INT8` GEMM, the output commitment (BLAKE3 tree)
and the work hash. The CPU only derives one header seed per nonce (~1 us) and
verifies a candidate with the reference implementation before it is submitted,
so a GPU bug can never publish an invalid share.

Measured on a GTX 1080 (12-core host). Vulkan rows: 8 s runs of the ignored
`bench_mining_batch_sizes` test; CUDA rows at batch 64, 1024 and 4096: 5 s
runs of the same test built with `--features cuda`; other CUDA rows: 3 s runs.

| Configuration | attempts/s | effective PRLT GH/s at 64^3 | CPU | GPU |
| :--- | :--- | :--- | :--- | :--- |
| CUDA, full pipeline on GPU, batch 1024 | 323,000 | 84.8 | 1 core | ~79% |
| CUDA, full pipeline on GPU, batch 4096 | 347,000 | 90.9 | 1 core | ~79% |
| CUDA, full pipeline on GPU, batch 64 | 316,000 | 82.8 | 1 core | ~79% |
| Vulkan/WGSL, full pipeline on GPU, batch 1024 (default) | 331,000 | 86.8 | 0.18 core | ~81%, 63 C |
| Vulkan/WGSL, full pipeline on GPU, batch 4096 | 355,000 | 93.0 | 0.16 core | ~81% |
| Vulkan/WGSL, full pipeline on GPU, batch 64 | 120,000 | 31.5 | 0.15 core | - |
| CUDA, hashing on CPU (batched) | 37,000 | 9.7 | 1 core | ~30% |
| Vulkan/WGSL, hashing on CPU | 30,800 | 8.1 | 1 core | - |
| CUDA, unbatched | 3,600 | 0.95 | 1 core | ~30% |

Batch size matters little for CUDA, which already overlapped launches well;
it keeps one CPU core busy waiting on the device. Vulkan matches its rate at a
fifth of a core, so a default build (no `cuda` feature) is the better choice
on this card.

Both GPU backends now run the whole attempt (matrix BLAKE3 XOF, GEMM,
commitment tree, work hash) on the card; the CPU derives one header seed per
nonce. WGSL needs no CUDA runtime, so AMD, Intel and Apple miners get the same
GPU-side hashing through Vulkan/Metal/DX12. Before this, steps 1, 2 and 4 of an
attempt were CPU work and dominated the loop; extra `--threads` only heated the
CPU (12 threads: 84 C package, 65-70% GPU).

GPU backends mine 1024 nonces per launch by default (the CPU path keeps 64 so
it reacts to new jobs quickly). Gains level off above 1024 while buffer memory
keeps growing (about 24 MB at 1024, 96 MB at 4096); set `PEARLITE_MINE_BATCH`
(1 to 4096) to tune for a card. The CUDA rows were measured before this
default changed.

If a GPU result ever differs from the CPU reference, the miner reports it once
and continues on the CPU path for the rest of the run, so a driver or kernel
bug costs speed, never a stuck miner.

Each BLAKE3 value is bit-identical to the `blake3` crate on both backends:
`test_gpu_mine_batch_matches_cpu` (WGSL and CUDA, two batch sizes),
`test_gpu_mine_stages_match_cpu` (WGSL matrices and GEMM output) and
`test_cuda_mine_batch_matches_cpu` compare the primitive compression, the
matrix XOF, the 17-chunk commitment tree and the work hash.

## 5. Tensor-path evaluation

Vulkan cooperative-matrix / tensor-core paths are **not** consensus
requirements. They may be added as optional fast paths only if they produce
bit-identical `i32` output to `gemm_cpu`; otherwise they are rejected. wgpu 22
does not expose a portable cooperative-matrix API, so the near-term work is
Pascal `dp4a` and WGSL tiling, not a vendor tensor path.
