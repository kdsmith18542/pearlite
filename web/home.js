'use strict';

// Old site links used the site root with #pool; the pool view now lives in the
// explorer's hash router.
if (location.hash === '#pool') location.replace('/explorer/#/pool');

const N = 64;
const reduceMotion = matchMedia('(prefers-reduced-motion: reduce)').matches;

/* ------------------------------------------------ the plate: real INT8 work -- */
// The chain derives its matrices from the block header with BLAKE3; this page
// uses a seeded xorshift generator, which is enough to show the arithmetic.
function makeMatrices(seed) {
  let x = seed >>> 0 || 1;
  const next = () => { x ^= x << 13; x >>>= 0; x ^= x >>> 17; x ^= x << 5; x >>>= 0; return x; };
  const a = new Int8Array(N * N);
  const b = new Int8Array(N * N);
  for (let i = 0; i < N * N; i++) { a[i] = next() & 0xff; b[i] = next() & 0xff; }
  return { a, b };
}

// C = A x B, wrapping into Int32 exactly as the consensus integer GEMM does.
function multiply(a, b) {
  const c = new Int32Array(N * N);
  for (let r = 0; r < N; r++) {
    for (let k = 0; k < N; k++) {
      const av = a[r * N + k];
      const row = k * N;
      for (let col = 0; col < N; col++) c[r * N + col] += av * b[row + col];
    }
  }
  return c;
}

const canvas = document.getElementById('plate');
const ctx = canvas.getContext('2d');
const readout = document.getElementById('readout');
const POS = [31, 111, 120];
const NEG = [154, 74, 110];
const WHITE = [255, 255, 255];
let state = null;

function colour(v, scale) {
  const t = Math.min(1, Math.abs(v) / scale);
  const base = v >= 0 ? POS : NEG;
  const m = Math.pow(t, 0.8);
  return base.map((ch, i) => Math.round(WHITE[i] + (ch - WHITE[i]) * m));
}

function paint(rows) {
  const img = ctx.createImageData(N, N);
  for (let r = 0; r < rows; r++) {
    for (let col = 0; col < N; col++) {
      const [R, G, B] = colour(state.c[r * N + col], state.scale);
      const o = (r * N + col) * 4;
      img.data[o] = R;
      img.data[o + 1] = G;
      img.data[o + 2] = B;
      img.data[o + 3] = 255;
    }
  }
  ctx.putImageData(img, 0, 0);
}

function draw(seed) {
  const { a, b } = makeMatrices(seed);
  const c = multiply(a, b);
  let sq = 0;
  for (let i = 0; i < c.length; i++) sq += c[i] * c[i];
  state = { a, b, c, scale: 2.2 * Math.sqrt(sq / c.length) || 1 };
  // One orchestrated moment: the result fills row by row, as a GPU writes it.
  if (reduceMotion) { paint(N); return; }
  let row = 0;
  const step = () => { row = Math.min(N, row + 2); paint(row); if (row < N) requestAnimationFrame(step); };
  requestAnimationFrame(step);
}

function explain(r, col) {
  if (!state) return;
  const { a, b, c } = state;
  const show = (n) => (n < 0 ? `(${n})` : `${n}`);
  const terms = [];
  for (let k = 0; k < 3; k++) terms.push(`${show(a[r * N + k])} \u00d7 ${show(b[k * N + col])}`);
  const v = c[r * N + col];
  readout.innerHTML = `C[${r}, ${col}] = <b class="${v >= 0 ? 'p' : 'n'}">${v.toLocaleString('en-US')}</b><br>` +
    `= ${terms.join(' + ')} + \u2026 61 more products of row ${r} and column ${col}`;
}

function cellAt(evt) {
  const rect = canvas.getBoundingClientRect();
  const col = Math.floor(((evt.clientX - rect.left) / rect.width) * N);
  const r = Math.floor(((evt.clientY - rect.top) / rect.height) * N);
  return (r >= 0 && r < N && col >= 0 && col < N) ? [r, col] : null;
}

canvas.addEventListener('pointermove', (e) => { const at = cellAt(e); if (at) explain(at[0], at[1]); });
canvas.addEventListener('pointerdown', (e) => { const at = cellAt(e); if (at) explain(at[0], at[1]); });
let cursor = [0, 0];
canvas.tabIndex = 0;
canvas.addEventListener('keydown', (e) => {
  const move = { ArrowUp: [-1, 0], ArrowDown: [1, 0], ArrowLeft: [0, -1], ArrowRight: [0, 1] }[e.key];
  if (!move) return;
  e.preventDefault();
  cursor = [
    Math.max(0, Math.min(N - 1, cursor[0] + move[0])),
    Math.max(0, Math.min(N - 1, cursor[1] + move[1])),
  ];
  explain(cursor[0], cursor[1]);
});
canvas.addEventListener('focus', () => explain(cursor[0], cursor[1]));
document.getElementById('again').addEventListener('click', () => {
  draw(crypto.getRandomValues(new Uint32Array(1))[0]);
  readout.textContent = 'Point at a cell to see how it was computed.';
});
draw(crypto.getRandomValues(new Uint32Array(1))[0]);

