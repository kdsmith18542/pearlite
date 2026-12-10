# Genesis Parameters (candidate)

Status: **candidate, not frozen**. These are the values compiled into the
current build and exercised by the 19-block hosted chain. The public testnet and
mainnet will get a fresh genesis after the audit; changing any value below is a
chain reset.

## 1. Network

| Parameter | Value | Source |
| :--- | :--- | :--- |
| Name / ticker | Pearlite / `PRLT` | README, ARCHITECTURE |
| Minor unit | `nacre` (1 PRLT = 1,000,000 nacre) | `consensus::DECIMALS = 6` |
| Target block time | 60 s | `TARGET_BLOCK_TIME_SECS` |
| Difficulty | LWMA 60, full 256-bit targets | `LWMA_WINDOW`, `retarget_difficulty_target` |
| Timestamp rules | 11-header MTP lower bound, +2 h future drift | `MEDIAN_TIME_PAST_WINDOW`, `MAX_FUTURE_DRIFT_SECS` |
| Work dimension | 64×64 `INT8 × INT8 → INT32` | `POUW_MATRIX_DIM` |
| Challenge window | 720 blocks (12 h) | `utxo::CHALLENGE_WINDOW` |
| Max block size | 2,000,000 canonical bytes | `MAX_BLOCK_BYTES` |
| Max job txs/block | 100 | `MAX_JOB_TXS_PER_BLOCK` |
| Max txs/block | 10,000 | `MAX_TXS_PER_BLOCK` |
| Min relay fee | 1 nacre/byte (node policy) | `MIN_RELAY_FEE_PER_BYTE` |
| Job fee burn | 5% | `utxo::JOB_FEE_BURN_BPS = 500` |
| Signatures | ML-DSA-44; Ed25519 sunset at height 1 | `ED25519_SUNSET_HEIGHT` |
| Hashing | BLAKE3-256 | canonical encodings |
| Premine / VC | 0% / 0% | ARCHITECTURE §5 |

## 2. Emission

| Parameter | Value |
| :--- | :--- |
| Initial reward after ramp | 347 PRLT/block (`INITIAL_BLOCK_REWARD`) |
| Launch ramp | 0 → full over 30,000 blocks (`LAUNCH_RAMP_BLOCKS`); unpaid not minted |
| Decay | fixed-point half-life of 2,000,000 blocks (`HALVING_INTERVAL_BLOCKS`) |
| Tail | 10 PRLT/block permanent (`TAIL_BLOCK_REWARD`), intentionally uncapped |
| Decay-curve total | pinned to the 1B band by `test_emission_schedule_is_integer_and_hits_1b` |

## 3. Candidate genesis (hosted chain)

| Item | Value |
| :--- | :--- |
| Height | 0 |
| Timestamp | `1_700_000_000` (placeholder; set to launch time for the real genesis) |
| Genesis coinbase | 0 nacre to the fixed burn address `[0u8; 32]` (no premine, node-key independent) |
| Genesis hash | `bb758951ea6f6c7991c71d26cdd3a3e9adf10e7a3bd7785bb992381a7d454eb3` |
| Hosted tip at verification | height 19, hash `9f2adf0f9e286bfcc28ae57588fc54a82c83266f96598bb46a4e0fc160a2e8c2` |
| Testnet genesis (prepared) | timestamp `1_780_000_000`, lock `0x7e…7e`, hash `1290318540c4bfc1fdbaffde6e06d02c5a221712780f3c0b7f002f6d86771c05` |

The genesis hash **will change** when the placeholder timestamp or pool address
is replaced. Do not publish this hash as the mainnet genesis.

## 4. Freeze checklist

- [ ] Set the genesis timestamp to the announced launch time.
- [ ] Decide whether the genesis coinbase address is a burn/zero output or a
      documented no-premine output.
- [ ] Publish release binaries + SHA-256 checksums.
- [ ] Run `node verify` on a fresh chain built from the frozen genesis.
- [ ] Record the genesis hash in README, DEPLOY_VPS.md, and the release notes.
- [ ] Repeat the drills in [DRILLS.md](DRILLS.md).
