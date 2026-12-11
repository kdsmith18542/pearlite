use anyhow::{ensure, Result};
use clap::{Parser, Subcommand};
use consensus::generate_matrices;
use pouw_miner::ComputeJobPayload;
use serde::Deserialize;
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use utxo::{
    OutPoint, OutputLock, SigType, SigningKey, Transaction, TxInput, TxKind, TxOutput,
    DEFAULT_MIN_VRAM_MB,
};

#[derive(Parser)]
#[command(name = "wallet", about = "Pearlite (PRLT) CLI Wallet")]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Generate a new ML-DSA-44 keypair and address.
    Keygen {
        #[arg(long)]
        out: Option<PathBuf>,
    },
    /// Query balance for a 32-byte hex address via JSON-RPC.
    Balance {
        #[arg(long, default_value = "127.0.0.1:9332")]
        rpc: String,
        #[arg(long)]
        address: String,
    },
    /// Send PRLT to a recipient address.
    Send {
        #[arg(long, default_value = "127.0.0.1:9332")]
        rpc: String,
        /// Path to the secret key file (from `keygen`).
        #[arg(long)]
        key: String,
        #[arg(long)]
        to: String,
        #[arg(long)]
        amount: u64,
        #[arg(long, default_value_t = 10_000)]
        fee: u64,
    },
    /// Submit a deterministic INT8 AI compute job + JobEscrow transaction.
    SubmitJob {
        #[arg(long, default_value = "127.0.0.1:9332")]
        rpc: String,
        /// Path to the secret key file (from `keygen`).
        #[arg(long)]
        key: String,
        #[arg(long)]
        amount: u64,
        #[arg(long, default_value_t = 32)]
        dim: u32,
        #[arg(long, default_value_t = 2)]
        layers: u32,
        #[arg(long, default_value_t = 10_000)]
        fee: u64,
        /// Minimum worker VRAM the job requires (MB).
        #[arg(long, default_value_t = DEFAULT_MIN_VRAM_MB)]
        min_vram_mb: u64,
    },
    /// List open JobEscrow tasks on the node.
    Jobs {
        #[arg(long, default_value = "127.0.0.1:9332")]
        rpc: String,
    },
    /// Reclaim an expired JobEscrow UTXO.
    RefundJob {
        #[arg(long, default_value = "127.0.0.1:9332")]
        rpc: String,
        /// Path to the secret key file (from `keygen`).
        #[arg(long)]
        key: String,
        #[arg(long)]
        txid: String,
        #[arg(long, default_value_t = 0)]
        vout: u32,
        /// Optional check: the escrow amount you expect to refund.
        #[arg(long)]
        amount: Option<u64>,
        #[arg(long, default_value_t = 10_000)]
        fee: u64,
    },
}

#[derive(Deserialize)]
struct UtxoEntry {
    outpoint: OutPoint,
    output: TxOutput,
}

fn rpc_call(addr: &str, method: &str, params: Value) -> Result<Value> {
    let body = serde_json::to_string(&json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": method,
        "params": params,
    }))?;
    let req = format!(
        "POST / HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let mut stream = TcpStream::connect(addr)?;
    stream.write_all(req.as_bytes())?;
    let mut resp_str = String::new();
    stream.read_to_string(&mut resp_str)?;
    let resp_body = resp_str
        .split("\r\n\r\n")
        .nth(1)
        .ok_or_else(|| anyhow::anyhow!("malformed HTTP response"))?;
    let v: Value = serde_json::from_str(resp_body)?;
    if let Some(err) = v.get("error").filter(|e| !e.is_null()) {
        anyhow::bail!("RPC error: {err}");
    }
    Ok(v.get("result").cloned().unwrap_or(Value::Null))
}

/// Read a secret key file. Hex keys are not accepted as arguments, because
/// command lines are visible to other local users and kept in shell history.
fn load_key(path: &str) -> Result<SigningKey> {
    ensure!(
        std::path::Path::new(path).is_file(),
        "key file {path} not found. Pass the path to a key file from `wallet keygen`; secret keys are not accepted on the command line"
    );
    let hex_str = std::fs::read_to_string(path)?.trim().to_string();
    let bytes: [u8; 32] = hex::decode(hex_str)?
        .try_into()
        .map_err(|_| anyhow::anyhow!("secret key must be a 32-byte ML-DSA seed"))?;
    Ok(SigningKey::from_seed(&bytes))
}

