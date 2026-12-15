# Integer Inference Specification (v0.1)

This document defines the arithmetic of paid compute jobs. Jobs use integers only;
floating point is not allowed in consensus, job execution or proofs.

Sections 1 to 3 describe the current job format. Section 4 describes extensions
that are not implemented.

## 1. Current job format

A `ComputeJobPayload` holds:

| Field | Type | Limit |
| :--- | :--- | :--- |
| `dim` | `u32` | 1 to 64 |
| `layers` | `u32` | 1 to 16 |
| `weights_a` | `dim × dim` values of `i8` | |
| `input_b` | `dim × dim` values of `i8` | |

Every layer multiplies the same weights by the current input, using wrapping `i32`
arithmetic:

```text
acc[row, col] = sum_k weights_a[row, k] * input[k, col]
```

The output becomes the next layer's input after an arithmetic right shift and
truncation to the low 8 bits:

```text
input[i] = (acc[i] >> 8) as i8
```

The last layer's `acc` values are the job's output.

## 2. Verification

* The reference implementation is `consensus::execute_compute_job_cpu`.
* A `JobClaim` carries the payload and one BLAKE3 hash of each layer's `i32` output
  (`layer_roots`). Every node re-executes all layers and compares every hash.
* A `Challenge` names one layer. Nodes re-execute the payload and accept the
  challenge only if the claimed hash of that layer is wrong.
* GPU kernels must match the CPU reference exactly.

## 3. Resource limits

* A block carries at most 100 job transactions and 8,388,608 job MACs, within the
  2,000,000-byte block limit.
* `min_vram_mb` in the escrow states the VRAM a miner should have. Miners use it to
  choose jobs (`node run --vram-mb`, default 6,000 MB).

## 4. Planned extensions

A new job type must be specified here and covered by deterministic tests before
nodes accept it.

### 4.1 Scaled layers

Per-layer constants, committed in the payload, will scale the output:

```text
y = clamp((acc * M) >> S, -128, 127)
```

`M` is a `u32` of at least 1 and `S` is 0 to 31. The product is computed in `i64`, so
it cannot overflow. The shift is arithmetic and rounds toward negative infinity.
The current format corresponds to `M = 1` and `S = 8`, but wraps instead of
clamping.

The reference helper `consensus::requantize_i32` implements this formula and is
checked against an `i128` scalar reference by
`test_requantize_matches_scalar_reference`. Committing `M` and `S` in a new
payload version remains to be done.

### 4.2 Activation functions

| Function | Definition |
| :--- | :--- |
| ReLU | `max(0, y)` |
| Clamped identity | `clamp(y, -128, 127)` |
| GELU | A 256-entry `i8` lookup table indexed by `y + 128` |
| Tanh | A piecewise-linear integer table |

Tables will be committed by BLAKE3 hash in the payload, so every node uses the same
values. Each must be checked against a reference before it is enabled.

### 4.3 Not supported

* LayerNorm and RMSNorm, which need an integer square root and a rounding rule
* Softmax and attention, which need a fixed-point exponential
* Any operation that depends on hardware rounding, fused multiply-add or
  flush-to-zero behavior
