mod p2p;
mod pool;
mod rpc;
mod state;
mod upnp;
mod watcher;

use anyhow::Result;
use clap::{Parser, Subcommand, ValueEnum};
use consensus::{
    block_reward, compute_merkle_root, median_time_past, retarget_difficulty_target,
    verify_pouw_certificate, Block, PouwMode, MEDIAN_TIME_PAST_WINDOW, POUW_MATRIX_DIM,
    TARGET_BLOCK_TIME_SECS,
};
use pouw_miner::{
    mine_header, run_benchmark, verify_mining_pipeline, BackendChoice, ComputeBackend, MineParams,
};
use state::{Network, NodeState, P2pMessage};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use storage::blobs::BlobStore;
use storage::ChainStore;
use utxo::{
    OutPoint, OutputLock, SigningKey, Transaction, TxInput, TxKind, TxOutput, UtxoSet,
    CHALLENGE_WINDOW, DEFAULT_MIN_VRAM_MB,
};

#[derive(Clone, Copy, Debug, ValueEnum)]
enum BackendArg {
    Auto,
    Vulkan,
    Metal,
    Dx12,
    Cuda,
    Cpu,
}

impl From<BackendArg> for BackendChoice {
    fn from(value: BackendArg) -> Self {
        match value {
            BackendArg::Auto => Self::Auto,
            BackendArg::Vulkan => Self::Vulkan,
            BackendArg::Metal => Self::Metal,
            BackendArg::Dx12 => Self::Dx12,
            BackendArg::Cuda => Self::Cuda,
            BackendArg::Cpu => Self::Cpu,
        }
    }
}

