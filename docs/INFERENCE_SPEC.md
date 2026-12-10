# Pearlite Integer-Only Inference Specification (v0.1)

Status: **normative gate for paid jobs**. This document defines the arithmetic a
`PaidJob` must use before Pearlite accepts non-GEMM work. Until a job type is
listed here and covered by a deterministic test, miners may only claim
`ComputeJobPayload` GEMM jobs.

No floating point is permitted in consensus, job execution, or claim proofs.
All quantities are integers with explicit widths and rounding.

## 1. Tensor contract

| Item | Type | Range |
| :--- | :--- | :--- |
| Activation / weight | `i8` | `-128..=127` |
| Accumulator | `i32` wrapping | `i32::MIN..=i32::MAX` |
| Scale multiplier | `u32` | `1..=u32::MAX` |
| Right shift | `u8` | `0..=31` |

A layer computes, for every output element:

```text
acc = sum_k A[row, k] * B[k, col]        // i32 wrapping_add / wrapping_mul
y   = clamp((acc * M) >> S, -128, 127)  // arithmetic shift, round toward -inf
```

`M` and `S` are per-layer constants committed in the job payload. They are
integers; no `f32`, `f64`, `powf`, or implementation-defined float behaviour is
allowed. Multiplication uses `i64` internally so the `acc * M` product cannot
overflow before the shift.

## 2. Requantisation and nonlinearities

The current job runner uses the deterministic requantisation step

```text
next_input[i] = (acc[i] >> 8) as i8
```

This is a special case of section 1 with `M = 1`, `S = 8`, and wrapping truncation.
Every GPU backend must reproduce it bit-for-bit (`gemm_cpu` is the reference).

Allowed nonlinearities for a future paid-job version:

1. **ReLU:** `max(0, y)`, exact, no table.
2. **Clamped identity:** `clamp(y, -128, 127)`, exact.
3. **Integer GELU lookup:** a 256-entry `i8` table committed by BLAKE3 in the
   job payload; index by `y + 128`. The table itself is consensus data, so every
   node uses the same values.
4. **Integer tanh approximation:** piecewise-linear table with the same
   commitment rule.

Disallowed until a separate specification and audit:

- LayerNorm / RMSNorm with square roots or division (would need a deterministic
  integer `isqrt` and rounding spec).
- Softmax / attention (requires a fixed-point exponential).
- Any operation whose result depends on hardware rounding modes, fused
  multiply-add contraction, or tensor-core flush-to-zero behaviour.

## 3. Determinism and verification

- The reference implementation is `consensus::execute_compute_job_cpu`; the payload travels inside the `JobClaim` so verification does not depend on a local blob store.
- A `JobClaim` commits to the BLAKE3 hash of every layer's `i32` output
  (`layer_roots`). The chain re-executes all layers and compares every root.
- A `Challenge` names one layer; consensus re-executes the payload and checks
  that layer's committed root. The claim amount is the miner bond; the
  challenger must add at least `MIN_CHALLENGE_BOND`.
- GPU kernels are accepted only when they match the CPU reference exactly. The
  existing WGSL/CUDA `INT8 × INT8 → INT32` kernels are covered by
  `test_backend_matches_cpu_exact`.

## 4. Resource bounds

- Mining working set is at most **512 MB** by consensus
  (`MAX_MINING_WORKING_SET_BYTES`); at `POUW_MATRIX_DIM = 64` the live set is
  only a few tens of KiB.
- A job declares `min_vram_mb` in `JobEscrow`; a miner with a smaller budget
  skips it (`node run --vram-mb`). The default policy is 6 GB, leaving headroom
  on 8 GB cards.
- A block is capped at **2 MB** canonical bytes and **100** job transactions.

## 5. Open work

- Commit `M`, `S`, and optional activation tables in `ComputeJobPayload` (the
  current v1 payload is GEMM-only).
- Add a property test that random `(acc, M, S)` pairs match a scalar reference.
- Audit the fixed-point GELU table before enabling it on mainnet.