fn select_utxos(
    rpc: &str,
    addr_hex: &str,
    needed: u64,
    current_height: u64,
) -> Result<(Vec<TxInput>, Vec<TxOutput>, u64)> {
    let raw = rpc_call(rpc, "getutxos", json!([addr_hex]))?;
    let entries: Vec<UtxoEntry> = serde_json::from_value(raw)?;
    let mut inputs = Vec::new();
    let mut spent = Vec::new();
    let mut total = 0u64;

    for e in entries {
        let spendable = match e.output.lock {
            // Ed25519 (PubKeyHash) outputs cannot be spent since the sunset.
            OutputLock::PqcHash(_) => true,
            OutputLock::ChallengeLocked { unlock_height, .. } => current_height >= unlock_height,
            OutputLock::BlockReward { unlock_height, .. } => current_height >= unlock_height,
            _ => false,
        };
        if !spendable {
            continue;
        }
        inputs.push(TxInput {
            prev_out: e.outpoint,
            sig_type: SigType::MlDsa44,
            pubkey: Vec::new(),
            signature: vec![],
        });
        total = total.saturating_add(e.output.amount);
        spent.push(e.output);
        if total >= needed {
            break;
        }
    }
    ensure!(
        total >= needed,
        "insufficient spendable balance: have {total}, need {needed}"
    );
    Ok((inputs, spent, total))
}

/// The chain id (genesis hash) the node follows. Signatures commit to it, so
/// a transaction signed here is valid only on that network.
fn chain_id(rpc: &str) -> Result<utxo::Hash> {
    let stats = rpc_call(rpc, "getchainstats", json!([]))?;
    let id = stats
        .get("chain_id")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow::anyhow!("node did not report chain_id; it needs upgrading"))?;
    hex::decode(id)
        .ok()
        .and_then(|b| <[u8; 32]>::try_from(b).ok())
        .ok_or_else(|| anyhow::anyhow!("node reported a malformed chain_id"))
}

/// Node relay limit for one transaction (`node::state::MAX_TX_BYTES`).
const MAX_TX_BYTES: u64 = 100_000;