#[derive(Parser)]
#[command(name = "node", about = "PoUW L1 Node & Devnet Runner")]
struct Cli {
    /// Compute backend. auto falls back to CPU; an explicit backend fails if unavailable.
    #[arg(long, global = true, value_enum, default_value_t = BackendArg::Auto)]
    backend: BackendArg,
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Run cross-vendor wgpu INT8 GEMM benchmark and verify bit-exact CPU match.
    Bench {
        #[arg(long, default_value_t = 128)]
        dim: u32,
        #[arg(long, default_value_t = 5)]
        iters: u32,
    },
    /// Fully re-execute every block's PoUW GEMM and check its output commitment.
    Verify {
        #[arg(long, default_value = "./data/chain.redb")]
        data_dir: PathBuf,
        /// Stop after this many blocks (default: whole chain).
        #[arg(long)]
        limit: Option<u64>,
    },
    /// Run a local PoUW devnet demonstrating Coinbase, JobEscrow, JobClaim, and FallbackGemm.
    Devnet {
        #[arg(long, default_value_t = 4)]
        blocks: u64,
    },
    /// Run a persistent full node with P2P gossip, JSON-RPC, LWMA retargeting, and optional mining.
    Run {
        #[arg(long, default_value = "./data/chain.redb")]
        data_dir: PathBuf,
        #[arg(long, default_value = "127.0.0.1:9333")]
        p2p: String,
        #[arg(long, default_value = "127.0.0.1:9332")]
        rpc: String,
        /// Read-only listener for the public explorer (usually proxied by nginx).
        #[arg(long, default_value = "127.0.0.1:9334")]
        public_rpc: Option<String>,
        #[arg(long, value_delimiter = ',')]
        peers: Vec<String>,
        /// Try to open the P2P port with UPnP (IGD) so peers can reach this node.
        #[arg(long, default_value_t = false)]
        upnp: bool,
        #[arg(long, default_value_t = false)]
        mine: bool,
        /// Ignored: difficulty always targets `TARGET_BLOCK_TIME_SECS` (60 s),
        /// which consensus fixes. Kept so existing command lines still parse.
        #[arg(long, default_value_t = TARGET_BLOCK_TIME_SECS, hide = true)]
        block_time: u64,
        /// Path to the miner's secret key file (default: next to the chain data).
        #[arg(long)]
        miner_key: Option<String>,
        /// Worker VRAM budget in MB; paid jobs declaring more are skipped.
        #[arg(long, default_value_t = utxo::DEFAULT_MIN_VRAM_MB)]
        vram_mb: u64,
        /// Chain identity. Testnet/devnet get a distinct genesis hash. Defaults
        /// to testnet until the mainnet genesis is frozen; every operator guide
        /// uses testnet, and a node refuses a data directory from another
        /// network, so a mismatch is loud.
        #[arg(long, value_enum, default_value = "testnet")]
        network: Network,
    },
    /// Run a Stratum-PRLT pool server that hands out work templates and tracks worker shares.
    Pool {
        #[arg(long, default_value = "./data/chain.redb")]
        data_dir: PathBuf,
        #[arg(long, default_value = "127.0.0.1:9333")]
        p2p: String,
        #[arg(long, default_value = "127.0.0.1:9332")]
        rpc: String,
        /// Read-only listener for the public explorer (usually proxied by nginx).
        #[arg(long, default_value = "127.0.0.1:9334")]
        public_rpc: Option<String>,
        #[arg(long, value_delimiter = ',')]
        peers: Vec<String>,
        /// Try to open the P2P port with UPnP (IGD) so peers can reach this node.
        #[arg(long, default_value_t = false)]
        upnp: bool,
        #[arg(long, default_value = "127.0.0.1:9340")]
        listen: String,
        /// Ignored: difficulty always targets `TARGET_BLOCK_TIME_SECS` (60 s),
        /// which consensus fixes. Kept so existing command lines still parse.
        #[arg(long, default_value_t = TARGET_BLOCK_TIME_SECS, hide = true)]
        block_time: u64,
        /// Path to the pool's secret key file (default: next to the chain data).
        #[arg(long)]
        pool_key: Option<String>,
        /// Chain identity. Testnet/devnet get a distinct genesis hash. Defaults
        /// to testnet until the mainnet genesis is frozen; every operator guide
        /// uses testnet, and a node refuses a data directory from another
        /// network, so a mismatch is loud.
        #[arg(long, value_enum, default_value = "testnet")]
        network: Network,
        /// Pool fee in basis points, shown on the explorer's Pool page. Display
        /// only: payouts use `pool-payout --pool-fee-bps`, so set the same value.
        #[arg(long)]
        pool_fee_bps: Option<u64>,
    },
    /// Mine shares against a running Stratum-PRLT pool.
    PoolMine {
        #[arg(long, default_value = "127.0.0.1:9340")]
        pool: String,
        #[arg(long, default_value = "./data/worker.key")]
        worker_key_file: PathBuf,
        /// Mining threads searching nonces in parallel (each gets its own GPU
        /// backend). Default 1: at POUW_MATRIX_DIM=64 the CPU hashing dominates,
        /// so extra threads mostly heat the CPU without raising the share rate
        /// much. Raise it deliberately if you have thermal headroom.
        #[arg(long, default_value_t = 1)]
        threads: usize,
    },
    /// Pay pool workers pro-rata from the pool address's spendable UTXOs.
    PoolPayout {
        #[arg(long, default_value = "127.0.0.1:9332")]
        rpc: String,
        #[arg(long, default_value = "./data/chain.redb")]
        data_dir: PathBuf,
        /// Path to the pool's secret key file (default: next to the chain data).
        #[arg(long)]
        pool_key: Option<String>,
        #[arg(long, default_value_t = 10_000)]
        fee: u64,
        #[arg(long, default_value_t = 1)]
        min_payout: u64,
        /// Opt-in pool fee in basis points (default 1%).
        #[arg(long, default_value_t = 100)]
        pool_fee_bps: u64,
        /// Operator address (hex) that receives the pool fee. Required when the
        /// fee is above 0; it must not be the pool address.
        #[arg(long)]
        fee_address: Option<String>,
    },
}

