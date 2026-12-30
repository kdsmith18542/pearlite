# Forge Ticket (research design)

A forge ticket would make buyers' matrix multiplications act as the mining lottery,
replacing today's synthetic workload. This is a research design. **It is not part of
consensus**, and it will not be activated until the security questions in section 3
are answered.

## 1. Goal

Mining work that is directly useful to a buyer, verifiable without trusting the
buyer, the miner or special hardware.

## 2. Construction

1. **Job commitment.** The escrow commits to the job's weights, input and tile
   shape.
2. **Seed.** Each attempt derives a seed from the chain state, the job, the tile
   position and a nonce.
3. **Noise.** The seed expands into a low-rank integer matrix `E = EL · ER`. `EL`
   holds uniform 6-bit values, and each column of `ER` holds one `+1` and one `-1`.
   The noised entries stay within `i8`.
4. **Compute.** The miner multiplies the noised tile with the standard
   `INT8 × INT8 → INT32` kernel and commits to the transcript.
5. **Ticket.** The attempt wins if the ticket hash, which binds the seed, job, tile,
   nonce, transcript and output, is at or below the target.
6. **Denoise.** The verifier removes the low-rank noise in `O(n² r)` and checks the
   transcript and the output.
7. **Result.** The denoised tile is the buyer's result. The buyer's fee pays the
   miner, and chain weight remains proof of work only.

## 3. Open questions

* **INT8 noise security.** The published analysis
  ([Komargodski and Weinstein](https://arxiv.org/abs/2504.09971)) does not cover
  `i8` inputs with `i32` accumulation. It must be shown that a tile cannot be
  approximated without doing the work, including for low-rank inputs and dishonest
  buyers.
* **Sensitivity.** Removing any single noise entry must change the product, the
  INT8 analogue of the condition in [Ding](https://arxiv.org/abs/2610.25347).
* **Verification cost.** Verifying a ticket must be cheaper than repeating the tile.
* **Binding.** Relabelling, replaying a partial transcript or searching over tile
  positions must give no advantage.
* **Data availability.** A claim must be invalid if its payload or output is missing.

## 4. Constraints

* The kernel stays `INT8 × INT8 → INT32`. FP8 and vendor-specific tensor
  instructions are out of scope.
* Hardware attestation does not replace verification.

## 5. Prototype

`crates/consensus/src/forge.rs` implements the deterministic parts so that they can
be tested. Block acceptance does not call it.

| Function | Purpose |
| :--- | :--- |
| `forge_seed` | `BLAKE3("PRLT-FORGE-V1" \|\| chain_seed \|\| job_txid \|\| tile_row \|\| tile_col \|\| nonce)` |
| `forge_noise` | Derives `EL` and `ER` for a dimension up to 256 and a rank up to 32 |
| `forge_transcript` | Returns the noised transcript and denoised output commitments |
| `try_forge`, `verify_forge_ticket` | Create and verify a ticket |

The prototype differs from the design in three ways:

* It generates its matrices from `chain_seed` instead of reading a buyer's payload.
* It adds the noise to the product, not to the inputs.
* It verifies a ticket by repeating the whole computation.

## 6. Activation tests

Before activation, tests must show that:

1. a forged ticket with a plausible transcript fails verification,
2. a ticket cannot be replayed for another job or tile,
3. a low-rank adversarial input still requires the full work,
4. GPU and CPU transcripts are bit-identical,
5. a buyer can verify a denoised tile without receiving the full model.
