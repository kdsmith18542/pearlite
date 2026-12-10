# Pearlite Hardware Compatibility & Hashing Unit

Status: **measured where stated, expected otherwise**. Nothing in this table is
a promise until it is reproduced on the named card with `node bench`.

## 1. Consensus floor: GTX 1080 (Pascal, `sm_61`)

Pearlite consensus only requires `INT8 × INT8 → INT32`. That keeps Pascal-class
consumer cards eligible; no FP8, tensor-core, or vendor-specific instruction is
allowed in consensus (AGENTS.md #2).

Measured on a Pascal GTX 1080 (existing benchmark run, bit-exact CPU match):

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
- 4–6 GB cards remain eligible for fallback mining regardless of job size.

## 4. Cross-vendor status

| Vendor / API | Status | Evidence |
| :--- | :--- | :--- |
| NVIDIA Vulkan (wgpu) | measured | GTX 1080 table above |
| NVIDIA CUDA `dp4a` | measured | GTX 1080 table above |
| AMD ROCm/HIP | **deferred** | no AMD GPU on the build host; maintainer accepted deferral 2026-12-10 |
| AMD Vulkan (wgpu) | expected | same WGSL kernel, not benchmarked here |
| Intel Arc (Vulkan) | **deferred** | no Intel GPU on the build host; maintainer accepted deferral 2026-12-10 |
| Apple Metal (wgpu) | expected | same WGSL kernel, not benchmarked here |
| CPU fallback | measured | bit-exact reference on every test run |

The hardware table in `README.md` must keep the word **Expected** for rows that
have not been reproduced. A benchmark claim without a card, driver, shape, and
bit-exact result is not evidence.

## 5. Tensor-path evaluation

Vulkan cooperative-matrix / tensor-core paths are **not** consensus
requirements. They may be added as optional fast paths only if they produce
bit-identical `i32` output to `gemm_cpu`; otherwise they are rejected. wgpu 22
does not expose a portable cooperative-matrix API, so the near-term work is
Pascal `dp4a` and WGSL tiling, not a vendor tensor path.