/// Load a key from `key_file` if given (it must exist), else from `key_path`,
/// creating that file on first use. Keys are never taken as hex arguments:
/// command lines are visible to other local users and kept in shell history.
fn load_or_create_key_at(key_path: &std::path::Path, key_file: Option<&str>) -> Result<SigningKey> {
    if let Some(file) = key_file {
        let path = std::path::Path::new(file);
        anyhow::ensure!(
            path.is_file(),
            "key file {file} not found. Secret keys are read from files only, never from the command line"
        );
        let content = std::fs::read_to_string(path)?;
        let bytes: [u8; 32] = hex::decode(content.trim())?
            .try_into()
            .map_err(|_| anyhow::anyhow!("{file}: expected a 32-byte ML-DSA seed in hex"))?;
        return Ok(SigningKey::from_seed(&bytes));
    }
    if key_path.exists() {
        let content = std::fs::read_to_string(key_path)?;
        let bytes: [u8; 32] = hex::decode(content.trim())?
            .try_into()
            .map_err(|_| anyhow::anyhow!("corrupt keyfile (expected a 32-byte ML-DSA seed)"))?;
        return Ok(SigningKey::from_seed(&bytes));
    }
    if let Some(parent) = key_path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let key = SigningKey::generate();
    // `to_seed_zeroizing` wipes the seed copy when this temporary is dropped;
    // `hex::encode` still allocates a temporary string, so wipe that too.
    let seed = key.to_seed_zeroizing();
    let mut hex_seed = hex::encode(seed.as_ref());
    write_secret_file(key_path, &hex_seed)?;
    use zeroize::Zeroize as _;
    hex_seed.zeroize();
    Ok(key)
}

/// Key file used by the `pool` node (distinct from the plain node key).
/// The default `--data-dir` of `run` and `pool`.
const DEFAULT_DATA_DIR: &str = "./data/chain.redb";

/// Open a node's chain database, creating it only when that is plainly meant.
///
/// A mistyped `--data-dir` used to create an empty chain silently, with a new
/// node or pool key beside it, so the node resynced from genesis and a pool
/// paid its blocks to a fresh address. A new database is now created only in
/// a directory that already exists (the default `./data` is still created),
/// and the creation is always announced.
fn open_node_store(data_dir: &std::path::Path) -> Result<ChainStore> {
    if !data_dir.exists() {
        let parent = data_dir
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(std::path::Path::new("."));
        anyhow::ensure!(
            parent.is_dir() || data_dir == std::path::Path::new(DEFAULT_DATA_DIR),
            "--data-dir {}: directory {} does not exist. Create it first if a new chain is intended",
            data_dir.display(),
            parent.display()
        );
        eprintln!(
            "No chain database at {}: creating a new one",
            data_dir.display()
        );
    }
    ChainStore::open(data_dir)
}

