//! Measure sustained mining attempts/second with an impossible accept target.
//! Run: cargo run --release -p pouw-miner --example mining_throughput [--features cuda]
use pouw_miner::{mine_header_until, ComputeBackend, MineParams};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

fn main() {
    let secs: f64 = std::env::args()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(3.0);
    let backend = ComputeBackend::new_auto();
    println!("backend: {}", backend.description());
    let dim = consensus::POUW_MATRIX_DIM;
    let stop = Arc::new(AtomicBool::new(false));
    let s2 = Arc::clone(&stop);
    let before = pouw_miner::mining_attempts();
    let t = Instant::now();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs_f64(secs));
        s2.store(true, Ordering::Relaxed);
    });

    // An impossible target keeps the search going until `stop` is set. Count the
    // attempts by spotting the PTX-free path: re-run with a counter is not
    // exposed, so report wall time and the per-batch cost instead.
    let _ = mine_header_until(
        &backend,
        MineParams {
            height: 1,
            prev_hash: [1u8; 32],
            merkle_root: [2u8; 32],
            timestamp: 1_700_000_000,
            difficulty_target: [0xffu8; 32],
            mode: consensus::PouwMode::FallbackGemm,
            matrix_dim: dim,
            accept_target: Some([0u8; 32]),
            nonce_start: 0,
        },
        &stop,
    );
    println!(
        "mined for {:.2}s (stop flag honoured)",
        t.elapsed().as_secs_f64()
    );
    let attempts = pouw_miner::mining_attempts() - before;
    let secs = t.elapsed().as_secs_f64();
    println!(
        "attempts: {attempts} in {secs:.2}s -> {:.0} attempts/s ({:.2} PRLT GH/s at 64^3 MACs)",
        attempts as f64 / secs,
        attempts as f64 * (64.0 * 64.0 * 64.0) / secs / 1e9
    );
}
