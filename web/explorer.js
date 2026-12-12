'use strict';

/* Pearlite explorer.
   One page, a hash router, and the node's read-only JSON-RPC. Every view is
   reachable as a real link so it can be shared, bookmarked and opened in a new
   tab: #/block/<height>, #/tx/<txid>, #/address/<addr>, #/pool, #/worker/<addr>,
   #/blocks/<top>. */

/* ------------------------------------------------------------- utilities -- */

const DEC = { value: 6 };
const el = (id) => document.getElementById(id);
const view = () => document.getElementById('view');
const BLOCKS_PER_PAGE = 20;
const HISTORY_PAGE = 50;
// A mining address can hold hundreds of outputs; rendering all of them makes the
// page megabytes. Show a bounded slice and point at the total.
const UTXO_DISPLAY_MAX = 200;

const esc = (s) => String(s).replace(/[&<>"']/g, (c) => ({
  '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;',
}[c]));

// Hashes cross JSON as arrays of bytes; hex is how they are shown.
const hx = (bytes) => (Array.isArray(bytes)
  ? bytes.map((v) => (v & 0xff).toString(16).padStart(2, '0')).join('')
  : typeof bytes === 'string' ? bytes : '');

const short = (h, head = 10, tail = 6) => (!h ? '' : (h.length <= head + tail + 1 ? h : `${h.slice(0, head)}\u2026${h.slice(-tail)}`));
const fmt = (n) => Number(n).toLocaleString('en-US');
const prlt = (nacre) => (Number(nacre) / 10 ** DEC.value).toLocaleString('en-US', { maximumFractionDigits: DEC.value });
const SI = ['', 'k', 'M', 'G', 'T', 'P', 'E'];

function rateHs(h) {
  let n = Number(h);
  let i = 0;
  while (n >= 1000 && i < SI.length - 1) { n /= 1000; i++; }
  return `${n >= 100 ? n.toFixed(0) : n.toFixed(1)} ${SI[i]}H/s`;
}

function pct(part, whole) {
  if (!whole) return '0%';
  return `${((100 * Number(part)) / Number(whole)).toFixed(2).replace(/\.?0+$/, '')}%`;
}

function ageText(unix) {
  const secs = Math.max(0, Math.floor(Date.now() / 1000) - Number(unix));
  if (secs < 60) return `${secs}s ago`;
  if (secs < 3600) return `${Math.floor(secs / 60)}m ago`;
  if (secs < 86400) return `${Math.floor(secs / 3600)}h ago`;
  return `${Math.floor(secs / 86400)}d ago`;
}

function utcText(unix) {
  return `${new Date(Number(unix) * 1000).toISOString().replace('T', ' ').slice(0, 19)} UTC`;
}

const timeTag = (unix) => `<time datetime="${new Date(Number(unix) * 1000).toISOString()}" title="${utcText(unix)}" class="nowrap">${ageText(unix)}</time>`;

const copyBtn = (text, label = 'copy') => `<button type="button" class="copy" data-copy-text="${esc(text)}" aria-label="Copy ${esc(label)}">copy</button>`;

function status(text) {
  const node = el('status');
  if (node) node.textContent = text;
}

function busy(text) {
  const node = el('status');
  if (node) node.innerHTML = `<span class="spinner" aria-hidden="true"></span>${esc(text)}`;
}

/* ------------------------------------------------------------------ RPC -- */

const RPC_URL = 'rpc';

async function rpc(method, params = []) {
  const ctl = new AbortController();
  const timer = setTimeout(() => ctl.abort(), 15000);
  try {
    const res = await fetch(RPC_URL, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ jsonrpc: '2.0', id: 1, method, params }),
      signal: ctl.signal,
    });
    if (!res.ok) throw new Error(`the node returned HTTP ${res.status}`);
    const body = await res.json();
    if (body.error) throw new Error(body.error.message || 'the node reported an error');
    return body.result;
  } catch (e) {
    if (e.name === 'AbortError') throw new Error('the node did not answer within 15 seconds');
    throw e;
  } finally {
    clearTimeout(timer);
  }
}

/* ------------------------------------------------- chain figures + badge -- */

let CHAIN = null;
let CHAIN_AT = 0;

async function chainStats(force = false) {
  if (!force && CHAIN && Date.now() - CHAIN_AT < 8000) return CHAIN;
  CHAIN = await rpc('getchainstats');
  CHAIN_AT = Date.now();
  if (typeof CHAIN.decimals === 'number') DEC.value = CHAIN.decimals;
  showBadge(CHAIN.network);
  return CHAIN;
}

let lastNetwork = null;
function showBadge(network) {
  const badge = el('badge');
  if (!badge) return;
  if (!network || network === 'mainnet') { badge.hidden = true; return; }
  badge.textContent = String(network).toUpperCase();
  badge.hidden = false;
  if (lastNetwork !== network) {
    lastNetwork = network;
    document.title = `Pearlite Explorer (${String(network).toUpperCase()})`;
  }
}