/* --------------------------------------- live network data (read-only RPC) -- */
const esc = (s) => String(s).replace(/[&<>"']/g, (c) => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' }[c]));

async function rpc(method, params = []) {
  const ctl = new AbortController();
  const timer = setTimeout(() => ctl.abort(), 12000);
  try {
    const res = await fetch('rpc', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ jsonrpc: '2.0', id: 1, method, params }),
      signal: ctl.signal,
    });
    if (!res.ok) throw new Error(`node returned HTTP ${res.status}`);
    const body = await res.json();
    if (body.error) throw new Error(body.error.message || 'node error');
    return body.result;
  } catch (e) {
    if (e.name === 'AbortError') throw new Error('the node did not answer');
    throw e;
  } finally {
    clearTimeout(timer);
  }
}

const SI = ['', 'k', 'M', 'G', 'T', 'P', 'E'];
function rateHs(h) {
  let n = Number(h);
  let i = 0;
  while (n >= 1000 && i < SI.length - 1) { n /= 1000; i++; }
  return `${n >= 100 ? n.toFixed(0) : n.toFixed(1)} ${SI[i]}H/s`;
}
function percentFromBps(bps) { return (Number(bps) / 100).toFixed(2).replace(/\.?0+$/, ''); }

let lastNetwork = null;
function showBadge(network) {
  const badge = document.getElementById('badge');
  if (!network || network === 'mainnet') { badge.hidden = true; return; }
  badge.textContent = String(network).toUpperCase();
  badge.hidden = false;
  if (lastNetwork !== network) {
    lastNetwork = network;
    document.title = `Pearlite (${network.toUpperCase()}): proof of work by integer matrix multiplication`;
  }
}

async function loadLive() {
  const live = document.getElementById('live');
  try {
    const [chain, rate, pool] = await Promise.all([
      rpc('getchainstats'),
      rpc('getnetworkhashps').catch(() => null),
      rpc('getpoolstats').catch(() => null),
    ]);
    showBadge(chain.network);
    const name = chain.network && chain.network !== 'mainnet' ? esc(chain.network) : 'network';
    let text = `The ${name} is at block <strong class="num">${Number(chain.height).toLocaleString('en-US')}</strong>`;
    if (rate && rate.hashps) text += `, running about <strong>${rateHs(rate.hashps)}</strong> of integer multiply-adds`;
    if (pool && pool.pool_running) {
      text += `. This pool has found <strong class="num">${Number(pool.blocks_found).toLocaleString('en-US')}</strong> blocks`;
      text += pool.round_workers === 1
        ? `, with 1 worker on the current block.`
        : `, with ${Number(pool.round_workers).toLocaleString('en-US')} workers on the current block.`;
      const endpoint = document.getElementById('pool-endpoint');
      if (endpoint) endpoint.textContent = `${location.hostname}:${Number(pool.stratum_port)}`;
      const feeLine = document.getElementById('fee-line');
      if (feeLine && pool.pool_fee_bps != null) {
        feeLine.textContent = Number(pool.pool_fee_bps) === 0
          ? 'This pool takes no fee.'
          : `This pool takes a ${percentFromBps(pool.pool_fee_bps)}% fee from each block reward before the split.`;
      }
    } else {
      text += '.';
    }
    live.innerHTML = text;
  } catch {
    live.textContent = 'Live network figures are unavailable right now. The explorer may still load.';
  }
}
loadLive();
setInterval(() => { if (document.visibilityState === 'visible') loadLive(); }, 30000);

/* ------------------------------------------------------------------ copy -- */
document.addEventListener('click', async (ev) => {
  const button = ev.target.closest('[data-copy]');
  if (!button) return;
  const source = document.getElementById(button.dataset.copy);
  if (!source) return;
  const label = button.textContent;
  try {
    await navigator.clipboard.writeText(source.textContent.trim());
    button.textContent = 'Copied';
  } catch {
    button.textContent = 'Select the text to copy';
  }
  setTimeout(() => { button.textContent = label; }, 1800);
});