/// Fund `outputs` from the key's spendable outputs, add change, and sign. The
/// fee starts at `min_fee` and is raised until it covers the node's relay floor
/// for the signed size: each ML-DSA-44 input adds about 3.8 KB, so a fixed fee
/// is rejected as soon as a few inputs are needed.
fn build_funded_tx(
    rpc: &str,
    sk: &SigningKey,
    kind: TxKind,
    outputs: Vec<TxOutput>,
    min_fee: u64,
    height: u64,
) -> Result<Transaction> {
    let my_addr = sk.address();
    let my_hex = hex::encode(my_addr);
    let pay = outputs
        .iter()
        .try_fold(0u64, |acc, o| acc.checked_add(o.amount))
        .ok_or_else(|| anyhow::anyhow!("output amounts overflow"))?;
    let chain = chain_id(rpc)?;
    let mut fee = min_fee;
    for _ in 0..4 {
        let needed = pay
            .checked_add(fee)
            .ok_or_else(|| anyhow::anyhow!("amount plus fee overflows"))?;
        // The signature commits to these outputs, so if the node misreports an
        // amount the transaction is invalid rather than overpaying the fee.
        let (inputs, spent, total_in) = select_utxos(rpc, &my_hex, needed, height)?;
        let mut outs = outputs.clone();
        if total_in > needed {
            outs.push(TxOutput {
                amount: total_in - needed,
                lock: OutputLock::PqcHash(my_addr),
            });
        }
        let mut tx = Transaction {
            kind: kind.clone(),
            inputs,
            outputs: outs,
        };
        tx.sign_all(sk, &spent, &chain);
        let size = tx.canonical_size() as u64;
        ensure!(
            size <= MAX_TX_BYTES,
            "transaction would be {size} bytes (over {MAX_TX_BYTES}); send a smaller amount or consolidate first"
        );
        let floor = size.saturating_mul(consensus::MIN_RELAY_FEE_PER_BYTE);
        if fee >= floor {
            return Ok(tx);
        }
        fee = floor;
    }
    anyhow::bail!("could not settle the transaction fee")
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

fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Commands::Keygen { out } => {
            let key = SigningKey::generate();
            let pk = key.public_key();
            let addr = key.address();
            let sk_hex = hex::encode(key.to_seed());
            if let Some(path) = out {
                write_secret_file(&path, &sk_hex)?;
                println!("Saved secret key to {}", path.display());
            } else {
                eprintln!("WARNING: printing secret key to stdout; prefer `--out <file>` (0600) to avoid shell history exposure");
                println!("Secret Key: {sk_hex}");
            }
            println!("Public Key: {}", hex::encode(pk));
            println!("Address:    {}", hex::encode(addr));
        }
        Commands::Balance { rpc, address } => {
            let res = rpc_call(&rpc, "getbalance", json!([address]))?;
            println!("{}", serde_json::to_string_pretty(&res)?);
        }
        Commands::Send {
            rpc,
            key,
            to,
            amount,
            fee,
        } => {
            let sk = load_key(&key)?;
            let to_bytes: [u8; 32] = hex::decode(to)?
                .try_into()
                .map_err(|_| anyhow::anyhow!("recipient address must be 32 bytes hex"))?;
            let info = rpc_call(&rpc, "getinfo", json!([]))?;
            let height = info["height"].as_u64().unwrap_or(0) + 1;

            let outputs = vec![TxOutput {
                amount,
                lock: OutputLock::PqcHash(to_bytes),
            }];
            let tx = build_funded_tx(&rpc, &sk, TxKind::Transfer, outputs, fee, height)?;
            let res = rpc_call(&rpc, "sendrawtx", json!([tx]))?;
            println!("{}", serde_json::to_string_pretty(&res)?);
        }
        Commands::SubmitJob {
            rpc,
            key,
            amount,
            dim,
            layers,
            fee,
            min_vram_mb,
        } => {
            let sk = load_key(&key)?;
            let my_addr = sk.address();
            let info = rpc_call(&rpc, "getinfo", json!([]))?;
            let height = info["height"].as_u64().unwrap_or(0) + 1;

            let seed: [u8; 32] = rand::random();
            let (a, b) = generate_matrices(&seed, dim);
            let payload = ComputeJobPayload {
                dim,
                layers,
                weights_a: a,
                input_b: b,
            };
            let model_hash = payload.model_hash();
            let input_hash = payload.input_hash();

            let outputs = vec![TxOutput {
                amount,
                lock: OutputLock::JobEscrow {
                    model_hash,
                    input_hash,
                    work_units: 2 * (dim as u64).pow(3) * (layers as u64),
                    expiry_height: height + 100,
                    buyer_pubkey_hash: my_addr,
                    min_vram_mb,
                },
            }];
            let tx = build_funded_tx(&rpc, &sk, TxKind::JobEscrow, outputs, fee, height)?;
            // Escrow first: nodes only relay a payload once an escrow pays for it.
            let res = rpc_call(&rpc, "sendrawtx", json!([tx]))?;
            let _ = rpc_call(&rpc, "submitjobpayload", json!([payload]))?;
            println!("{}", serde_json::to_string_pretty(&res)?);
        }
        Commands::Jobs { rpc } => {
            let res = rpc_call(&rpc, "getjobs", json!([]))?;
            println!("{}", serde_json::to_string_pretty(&res)?);
        }
        Commands::RefundJob {
            rpc,
            key,
            txid,
            vout,
            amount,
            fee,
        } => {
            let sk = load_key(&key)?;
            let my_addr = sk.address();
            let txid_bytes: [u8; 32] = hex::decode(txid)?
                .try_into()
                .map_err(|_| anyhow::anyhow!("txid must be 32 bytes hex"))?;
            // The signature commits to the escrow output being refunded, so it is
            // read from the escrow transaction rather than typed in.
            let found = rpc_call(&rpc, "gettransaction", json!([hex::encode(txid_bytes)]))?;
            let escrow_tx: Transaction = serde_json::from_value(found["tx"].clone())?;
            let escrow = escrow_tx
                .outputs
                .get(vout as usize)
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("escrow transaction has no output {vout}"))?;
            ensure!(
                matches!(escrow.lock, OutputLock::JobEscrow { buyer_pubkey_hash, .. } if buyer_pubkey_hash == my_addr),
                "output {vout} is not a job escrow paid by this key"
            );
            if let Some(expected) = amount {
                ensure!(
                    expected == escrow.amount,
                    "escrow holds {} nacre, not {expected}",
                    escrow.amount
                );
            }
            let amount = escrow.amount;
            let spent = [escrow];
            let chain = chain_id(&rpc)?;
            let build = |fee: u64| -> Result<Transaction> {
                ensure!(amount > fee, "amount must exceed fee {fee}");
                let mut tx = Transaction {
                    kind: TxKind::JobRefund,
                    inputs: vec![TxInput {
                        prev_out: OutPoint {
                            txid: txid_bytes,
                            vout,
                        },
                        sig_type: SigType::MlDsa44,
                        pubkey: Vec::new(),
                        signature: vec![],
                    }],
                    outputs: vec![TxOutput {
                        amount: amount - fee,
                        lock: OutputLock::PqcHash(my_addr),
                    }],
                };
                tx.sign_all(&sk, &spent, &chain);
                Ok(tx)
            };
            let mut tx = build(fee)?;
            let floor =
                (tx.canonical_size() as u64).saturating_mul(consensus::MIN_RELAY_FEE_PER_BYTE);
            if fee < floor {
                tx = build(floor)?;
            }
            let res = rpc_call(&rpc, "sendrawtx", json!([tx]))?;
            println!("{}", serde_json::to_string_pretty(&res)?);
        }
    }
    Ok(())
}