fn pool_key_path(data_dir: &std::path::Path) -> PathBuf {
    let mut p = data_dir.as_os_str().to_owned();
    p.push(".pool.key");
    PathBuf::from(p)
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// Write a secret key file readable only by its owner (0600 on Unix).
/// `create_new` refuses to overwrite an existing key.
fn write_secret_file(path: &std::path::Path, contents: &str) -> std::io::Result<()> {
    use std::io::Write;
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts.open(path)?.write_all(contents.as_bytes())
}

/// Say which chain this process serves. `--network` defaults to testnet until
/// the mainnet genesis is frozen, and a node refuses a data directory from
/// another network, so an operator can see the answer instead of inferring it.
fn announce_network(network: Network) {
    let genesis = state::genesis_block(network).header.block_hash();
    println!(
        "Network: {} | genesis {}",
        network.name(),
        hex::encode(genesis)
    );
    if matches!(network, Network::Mainnet) {
        eprintln!(
            "warning: the mainnet genesis is not frozen yet; the public testnet runs with --network testnet"
        );
    }
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let backend_choice: BackendChoice = cli.backend.into();
    let backend = ComputeBackend::new_selected(backend_choice)?;

    match cli.command {
        Commands::Bench { dim, iters } => {
            println!("Backend: {}", backend.description());
            println!("Backend detail: {}", backend.detail());
            let r = run_benchmark(&backend, dim, iters);
            println!(
                "INT8 GEMM ({}x{}, {} iters): {:.4}s | {:.3} GOPS | {:.0} PRLT H/s (1 H = 1 INT8 MAC) | Bit-exact CPU match: {}",
                r.dim,
                r.dim,
                r.iters,
                r.total_secs,
                r.gops,
                r.gops * 1e9,
                r.bit_exact_cpu_match
            );
            anyhow::ensure!(
                r.bit_exact_cpu_match,
                "GEMM output differs from the CPU reference"
            );
            match verify_mining_pipeline(&backend, 3) {
                Some(true) => println!(
                    "Mining pipeline (BLAKE3 XOF + GEMM + commitment + work hash): Bit-exact CPU match: true"
                ),
                Some(false) => {
                    anyhow::bail!("mining pipeline output differs from the CPU reference")
                }
                None if backend.is_cpu_fallback() => {
                    println!("Mining pipeline: skipped on CPU fallback")
                }
                None => anyhow::bail!(
                    "the selected GPU backend returned no mining pipeline result"
                ),
            }
        }
        Commands::Verify { data_dir, limit } => {
            let store = ChainStore::open_existing(&data_dir)?;
            let Some((tip_h, tip_hash, _)) = store.tip()? else {
                println!("Chain is empty: nothing to verify.");
                return Ok(());
            };
            let last = limit.unwrap_or(tip_h).min(tip_h);
            println!(
                "Fully verifying blocks 1..={last} (tip {tip_h} at {}) using {}",
                hex::encode(&tip_hash[..6]),
                backend.description()
            );
            let mut checked = 0u64;
            let mut prev: Option<(u64, utxo::Hash)> = None;
            for h in 1..=last {
                // A gap is a failure, not a skip: `verify` is a release gate, so a
                // missing block must not be reported as verified.
                let block = store
                    .get_block(h)?
                    .ok_or_else(|| anyhow::anyhow!("block #{h} is missing from the chain store"))?;
                anyhow::ensure!(
                    block.header.height == h,
                    "block #{h} carries height {}",
                    block.header.height
                );
                if let Some((prev_height, prev_hash)) = prev {
                    anyhow::ensure!(
                        block.header.prev_hash == prev_hash,
                        "block #{} does not link to #{prev_height}",
                        h
                    );
                }
                pouw_miner::verify_pouw_full(&backend, &block.header)
                    .map_err(|e| anyhow::anyhow!("block #{h}: {e}"))?;
                prev = Some((h, block.header.block_hash()));
                checked += 1;
            }
            println!(
                "OK: {checked} block certificates fully re-executed and matched their commitments."
            );
        }
        Commands::Devnet { blocks } => {
            run_devnet(&backend, blocks)?;
        }
        Commands::Run {
            data_dir,
            p2p,
            rpc,
            public_rpc,
            peers,
            upnp,
            mine,
            block_time,
            miner_key,
            vram_mb,
            network,
        } => {
            let store = open_node_store(&data_dir)?;
            let blobs = BlobStore::open(data_dir.with_extension("blobs"))?;
            let node_key =
                load_or_create_key_at(&data_dir.with_extension("key"), miner_key.as_deref())?;
            let miner_addr = node_key.address();
            let state = NodeState::new(store, blobs, block_time);
            state.set_miner_vram_mb(vram_mb);
            state.ensure_genesis_for(network, miner_addr)?;
            state.ensure_production_flags()?;
            announce_network(network);

            let rt = tokio::runtime::Runtime::new()?;
            rt.block_on(async {
                state.keep_mempool_on_disk(data_dir.with_extension("mempool.json"));
                // Optional UPnP mapping, started once the listener is bound.
                let upnp_bind = if upnp {
                    upnp::parse_bind_addr(&p2p)
                } else {
                    None
                };
                p2p::start_p2p(p2p, peers, Arc::clone(&state)).await?;
                let upnp_task = upnp_bind.map(upnp::MappingTask::start);
                rpc::start_rpc(rpc, Arc::clone(&state)).await?;
                if let Some(addr) = public_rpc {
                    rpc::start_public_rpc(addr, Arc::clone(&state)).await?;
                }

                let backend = Arc::new(backend);
                // The watcher judges fraud with the CPU reference, so it does not
                // need the mining backend: its verdict must be the one consensus
                // will reach.
                watcher::start_challenge_watcher(Arc::clone(&state), node_key.clone());

                println!(
                    "Node running | Backend: {} | Miner addr: {}",
                    backend.description(),
                    hex::encode(miner_addr)
                );

                if mine {
                    let st = Arc::clone(&state);
                    tokio::task::spawn_blocking(move || loop {
                        let Ok(Some((tip_h, tip_hash, _))) = st.store.tip() else {
                            // No tip yet or a transient store error: don't busy-spin.
                            std::thread::sleep(std::time::Duration::from_millis(500));
                            continue;
                        };
                        let height = tip_h + 1;
                        let target = st.next_difficulty_target().unwrap_or([0x1f; 32]);
                        let recent = st
                            .store
                            .recent_headers(MEDIAN_TIME_PAST_WINDOW)
                            .unwrap_or_default();
                        let mtp = median_time_past(&recent).unwrap_or(0);
                        let timestamp = now_secs().max(mtp.saturating_add(1));

                        // Include only mempool txs that are still valid against the tip,
                        // and claim their fees in the coinbase.
                        let Ok(mut utxos) = st.store.load_utxo_set() else {
                            std::thread::sleep(std::time::Duration::from_millis(200));
                            continue;
                        };
                        // Respect every consensus block limit, keeping one job slot
                        // and room for this miner's own claim.
                        let (mut included, mut fees) = st.select_template_txs(
                            &mut utxos,
                            height,
                            1,
                            state::TEMPLATE_RESERVED_BYTES + state::TEMPLATE_CLAIM_RESERVED_BYTES,
                        );

                        let mut mode = PouwMode::FallbackGemm;
                        if let Some((claim, claim_fee, paid)) =
                            st.build_job_claim(&mut utxos, height, &node_key)
                        {
                            fees = fees.saturating_add(claim_fee);
                            mode = paid;
                            included.push(claim);
                        }

                        let mut txs = vec![Transaction {
                            kind: TxKind::Coinbase { height },
                            inputs: vec![],
                            outputs: vec![TxOutput {
                                amount: block_reward(height).saturating_add(fees),
                                lock: OutputLock::BlockReward {
                                    miner_pubkey_hash: miner_addr,
                                    unlock_height: height + CHALLENGE_WINDOW,
                                    block_height: height,
                                },
                            }],
                        }];
                        txs.extend(included);

                        let merkle_root = compute_merkle_root(&txs);
                        let header = mine_header(
                            &backend,
                            MineParams {
                                height,
                                prev_hash: tip_hash,
                                merkle_root,
                                timestamp,
                                difficulty_target: target,
                                mode: mode.clone(),
                                matrix_dim: POUW_MATRIX_DIM,
                                accept_target: None,
                                nonce_start: 0,
                            },
                        );
                        let block = Block { header, txs };
                        if let Err(e) = st.store.commit_block(&block) {
                            // Another miner may have won this height: back off
                            // briefly instead of spinning on the same tip.
                            eprintln!("Block #{height} commit skipped: {e}");
                            std::thread::sleep(std::time::Duration::from_millis(250));
                        } else {
                            let h = block.header.block_hash();
                            st.on_block_committed(&block);
                            println!(
                                "Mined Block #{height} | hash={}.. | nonce={} | mode={:?}",
                                hex::encode(&h[..6]),
                                block.header.nonce,
                                mode
                            );
                            let _ = st.gossip_tx.send(P2pMessage::NewBlock(Box::new(block)));
                        }
                    });
                }

                tokio::signal::ctrl_c().await?;
                if let Some(upnp_task) = upnp_task {
                    upnp_task.stop().await;
                }
                Ok::<(), anyhow::Error>(())
            })?;
        }
        Commands::Pool {
            data_dir,
            p2p,
            rpc,
            public_rpc,
            peers,
            upnp,
            listen,
            block_time,
            pool_key,
            network,
            pool_fee_bps,
        } => {
            if let Some(bps) = pool_fee_bps {
                anyhow::ensure!(bps <= 10_000, "pool fee must be at most 100% (10000 bps)");
            }
            let store = open_node_store(&data_dir)?;
            let blobs = BlobStore::open(data_dir.with_extension("blobs"))?;
            let key = load_or_create_key_at(&pool_key_path(&data_dir), pool_key.as_deref())?;
            let pool_addr = key.address();
            let state = NodeState::new(store, blobs, block_time);
            state.ensure_genesis_for(network, pool_addr)?;
            state.ensure_production_flags()?;
            announce_network(network);

            println!("Pool payout addr: {}", hex::encode(pool_addr));
            let shares_path = data_dir.with_extension("pool.shares.json");
            let rt = tokio::runtime::Runtime::new()?;
            rt.block_on(async {
                state.keep_mempool_on_disk(data_dir.with_extension("mempool.json"));
                // Optional UPnP mapping, started once the listener is bound.
                let upnp_bind = if upnp {
                    upnp::parse_bind_addr(&p2p)
                } else {
                    None
                };
                p2p::start_p2p(p2p, peers, Arc::clone(&state)).await?;
                let upnp_task = upnp_bind.map(upnp::MappingTask::start);
                rpc::start_rpc(rpc, Arc::clone(&state)).await?;
                if let Some(addr) = public_rpc {
                    rpc::start_public_rpc(addr, Arc::clone(&state)).await?;
                }
                pool::start_pool_server(listen, Arc::clone(&state), key, shares_path, pool_fee_bps)
                    .await?;
                tokio::signal::ctrl_c().await?;
                if let Some(upnp_task) = upnp_task {
                    upnp_task.stop().await;
                }
                Ok::<(), anyhow::Error>(())
            })?;
        }
        Commands::PoolMine {
            pool,
            worker_key_file,
            threads,
        } => {
            let worker_key = load_or_create_key_at(&worker_key_file, None)?;
            let worker_addr = worker_key.address();
            println!("Pool worker addr: {}", hex::encode(worker_addr));
            let rt = tokio::runtime::Runtime::new()?;
            rt.block_on(async move {
                let backend = Arc::new(backend);
                // Reconnect with backoff: a pool restart or network blip must not
                // end the miner. Ctrl-C stops the process.
                loop {
                    match pool::run_pool_miner(
                        pool.clone(),
                        hex::encode(worker_addr),
                        Arc::clone(&backend),
                        threads,
                        backend_choice,
                    )
                    .await
                    {
                        // Reconnecting would keep the CPU path for the rest of
                        // the process; exit so a supervisor restarts on the GPU.
                        _ if pouw_miner::gpu_failed() => {
                            anyhow::bail!("the GPU mining path failed; restart the miner")
                        }
                        Ok(()) => eprintln!("pool connection closed; reconnecting in 5s"),
                        Err(e) => eprintln!("pool miner error: {e}; reconnecting in 5s"),
                    }
                    tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                }
                // Only the bail above leaves the loop; this gives the block its type.
                #[allow(unreachable_code)]
                Ok::<(), anyhow::Error>(())
            })?;
        }
        Commands::PoolPayout {
            rpc,
            data_dir,
            pool_key,
            fee,
            min_payout,
            pool_fee_bps,
            fee_address,
        } => {
            let fee_address = fee_address
                .map(|hex_addr| -> Result<utxo::Hash> {
                    hex::decode(&hex_addr)?
                        .try_into()
                        .map_err(|_| anyhow::anyhow!("--fee-address must be 32 bytes hex"))
                })
                .transpose()?;
            let key_path = pool_key_path(&data_dir);
            anyhow::ensure!(
                pool_key.is_some() || key_path.exists(),
                "pool key not found at {} (run `pool` first or pass --pool-key)",
                key_path.display()
            );
            let key = load_or_create_key_at(&key_path, pool_key.as_deref())?;
            let shares_path = data_dir.with_extension("pool.shares.json");
            pool::run_pool_payout(
                &rpc,
                &key,
                &shares_path,
                fee,
                min_payout,
                pool_fee_bps,
                fee_address,
            )?;
        }
    }

    Ok(())
}

/// Mine `blocks` in-memory blocks that show a coinbase, a paid job (escrow in
/// block 2, claim in block 3) and fallback GEMM blocks. Returns the blocks and the
/// final UTXO set.
fn run_devnet(backend: &ComputeBackend, blocks: u64) -> Result<(Vec<Block>, UtxoSet)> {
    println!("=== Starting Local PoUW Devnet ===");
    println!("Compute Backend: {}", backend.description());

    let miner_key = SigningKey::generate();
    let buyer_key = SigningKey::generate();
    let miner_addr = miner_key.address();
    let buyer_addr = buyer_key.address();

    // Devnet follows the same LWMA retarget rule as a real node.
    let mut headers: Vec<consensus::BlockHeader> = Vec::new();

    // Devnet is a self-contained demo, but the signing digest must still
    // commit to a real chain id rather than the all-zero placeholder.
    let mut utxos = UtxoSet::for_chain(
        crate::state::genesis_block(Network::Devnet)
            .header
            .block_hash(),
    );
    // The job the buyer pays for and the miner executes.
    let job = utxo::ComputeJobPayload {
        dim: 2,
        layers: 2,
        weights_a: vec![64, -32, 16, 96],
        input_b: vec![100, 50, -25, 75],
    };
    let mut prev_hash = [0u8; 32];
    let mut mined = Vec::new();
    let mut buyer_utxo: Option<OutPoint> = None;
    let mut escrow_utxo: Option<(OutPoint, [u8; 32])> = None;

    for height in 1..=blocks {
        let reward = block_reward(height);
        let mut txs = Vec::new();
        let mut mode = PouwMode::FallbackGemm;

        if height == 1 {
            // Split block 1 coinbase to fund buyer & miner for the demo
            let cb = Transaction {
                kind: TxKind::Coinbase { height },
                inputs: vec![],
                outputs: vec![
                    TxOutput {
                        amount: reward / 2,
                        lock: OutputLock::PqcHash(miner_addr),
                    },
                    TxOutput {
                        amount: reward - reward / 2,
                        lock: OutputLock::PqcHash(buyer_addr),
                    },
                ],
            };
            buyer_utxo = Some(OutPoint {
                txid: cb.txid(),
                vout: 1,
            });
            txs.push(cb);
        } else if height == 2 {
            let cb = Transaction {
                kind: TxKind::Coinbase { height },
                inputs: vec![],
                outputs: vec![TxOutput {
                    amount: reward,
                    lock: OutputLock::PqcHash(miner_addr),
                }],
            };
            txs.push(cb);

            if let Some(prev_out) = buyer_utxo.take() {
                let available = utxos.entries[&prev_out].amount;
                let job_fee = (available / 2).max(1);
                let mut escrow_tx = Transaction {
                    kind: TxKind::JobEscrow,
                    inputs: vec![TxInput {
                        prev_out,
                        sig_type: utxo::SigType::MlDsa44,
                        pubkey: Vec::new(),
                        signature: vec![],
                    }],
                    outputs: vec![
                        TxOutput {
                            amount: job_fee,
                            lock: OutputLock::JobEscrow {
                                model_hash: job.model_hash(),
                                input_hash: job.input_hash(),
                                work_units: consensus::job_macs(&job),
                                expiry_height: height + 50,
                                buyer_pubkey_hash: buyer_addr,
                                min_vram_mb: DEFAULT_MIN_VRAM_MB,
                            },
                        },
                        TxOutput {
                            amount: available.saturating_sub(job_fee + 1000),
                            lock: OutputLock::PqcHash(buyer_addr),
                        },
                    ],
                };
                let spent = utxos
                    .spent_outputs(&escrow_tx)
                    .map_err(|e| anyhow::anyhow!("devnet escrow missing input: {e}"))?;
                escrow_tx.sign_all(&buyer_key, &spent, &utxos.chain_id);
                escrow_utxo = Some((
                    OutPoint {
                        txid: escrow_tx.txid(),
                        vout: 0,
                    },
                    escrow_tx.txid(),
                ));
                txs.push(escrow_tx);
            }
        } else {
            let cb = Transaction {
                kind: TxKind::Coinbase { height },
                inputs: vec![],
                outputs: vec![TxOutput {
                    amount: reward,
                    lock: OutputLock::PqcHash(miner_addr),
                }],
            };
            txs.push(cb);

            if let Some((prev_out, job_txid)) = escrow_utxo.take() {
                let amount = utxos.entries[&prev_out].amount;
                let run = consensus::execute_compute_job_cpu(&job)?;
                let out_hash = run.output_hash;
                let mut claim_tx = Transaction {
                    kind: TxKind::JobClaim {
                        output_hash: out_hash,
                        layer_roots: run.layer_roots,
                        payload: job.clone(),
                    },
                    inputs: vec![TxInput {
                        prev_out,
                        sig_type: utxo::SigType::MlDsa44,
                        pubkey: Vec::new(),
                        signature: vec![],
                    }],
                    outputs: vec![TxOutput {
                        amount: amount.saturating_sub(amount.saturating_mul(500) / 10_000),
                        lock: OutputLock::ChallengeLocked {
                            miner_pubkey_hash: miner_addr,
                            unlock_height: height + CHALLENGE_WINDOW,
                            job_txid,
                            claimed_output_hash: out_hash,
                        },
                    }],
                };
                let spent = utxos
                    .spent_outputs(&claim_tx)
                    .map_err(|e| anyhow::anyhow!("devnet claim missing input: {e}"))?;
                claim_tx.sign_all(&miner_key, &spent, &utxos.chain_id);
                mode = PouwMode::PaidJob {
                    job_txid,
                    output_hash: out_hash,
                };
                txs.push(claim_tx);
            }
        }

        let merkle_root = compute_merkle_root(&txs);
        let target = retarget_difficulty_target(&headers, TARGET_BLOCK_TIME_SECS);
        let header = mine_header(
            backend,
            MineParams {
                height,
                prev_hash,
                merkle_root,
                timestamp: now_secs(),
                difficulty_target: target,
                mode: mode.clone(),
                matrix_dim: POUW_MATRIX_DIM,
                accept_target: None,
                nonce_start: 0,
            },
        );
        let block = Block { header, txs };

        // Full node verification
        verify_pouw_certificate(&block.header)?;
        let mut total_fees = 0u64;
        for (idx, tx) in block.txs.iter().enumerate() {
            let max_cb = if idx == 0 { reward + total_fees } else { 0 };
            total_fees += utxos.apply_tx(tx, height, max_cb)?;
        }

        prev_hash = block.header.block_hash();
        headers.push(block.header.clone());
        println!(
            "Block #{height} | hash={}.. | nonce={} | txs={} | mode={:?}",
            hex::encode(&prev_hash[..6]),
            block.header.nonce,
            block.txs.len(),
            mode
        );
        mined.push(block);
    }

    println!(
        "Devnet complete! Miner balance: {} | Buyer balance: {}",
        utxos.balance_of(&miner_addr),
        utxos.balance_of(&buyer_addr)
    );
    Ok((mined, utxos))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_devnet_pays_the_miner_for_the_escrowed_job() {
        let (blocks, utxos) = run_devnet(&ComputeBackend::CpuFallback, 6).unwrap();
        assert_eq!(blocks.len(), 6);

        let escrow = &blocks[1].txs[1];
        let escrowed = escrow.outputs[0].amount;
        let claim = &blocks[2].txs[1];
        assert_eq!(claim.inputs[0].prev_out.txid, escrow.txid());

        // The claim commits to a real execution of the job it carries.
        let TxKind::JobClaim {
            output_hash,
            layer_roots,
            payload,
        } = &claim.kind
        else {
            panic!("block 3 must claim the job");
        };
        let execution = consensus::execute_compute_job_cpu(payload).unwrap();
        assert_eq!(*output_hash, execution.output_hash);
        assert_eq!(*layer_roots, execution.layer_roots);
        assert_eq!(
            blocks[2].header.pouw_cert.mode,
            PouwMode::PaidJob {
                job_txid: escrow.txid(),
                output_hash: *output_hash,
            }
        );

        let owner = |vout: usize| match blocks[0].txs[0].outputs[vout].lock {
            OutputLock::PqcHash(addr) => addr,
            _ => panic!("block 1 must fund PQC addresses"),
        };
        // The buyer keeps the change; the miner earns the rewards and the job
        // payment less the 5% burn.
        let buyer_funds = block_reward(1) - block_reward(1) / 2;
        assert_eq!(utxos.balance_of(&owner(1)), buyer_funds - escrowed - 1000);
        let rewards: u64 = (1..=6).map(block_reward).sum();
        assert_eq!(
            utxos.balance_of(&owner(0)),
            rewards - buyer_funds + escrowed - escrowed * 500 / 10_000
        );
    }
}