function renderStats(chain, rate) {
  const cells = [
    [fmt(chain.height), 'block height'],
    [rate && rate.hashps ? rateHs(rate.hashps) : '\u2013', 'network rate'],
    [prlt(chain.circulating_supply), 'PRLT supply'],
    [fmt(chain.mempool_size), 'mempool txs'],
    [fmt(chain.peer_count), 'peers'],
    [fmt(chain.utxo_count), 'UTXOs'],
  ];
  el('stats').innerHTML = cells
    .map(([value, label]) => `<div class="stat"><b>${value}</b><small>${label}</small></div>`)
    .join('');
}

/* --------------------------------------------------------------- routing -- */

function parseRoute() {
  const raw = location.hash.replace(/^#\/?/, '');
  if (!raw) return { view: 'overview' };
  const [kind, ...rest] = raw.split('/');
  const arg = decodeURIComponent(rest.join('/'));
  if (kind === 'pool') return { view: 'pool' };
  if (kind === 'blocks') return { view: 'blocks', top: /^\d+$/.test(arg) ? Number(arg) : null };
  if (kind === 'block' && /^\d+$/.test(arg)) return { view: 'block', height: Number(arg) };
  if (kind === 'tx' && /^[0-9a-f]{64}$/i.test(arg)) return { view: 'tx', id: arg.toLowerCase() };
  if (kind === 'address' && /^[0-9a-f]{64}$/i.test(arg)) return { view: 'address', addr: arg.toLowerCase() };
  if (kind === 'worker' && /^[0-9a-f]{64}$/i.test(arg)) return { view: 'worker', addr: arg.toLowerCase() };
  return { view: 'missing', what: raw };
}

function setNav(route) {
  const pool = route.view === 'pool' || route.view === 'worker';
  const chainNav = el('nav-chain');
  const poolNav = el('nav-pool');
  if (chainNav) { if (pool) chainNav.removeAttribute('aria-current'); else chainNav.setAttribute('aria-current', 'page'); }
  if (poolNav) { if (pool) poolNav.setAttribute('aria-current', 'page'); else poolNav.removeAttribute('aria-current'); }
}

let RENDER_TOKEN = 0;

async function render() {
  const token = ++RENDER_TOKEN;
  const route = parseRoute();
  setNav(route);
  busy('Reading the chain');
  try {
    switch (route.view) {
      case 'overview': await viewBlocks(token, route.top); break;
      case 'blocks': await viewBlocks(token, route.top); break;
      case 'block': await viewBlock(token, route.height); break;
      case 'tx': await viewTx(token, route.id); break;
      case 'address': await viewAddress(token, route.addr); break;
      case 'pool': await viewPool(token); break;
      case 'worker': await viewWorker(token, route.addr); break;
      default: viewMissing(route.what); break;
    }
    if (token === RENDER_TOKEN) status('');
  } catch (e) {
    if (token === RENDER_TOKEN) errorView(e);
  }
}

function errorView(e) {
  const message = e && e.message ? e.message : String(e);
  view().innerHTML = `<div class="view-head"><h2>Something went wrong</h2></div>
    <p class="err">${esc(message)}</p>
    <p class="dim">The node may be restarting, or this node may not serve the method this view needs.</p>
    <div class="row"><button class="btn plain" type="button" data-retry>Try again</button><a class="btn quiet" href="#/">Back to blocks</a></div>`;
  status(`Could not load the view: ${message}`);
}

function viewMissing(what) {
  view().innerHTML = `<div class="view-head"><h2>Not found</h2></div>
    <p>There is no view for <code>${esc(what)}</code>.</p>
    <p class="dim">Use a block height, a 64-character block hash, a transaction id or an address in the search box.</p>
    <p><a href="#/">Back to the latest blocks</a></p>`;
}

/* ----------------------------------------------------------- block list -- */

async function blockHeader(height) {
  try {
    return await rpc('getblockheader', [height]);
  } catch (e) {
    // Older nodes without the compact method: derive the header from the block.
    const [hash, block] = await Promise.all([
      rpc('getblockhash', [height]).catch(() => null),
      rpc('getblock', [height]),
    ]);
    return {
      height: block.header.height,
      hash: hash ? hash.hash : '',
      timestamp: block.header.timestamp,
      prev_hash: hx(block.header.prev_hash),
      work_hash: hx(block.header.pouw_cert && block.header.pouw_cert.work_hash),
      txs: block.txs.length,
      size: null,
    };
  }
}

async function viewBlocks(token, top) {
  const chain = await chainStats();
  const rate = await rpc('getnetworkhashps').catch(() => null);
  if (token !== RENDER_TOKEN) return;
  renderStats(chain, rate);

  const highest = top == null ? Number(chain.height) : Math.min(Number(top), Number(chain.height));
  const lowest = Math.max(0, highest - (BLOCKS_PER_PAGE - 1));
  const heights = [];
  for (let h = highest; h >= lowest; h--) heights.push(h);
  const headers = await Promise.all(heights.map((h) => blockHeader(h).catch(() => null)));
  if (token !== RENDER_TOKEN) return;

  const rows = headers.filter(Boolean).map((b) => `<tr>
      <td><a href="#/block/${b.height}" class="num">${fmt(b.height)}</a></td>
      <td>${timeTag(b.timestamp)}</td>
      <td class="num">${b.txs == null ? '\u2013' : fmt(b.txs)}</td>
      <td class="num">${b.size == null ? '\u2013' : `${fmt(b.size)} B`}</td>
      <td class="hash">${b.work_hash ? short(b.work_hash) : '\u2013'}</td>
      <td class="hash">${short(b.hash)}</td>
    </tr>`).join('');

  const newer = highest < Number(chain.height)
    ? `<a class="btn sm plain" href="#/blocks/${Math.min(Number(chain.height), highest + BLOCKS_PER_PAGE)}">Newer</a>
       <a class="btn sm quiet" href="#/">Latest</a>`
    : '';
  const older = lowest > 0 ? `<a class="btn sm plain" href="#/blocks/${lowest - 1}">Older</a>` : '';
  const title = top == null ? 'Latest blocks' : `Blocks ${fmt(lowest)} to ${fmt(highest)}`;

  view().innerHTML = `<div class="view-head"><h2>${title}</h2></div>
    <div class="table-wrap"><table>
      <caption>${title}, newest first</caption>
      <thead><tr><th>Height</th><th>Age</th><th class="num">Txs</th><th class="num">Size</th><th>Work hash</th><th>Block hash</th></tr></thead>
      <tbody>${rows || '<tr><td colspan="6" class="empty">No blocks yet.</td></tr>'}</tbody>
    </table></div>
    <div class="pager">${newer}${older}</div>
    <div class="crumb"><a href="#/">Latest blocks</a>${rate && rate.height != null ? `<span class="dim">estimate over ${fmt(rate.blocks)} blocks</span>` : ''}</div>`;
}

/* ---------------------------------------------------------------- block -- */

function modeLabel(mode) {
  if (typeof mode === 'string') return `Fallback GEMM`;
  if (mode && typeof mode === 'object') {
    if (mode.PaidJob) return `Paid job ${short(hx(mode.PaidJob.job_txid))}`;
    const key = Object.keys(mode)[0];
    if (key) return key;
  }
  return 'unknown';
}

async function viewBlock(token, height) {
  const [chain, block] = await Promise.all([chainStats(), rpc('getblock', [height])]);
  if (token !== RENDER_TOKEN) return;
  const h = block.header;
  const cert = h.pouw_cert || {};
  const txRows = block.txs.map((tx, i) => `<tr>
      <td class="num">${i}</td>
      <td class="hash"><a href="#/tx/${esc(block.txids[i])}">${short(block.txids[i])}</a></td>
      <td>${esc(kindLabel(tx.kind))}</td>
      <td class="num">${tx.inputs.length}</td>
      <td class="num">${fmt(tx.outputs.length)}</td>
      <td class="amount">${prlt(tx.outputs.reduce((sum, o) => sum + Number(o.amount), 0))}</td>
    </tr>`).join('');

  document.title = `Pearlite block ${fmt(height)}`;
  view().innerHTML = `<div class="view-head"><h2>Block ${fmt(height)}</h2><span class="spacer"></span>
      ${height > 0 ? `<a class="btn sm quiet" href="#/block/${height - 1}">Previous</a>` : ''}
      ${height < Number(chain.height) ? `<a class="btn sm quiet" href="#/block/${height + 1}">Next</a>` : ''}
    </div>
    <dl class="kv">
      <dt>Block hash</dt><dd class="hash">${esc(blockHashOf(block))} ${copyBtn(blockHashOf(block), 'block hash')}</dd>
      <dt>Previous</dt><dd class="hash">${hx(h.prev_hash) ? `<a href="#/block/${height - 1}">${esc(hx(h.prev_hash))}</a>` : '<span class="dim">genesis</span>'}</dd>
      <dt>Time</dt><dd>${utcText(h.timestamp)} <span class="dim">(${ageText(h.timestamp)})</span></dd>
      <dt>Transactions</dt><dd>${fmt(block.txs.length)}</dd>
      <dt>PoUW mode</dt><dd>${esc(modeLabel(cert.mode))}</dd>
      <dt>Matrix</dt><dd>${cert.matrix_dim ? `${cert.matrix_dim} by ${cert.matrix_dim} INT8` : '\u2013'}</dd>
      <dt>Work hash</dt><dd class="hash">${esc(hx(cert.work_hash))} ${copyBtn(hx(cert.work_hash), 'work hash')}</dd>
      <dt>Result commitment</dt><dd class="hash">${esc(hx(cert.output_commitment))}</dd>
      <dt>Difficulty target</dt><dd class="hash">${esc(hx(h.difficulty_target))}</dd>
      <dt>Merkle root</dt><dd class="hash">${esc(hx(h.merkle_root))}</dd>
      <dt>Nonce</dt><dd class="num">${fmt(h.nonce)}</dd>
      <dt>Spot checks</dt><dd>${(cert.spot_checks || []).length} entries</dd>
    </dl>
    <h3>Transactions</h3>
    <div class="table-wrap"><table>
      <caption>${fmt(block.txs.length)} transaction${block.txs.length === 1 ? '' : 's'}</caption>
      <thead><tr><th class="num">#</th><th>Txid</th><th>Type</th><th class="num">Inputs</th><th class="num">Outputs</th><th class="amount">Value (PRLT)</th></tr></thead>
      <tbody>${txRows || '<tr><td colspan="6" class="empty">No transactions.</td></tr>'}</tbody>
    </table></div>
    <details class="mt-22"><summary>Raw header (JSON)</summary><div><pre class="json">${esc(JSON.stringify(h, null, 2))}</pre></div></details>
    <div class="crumb"><a href="#/">Latest blocks</a></div>`;
}

function blockHashOf(block) {
  // getblock returns the canonical hash in the header view; older nodes expose
  // it only through getblockhash, which the explorer does not need here.
  return block.hash || hx(block.header.hash) || '';
}

/* ---------------------------------------------------------------- tx -- */

function kindLabel(kind) {
  if (typeof kind === 'string') return kind;
  if (!kind || typeof kind !== 'object') return 'unknown';
  const key = Object.keys(kind)[0];
  const value = kind[key];
  switch (key) {
    case 'Coinbase': return `Coinbase (height ${fmt(value.height)})`;
    case 'BlockChallenge': return `Block challenge (block ${fmt(value.block_height)})`;
    case 'Challenge': return `Job challenge (layer ${fmt(value.layer)})`;
    case 'JobClaim': return 'Job claim';
    default: return key;
  }
}

/// `SigType` is a unit enum, so JSON gives "Ed25519" or "MlDsa44"; tolerate an
/// object form rather than throwing on an unexpected shape.
function sigTypeLabel(sig) {
  if (sig == null) return 'unknown';
  if (typeof sig === 'string') return sig;
  const key = Object.keys(sig)[0];
  return key || 'unknown';
}

function lockPill(lock) {
  if (typeof lock === 'string') return `<span class="pill">${esc(lock)}</span>`;
  if (!lock || typeof lock !== 'object') return '<span class="pill">unknown</span>';
  const key = Object.keys(lock)[0];
  const v = lock[key];
  switch (key) {
    case 'PqcHash':
      return `<span class="pill info">ML-DSA-44</span> <span class="hash">${esc(short(hx(v)))}</span>`;
    case 'PubKeyHash':
      return `<span class="pill warn">Ed25519 (retired)</span> <span class="hash">${esc(short(hx(v)))}</span>`;
    case 'JobEscrow':
      return `<span class="pill info">Job escrow</span> <span class="dim">expires ${fmt(v.expiry_height)}, ${fmt(v.work_units)} work units${v.min_vram_mb ? `, ${fmt(v.min_vram_mb)} MB VRAM` : ''}</span>`;
    case 'ChallengeLocked':
      return `<span class="pill ok">Job reward</span> <span class="dim">unlocks ${fmt(v.unlock_height)}</span>`;
    case 'BlockReward':
      return `<span class="pill ok">Block reward</span> <span class="dim">unlocks ${fmt(v.unlock_height)}</span>`;
    default:
      return `<span class="pill">${esc(key)}</span>`;
  }
}

const TX_CACHE = new Map();

async function prevOutput(outpoint) {
  const id = hx(outpoint.txid);
  let tx = TX_CACHE.get(id);
  if (tx === undefined) {
    try { tx = (await rpc('gettransaction', [id])).tx; } catch { tx = null; }
    TX_CACHE.set(id, tx);
  }
  return tx ? (tx.outputs[outpoint.vout] || null) : null;
}

async function viewTx(token, txid) {
  const found = await rpc('gettransaction', [txid]);
  const tx = found.tx;

  // Resolve each spent output so the fee can be shown; a miss leaves it blank.
  const prevs = await Promise.all(tx.inputs.map((input) => prevOutput(input.prev_out).catch(() => null)));
  if (token !== RENDER_TOKEN) return;

  let inputTotal = 0;
  let inputsKnown = true;
  for (const prev of prevs) {
    if (!prev) { inputsKnown = false; continue; }
    inputTotal += Number(prev.amount);
  }
  const outputTotal = tx.outputs.reduce((sum, o) => sum + Number(o.amount), 0);
  const difference = inputsKnown ? inputTotal - outputTotal : null;
  const kind = kindLabel(tx.kind);
  const isClaim = typeof tx.kind === 'object' && tx.kind !== null && Object.keys(tx.kind)[0] === 'JobClaim';

  const inputRows = tx.inputs.map((input, i) => {
    const prev = prevs[i];
    return `<tr>
        <td class="num">${i}</td>
        <td class="hash"><a href="#/tx/${esc(hx(input.prev_out.txid))}">${short(hx(input.prev_out.txid))}</a><span class="dim">:${input.prev_out.vout}</span></td>
        <td class="amount">${prev ? prlt(prev.amount) : '<span class="dim">unknown</span>'}</td>
        <td>${prev ? lockPill(prev.lock) : '<span class="dim">not resolved</span>'}</td>
        <td>${esc(sigTypeLabel(input.sig_type))}</td>
      </tr>`;
  }).join('');

  const outputRows = tx.outputs.map((out, i) => `<tr>
      <td class="num">${i}</td>
      <td class="amount">${prlt(out.amount)}</td>
      <td>${lockPill(out.lock)}</td>
    </tr>`).join('');

  const feeLine = difference == null
    ? '<span class="dim">Fee unavailable: one or more spent transactions are not on this node.</span>'
    : `${prlt(difference)} PRLT${isClaim ? ' (fee and the 5% job-fee burn)' : ''}`;

  document.title = `Pearlite transaction ${short(txid, 12, 8)}`;
  view().innerHTML = `<div class="view-head"><h2>Transaction</h2><span class="spacer"></span>
      <a class="btn sm quiet" href="#/block/${found.height}">In block ${fmt(found.height)}</a></div>
    <dl class="kv">
      <dt>Txid</dt><dd class="hash">${esc(txid)} ${copyBtn(txid, 'transaction id')}</dd>
      <dt>Type</dt><dd>${esc(kind)}</dd>
      <dt>Block</dt><dd><a href="#/block/${found.height}">${fmt(found.height)}</a></dd>
      <dt>Inputs</dt><dd>${fmt(tx.inputs.length)}</dd>
      <dt>Outputs</dt><dd>${fmt(tx.outputs.length)}</dd>
      <dt>Output total</dt><dd class="amount">${prlt(outputTotal)} PRLT</dd>
      <dt>Fee</dt><dd class="amount">${feeLine}</dd>
    </dl>
    <h3>Inputs</h3>
    <div class="table-wrap"><table>
      <caption>Outputs spent by this transaction</caption>
      <thead><tr><th class="num">#</th><th>Outpoint</th><th class="amount">Amount (PRLT)</th><th>Lock</th><th>Signature</th></tr></thead>
      <tbody>${inputRows || '<tr><td colspan="5" class="empty">No inputs (newly issued coins).</td></tr>'}</tbody>
    </table></div>
    <h3>Outputs</h3>
    <div class="table-wrap"><table>
      <caption>Outputs created by this transaction</caption>
      <thead><tr><th class="num">#</th><th class="amount">Amount (PRLT)</th><th>Lock</th></tr></thead>
      <tbody>${outputRows || '<tr><td colspan="3" class="empty">No outputs.</td></tr>'}</tbody>
    </table></div>
    <details class="mt-22"><summary>Raw transaction (JSON)</summary><div><pre class="json">${esc(JSON.stringify(tx, null, 2))}</pre></div></details>
    <div class="crumb"><a href="#/block/${found.height}">Back to block ${fmt(found.height)}</a></div>`;
}

/* ------------------------------------------------------------ address -- */

async function viewAddress(token, addr) {
  const [chain, balance, utxos, history] = await Promise.all([
    chainStats(),
    rpc('getbalance', [addr]),
    rpc('getutxos', [addr]).catch(() => []),
    rpc('getaddresshistory', [addr, HISTORY_PAGE]),
  ]);
  if (token !== RENDER_TOKEN) return;
  const tip = Number(balance.height != null ? balance.height : chain.height);

  const spendable = utxos.filter((u) => isSpendable(u.output.lock, tip));
  const locked = utxos.length - spendable.length;

  const shownUtxos = utxos.slice(0, UTXO_DISPLAY_MAX);
  const utxoRows = shownUtxos.map((entry) => {
    const out = entry.output;
    const open = isSpendable(out.lock, tip);
    return `<tr>
        <td class="hash"><a href="#/tx/${esc(hx(entry.outpoint.txid))}">${short(hx(entry.outpoint.txid))}</a><span class="dim">:${entry.outpoint.vout}</span></td>
        <td class="amount">${prlt(out.amount)}</td>
        <td>${lockPill(out.lock)}</td>
        <td>${open ? '<span class="pill ok">spendable</span>' : '<span class="pill">locked</span>'}</td>
      </tr>`;
  }).join('');

  document.title = `Pearlite address ${short(addr, 8, 6)}`;
  view().innerHTML = `<div class="view-head"><h2>Address</h2></div>
    <p class="hash addr-line">${esc(addr)} ${copyBtn(addr, 'address')}</p>
    <div class="stats">
      <div class="stat"><b>${prlt(balance.spendable != null ? balance.spendable : balance.balance)}</b><small>spendable PRLT</small></div>
      <div class="stat"><b>${prlt(balance.locked || 0)}</b><small>locked PRLT</small></div>
      <div class="stat"><b>${prlt(balance.balance)}</b><small>total PRLT</small></div>
      <div class="stat"><b>${fmt(spendable.length)}</b><small>spendable outputs</small></div>
      <div class="stat"><b>${fmt(locked)}</b><small>locked outputs</small></div>
    </div>
    <h3>Unspent outputs</h3>
    <div class="table-wrap"><table>
      <caption>${fmt(utxos.length)} unspent output${utxos.length === 1 ? '' : 's'}${utxos.length > shownUtxos.length ? `, showing the first ${fmt(shownUtxos.length)}` : ''}${utxos.length >= 1000 ? ' (node cap 1000)' : ''}</caption>
      <thead><tr><th>Outpoint</th><th class="amount">Amount (PRLT)</th><th>Lock</th><th>State</th></tr></thead>
      <tbody>${utxoRows || '<tr><td colspan="4" class="empty">No unspent outputs.</td></tr>'}</tbody>
    </table></div>
    <h3>History <span class="dim">(newest first)</span></h3>
    <div class="table-wrap"><table id="history-table">
      <caption>Transactions touching this address</caption>
      <thead><tr><th>Height</th><th>Txid</th></tr></thead>
      <tbody>${historyRows(history.history) || '<tr><td colspan="3" class="empty">No history.</td></tr>'}</tbody>
    </table></div>
    <div class="pager" id="history-more"></div>
    <div class="crumb"><a href="#/worker/${esc(addr)}">Pool shares for this address</a><a href="#/pool">Pool</a></div>`;

  historyMore(addr, history.next_before);
}

function isSpendable(lock, tip) {
  if (typeof lock === 'string') return false;
  const key = Object.keys(lock)[0];
  const v = lock[key];
  switch (key) {
    case 'PqcHash': return true;
    case 'ChallengeLocked': return tip >= Number(v.unlock_height);
    case 'BlockReward': return tip >= Number(v.unlock_height);
    default: return false;
  }
}

function historyRows(list) {
  return (list || []).map((entry) => `<tr>
      <td><a href="#/block/${Number(entry.height)}" class="num">${fmt(entry.height)}</a></td>
      <td class="hash"><a href="#/tx/${esc(entry.txid)}">${short(entry.txid)}</a></td>
    </tr>`).join('');
}

function historyMore(addr, cursor) {
  const more = el('history-more');
  if (!more) return;
  if (!cursor) { more.innerHTML = ''; return; }
  more.innerHTML = '<button class="btn sm plain" type="button" id="history-older">Older</button>';
  const button = el('history-older');
  button.addEventListener('click', async () => {
    button.disabled = true;
    try {
      const page = await rpc('getaddresshistory', [addr, HISTORY_PAGE, cursor]);
      const table = el('history-table');
      const body = table && table.tBodies[0];
      if (body) {
        if (body.rows.length === 1 && body.rows[0].cells.length === 1) body.innerHTML = '';
        body.insertAdjacentHTML('beforeend', historyRows(page.history));
      }
      historyMore(addr, page.next_before);
    } catch (e) {
      more.innerHTML = `<p class="err">${esc(e.message)}</p>`;
    }
  });
}

/* --------------------------------------------------------------- pool -- */

function feeRule(bps) {
  if (bps == null) return 'The operator may take a pool fee.';
  if (Number(bps) === 0) return 'No pool fee.';
  const percent = (Number(bps) / 100).toFixed(2).replace(/\.?0+$/, '');
  return `Pool fee: ${percent}% of each block reward, taken before the split.`;
}

async function viewPool(token) {
  const [chain, pool] = await Promise.all([chainStats(), rpc('getpoolstats')]);
  if (token !== RENDER_TOKEN) return;
  renderStats(chain, await rpc('getnetworkhashps').catch(() => null));
  if (!pool.pool_running) {
    view().innerHTML = `<div class="view-head"><h2>Pool</h2></div>
      <p class="dim">This node does not run a pool. It serves the chain and the explorer only.</p>
      <p><a href="#/">Latest blocks</a></p>`;
    return;
  }

  const host = location.hostname || '<pool host>';
  const command = `cargo run -j 8 --release -p wallet -- keygen --out worker.key
cargo run -j 8 --release -p node -- pool-mine \\
  --pool ${host}:${Number(pool.stratum_port)} \\
  --worker-key-file worker.key`;
  const blocks = pool.recent_blocks.map((b) => `<tr>
      <td><a href="#/block/${Number(b.height)}" class="num">${fmt(b.height)}</a></td>
      <td class="num">${fmt(b.shares)}</td>
      <td class="num">${fmt(b.workers)}</td>
      <td class="num">${fmt(b.unlock_height)}</td>
      <td>${b.unlocked ? '<span class="pill ok">unlocked</span>' : '<span class="pill">locked</span>'}</td>
    </tr>`).join('');

  document.title = 'Pearlite pool';
  view().innerHTML = `<div class="view-head"><h2>Pool</h2><span class="spacer"></span>
      <button class="btn sm quiet" type="button" data-retry>Refresh</button></div>
    <div class="stats">
      <div class="stat"><b>${fmt(pool.round_workers)}</b><small>workers this round</small></div>
      <div class="stat"><b>${fmt(pool.round_shares)}</b><small>shares this round</small></div>
      <div class="stat"><b>${pool.shares_per_min == null ? '\u2013' : fmt(pool.shares_per_min)}</b><small>shares per minute</small></div>
      <div class="stat"><b>${pool.hashps == null ? '\u2013' : rateHs(pool.hashps)}</b><small>pool rate, last ${fmt((pool.rate_window_secs || 600) / 60)} min</small></div>
      <div class="stat"><b>${fmt(pool.blocks_found)}</b><small>blocks found</small></div>
      <div class="stat"><b>${fmt(pool.rounds_locked)}</b><small>rounds awaiting unlock</small></div>
      <div class="stat"><b>${pool.next_unlock_height == null ? '\u2013' : fmt(pool.next_unlock_height)}</b><small>next unlock height</small></div>
    </div>

    <h3>Start mining</h3>
    <p class="intro mb-12">Mining uses the GPU through Vulkan, Metal or DX12 and falls back to the CPU. Payouts go to the address printed by <code>keygen</code>.</p>
    <pre id="pool-command"><code>${esc(command)}</code></pre>
    <p><button class="copy" type="button" data-copy="pool-command">Copy commands</button></p>

    <h3>Payout rules</h3>
    <ul class="list-tight">
      <li>Each block the pool finds closes a round. That block's reward is split by the shares submitted in that round.</li>
      <li>Block rewards are locked for ${fmt(pool.challenge_window)} blocks, about 12 hours. A round is paid in the first payout run after its block unlocks.</li>
      <li>${feeRule(pool.pool_fee_bps)} Amounts below the minimum payout carry over to the next run.</li>
      <li>Payouts appear in your address history.</li>
    </ul>

    <h3>Your shares</h3>
    <form class="row" id="worker-form">
      <label class="sr-only" for="worker-addr">Payout address</label>
      <input id="worker-addr" type="text" class="input-wide" placeholder="your payout address (64 hex characters)" spellcheck="false">
      <button class="btn sm plain" type="submit">Look up</button>
    </form>

    <h3>Recent pool blocks</h3>
    <div class="table-wrap"><table>
      <caption>Blocks this pool found, newest first</caption>
      <thead><tr><th>Height</th><th class="num">Shares</th><th class="num">Workers</th><th class="num">Unlock height</th><th>Status</th></tr></thead>
      <tbody>${blocks || '<tr><td colspan="5" class="empty">No blocks found yet.</td></tr>'}</tbody>
    </table></div>
    <div class="crumb"><a href="#/">Latest blocks</a></div>`;

  const form = el('worker-form');
  if (form) {
    form.addEventListener('submit', (e) => {
      e.preventDefault();
      const value = (el('worker-addr').value || '').trim().toLowerCase();
      if (/^[0-9a-f]{64}$/.test(value)) location.hash = `#/worker/${value}`;
      else status('Enter the 64-character payout address printed by keygen.');
    });
  }
}

async function viewWorker(token, addr) {
  const [chain, worker] = await Promise.all([chainStats(), rpc('getpoolworker', [addr])]);
  if (token !== RENDER_TOKEN) return;
  const tip = Number(chain.height);

  const rows = (worker.recent_rounds || []).map((r) => `<tr>
      <td><a href="#/block/${Number(r.height)}" class="num">${fmt(r.height)}</a></td>
      <td class="num">${fmt(r.shares)} / ${fmt(r.round_shares)}</td>
      <td class="num">${pct(r.shares, r.round_shares)}</td>
      <td class="amount">${r.estimated_reward == null ? '\u2013' : prlt(r.estimated_reward)}</td>
      <td class="num">${fmt(r.unlock_height)}</td>
      <td>${tip >= Number(r.unlock_height) ? '<span class="pill ok">unlocked</span>' : '<span class="pill">locked</span>'}</td>
    </tr>`).join('');

  const payouts = worker.payouts;
  document.title = `Pearlite pool worker ${short(addr, 8, 6)}`;
  view().innerHTML = `<div class="view-head"><h2>Pool worker</h2></div>
    <p class="hash addr-line">${esc(addr)} ${copyBtn(addr, 'address')}</p>
    <div class="stats">
      <div class="stat"><b>${fmt(worker.round_shares)}</b><small>shares this round</small></div>
      <div class="stat"><b>${fmt(worker.total_shares)}</b><small>shares all time</small></div>
      ${payouts ? `<div class="stat"><b>${prlt(payouts.owed)}</b><small>owed, below minimum payout</small></div>
      <div class="stat"><b>${prlt(payouts.sending)}</b><small>in a payout not yet mined</small></div>
      <div class="stat"><b>${prlt(payouts.paid)}</b><small>paid</small></div>` : ''}
    </div>
    <h3>Rounds shared in <span class="dim">(last ${fmt(worker.recent_rounds_window)} pool blocks)</span></h3>
    <div class="table-wrap"><table>
      <caption>Your part of each recent pool block</caption>
      <thead><tr><th>Block</th><th class="num">Your shares</th><th class="num">Your part</th><th class="amount">Est. PRLT</th><th class="num">Unlock height</th><th>Status</th></tr></thead>
      <tbody>${rows || '<tr><td colspan="6" class="empty">No shares in recent rounds.</td></tr>'}</tbody>
    </table></div>
    <p class="note mt-18">Estimated PRLT is the block reward after the pool fee, split by shares. Transaction fees and the payout fee change it slightly.</p>
    <div class="crumb"><a href="#/address/${esc(addr)}">Payouts and balance for this address</a><a href="#/pool">Pool</a></div>`;
}

/* -------------------------------------------------------------- search -- */

async function doSearch(query) {
  const q = (query || '').trim().toLowerCase();
  if (!q) return;
  if (/^\d+$/.test(q)) { location.hash = `#/block/${Number(q)}`; return; }
  if (!/^[0-9a-f]{64}$/.test(q)) {
    status('Enter a block height, a 64-character block hash, a transaction id or an address.');
    return;
  }
  busy('Looking up');
  try {
    await rpc('gettransaction', [q]);
    location.hash = `#/tx/${q}`;
    return;
  } catch { /* not a transaction */ }
  try {
    const block = await rpc('getblockbyhash', [q]);
    location.hash = `#/block/${Number(block.height)}`;
    return;
  } catch { /* not a block hash */ }
  location.hash = `#/address/${q}`;
}

/* ------------------------------------------------------------- plumbing -- */

document.addEventListener('click', async (ev) => {
  const copy = ev.target.closest('[data-copy-text]');
  if (copy) {
    const label = copy.textContent;
    try {
      await navigator.clipboard.writeText(copy.dataset.copyText);
      copy.textContent = 'copied';
    } catch {
      copy.textContent = 'select to copy';
    }
    setTimeout(() => { copy.textContent = label; }, 1600);
    return;
  }
  const source = ev.target.closest('[data-copy]');
  if (source) {
    const node = el(source.dataset.copy);
    if (!node) return;
    const label = source.textContent;
    try {
      await navigator.clipboard.writeText(node.textContent.trim());
      source.textContent = 'Copied';
    } catch {
      source.textContent = 'Select the text to copy';
    }
    setTimeout(() => { source.textContent = label; }, 1600);
    return;
  }
  if (ev.target.closest('[data-retry]')) render();
});

const form = el('search-form');
if (form) {
  form.addEventListener('submit', (ev) => {
    ev.preventDefault();
    doSearch(el('q').value);
  });
}

document.addEventListener('keydown', (ev) => {
  const typing = /^(INPUT|TEXTAREA|SELECT)$/.test(document.activeElement && document.activeElement.tagName);
  if (ev.key === '/' && !typing) {
    ev.preventDefault();
    const input = el('q');
    if (input) input.focus();
  } else if (ev.key === 'Escape' && typing) {
    document.activeElement.blur();
  }
});

window.addEventListener('hashchange', () => {
  const input = el('q');
  if (input) input.value = '';
  render();
});

// Refresh the live views, but never while a person is reading a detail view or
// typing into the pool lookup.
setInterval(() => {
  if (document.visibilityState !== 'visible') return;
  if (/^(INPUT|TEXTAREA|SELECT)$/.test(document.activeElement && document.activeElement.tagName)) return;
  const route = parseRoute();
  if (route.view === 'overview' || route.view === 'blocks' || route.view === 'pool') render();
}, 20000);

if (location.hash === '#pool') location.replace('#/pool');
render();
