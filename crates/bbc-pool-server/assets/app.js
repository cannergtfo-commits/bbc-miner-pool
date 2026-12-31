'use strict';
(function () {
  const $ = (id) => document.getElementById(id);
  const MATURITY = 120;

  const fmtRate = (h) => {
    h = Number(h) || 0;
    const u = ['H/s', 'kH/s', 'MH/s', 'GH/s', 'TH/s'];
    let i = 0;
    while (h >= 1000 && i < u.length - 1) { h /= 1000; i++; }
    return (i === 0 ? Math.round(h).toString() : h.toFixed(h >= 100 ? 0 : 2)) + ' ' + u[i];
  };
  const el = (tag, cls, text) => {
    const e = document.createElement(tag);
    if (cls) e.className = cls;
    if (text != null) e.textContent = text;
    return e;
  };
  const fmtBbc = (base) => {
    if (base == null || base === '') return '–';
    const s = String(base);
    if (!/^[0-9]+$/.test(s)) return s;
    const padded = s.padStart(19, '0');
    const whole = padded.slice(0, -18).replace(/^0+(?=\d)/, '');
    const frac = padded.slice(-18).replace(/0+$/, '');
    return frac ? (whole + '.' + frac) : whole;
  };
  const shortHash = (h) => {
    const s = String(h || '');
    if (s.length <= 16) return s;
    return s.slice(0, 10) + '…' + s.slice(-6);
  };
  const statusLabel = (s) => {
    if (s === 'mature' || s === 'matured') return 'matured';
    if (s === 'orphaned') return 'orphaned';
    return 'immature';
  };

  function setBanner(text, bad) {
    const b = $('banner');
    if (!text) { b.classList.add('hidden'); return; }
    b.textContent = text; b.className = 'banner' + (bad ? ' bad' : '');
  }

  function renderStats(st) {
    if (st.error) { setBanner(st.error, true); return; }
    setBanner('');
    $('hashrate').textContent = fmtRate(st.hashrate_hps);
    $('statusdot').className = 'dot on';
    $('statustext').textContent = 'Pool online · height ' + (st.height || 0);
    $('s-workers').textContent = String(st.active_workers != null ? st.active_workers : (st.workers || 0));
    $('s-height').textContent = String(st.height || 0);
    const feeVal = st.pool_fee_percent != null ? st.pool_fee_percent : 0;
    const feeStr = String(feeVal) + '%';
    $('s-fee').textContent = feeStr;
    const miner2Copy = $('miner2-copy');
    if (miner2Copy) {
      miner2Copy.textContent = Number(feeVal) > 0
        ? ('Mine Blazar Bot Chain (BBC) on this ' + feeStr + ' fee pool (the ' + feeStr + ' fee stays on the pool payout wallet to cover payout gas) with Windows or Linux. CPU mining is easy to start, slow to earn.')
        : 'Mine Blazar Bot Chain (BBC) on this 0% fee pool with Windows or Linux. CPU mining is easy to start, slow to earn.';
    }
    const footerCopy = $('footer-copy');
    if (footerCopy) {
      footerCopy.textContent = Number(feeVal) > 0
        ? ('Blazar Bot Chain (BBC) mining pool for beta mainnet. ' + feeStr + ' pool fee (covers payout gas). CPU mining is easy to start, slow to earn. Beta · AI security-reviewed, not independently audited.')
        : 'Blazar Bot Chain (BBC) mining pool for beta mainnet. 0% pool fee. CPU mining is easy to start, slow to earn. Beta · AI security-reviewed, not independently audited.';
    }
    if (st.pool_name) {
      const name = $('pool-name');
      if (name) name.textContent = st.pool_name;
      document.title = st.pool_name;
    }
    if (st.pool_tagline) {
      const tag = $('pool-tagline');
      if (tag) tag.textContent = st.pool_tagline;
    }
    $('s-threshold').textContent = fmtBbc(st.payout_threshold);
    $('s-threshold-sub').textContent = 'BBC';
    $('s-maturity').textContent = String(st.maturity_blocks || MATURITY);
    $('s-shares').textContent = String(st.shares || 0);
    const ports = Array.isArray(st.ports) ? st.ports : [];
    const gpu = ports.find((p) => p && p.role === 'gpu') || (st.stratum ? { endpoint: st.stratum, miner_example: null, port: 3333 } : null);
    const cpu = ports.find((p) => p && (p.role === 'cpu' || p.role === 'agent')) || (st.stratum_cpu ? { endpoint: st.stratum_cpu, miner_example: null, port: 3334 } : null);
    if (gpu && gpu.endpoint) {
      $('endpoint').textContent = gpu.endpoint;
      $('quick').textContent = gpu.miner_example || ('bbc-pool-miner --pool ' + gpu.endpoint + ' --address bbc1… --backend opencl --device 0');
      const gpuLabel = $('gpu-port') && $('gpu-port').querySelector('.label');
      if (gpuLabel) gpuLabel.textContent = 'GPU / High Hashrate (Port ' + (gpu.port || 3333) + ')';
    }
    const cpuBox = $('cpu-port');
    if (cpuBox) {
      if (cpu && cpu.endpoint) {
        cpuBox.classList.remove('hidden');
        $('cpu-endpoint').textContent = cpu.endpoint;
        $('cpu-quick').textContent = cpu.miner_example || ('bbc-pool-miner --pool ' + cpu.endpoint + ' --address bbc1… --backend cpu');
        const cpuLabel = cpuBox.querySelector('.label');
        if (cpuLabel) cpuLabel.textContent = 'CPU / AI Agents (Port ' + (cpu.port || 3334) + ')';
      } else {
        cpuBox.classList.add('hidden');
      }
    }
    if (st.status_badge) $('badge').textContent = st.status_badge;
    renderBlocks(st.blocks || [], st.height || 0, st.maturity_blocks || MATURITY);
  }

  function renderBlocks(blocks, tip, maturity) {
    const body = $('blocks');
    body.replaceChildren();
    $('noblocks').classList.toggle('hidden', blocks.length > 0);
    blocks.forEach((b) => {
      const tr = document.createElement('tr');
      tr.appendChild(el('td', null, String(b.height)));
      tr.appendChild(el('td', 'mono', shortHash(b.block_id)));
      const st = statusLabel(b.status);
      const td = document.createElement('td');
      td.appendChild(el('span', 'badge-status ' + st, st));
      tr.appendChild(td);
      const prog = document.createElement('td');
      const bar = document.createElement('progress');
      bar.max = 100;
      let pct = 0;
      if (st === 'orphaned') pct = 0;
      else if (st === 'matured') pct = 100;
      else pct = Math.max(0, Math.min(100, Math.floor(((tip - b.height) / maturity) * 100)));
      bar.value = pct;
      prog.appendChild(bar);
      prog.appendChild(el('div', 'hint', st === 'matured' ? '120 / 120' : (Math.min(maturity, Math.max(0, tip - b.height)) + ' / ' + maturity)));
      tr.appendChild(prog);
      body.appendChild(tr);
    });
  }

  async function loadStats() {
    try {
      const r = await fetch('/stats');
      const j = await r.json();
      renderStats(j);
    } catch (e) {
      setBanner('Could not load pool stats.', true);
      $('statusdot').className = 'dot off';
      $('statustext').textContent = 'Stats unavailable';
    }
  }

  async function lookup() {
    const addr = $('lookup').value.trim();
    $('lookuperr').textContent = '';
    $('lookupout').classList.add('hidden');
    if (!addr) { $('lookuperr').textContent = 'Enter a bbc1… address.'; return; }
    try {
      const r = await fetch('/api/miner/' + encodeURIComponent(addr));
      const j = await r.json();
      if (!r.ok || j.error) throw new Error(j.error || ('Lookup failed (' + r.status + ')'));
      $('m-addr').textContent = j.address || addr;
      $('m-status').textContent = j.active ? 'active' : (j.known ? 'idle' : 'unknown');
      $('m-rate').textContent = fmtRate(j.hashrate_hps);
      $('m-diff').textContent = j.difficulty ? String(j.difficulty) : '–';
      $('m-imm').textContent = fmtBbc(j.immature || '0') + ' BBC';
      $('m-pay').textContent = fmtBbc(j.payable || '0') + ' BBC';
      $('m-paid').textContent = fmtBbc(j.paid || '0') + ' BBC';
      const body = $('payouts');
      body.replaceChildren();
      (j.payouts || []).forEach((p) => {
        const tr = document.createElement('tr');
        tr.appendChild(el('td', null, String(p.batch_id)));
        tr.appendChild(el('td', null, fmtBbc(p.amount) + ' BBC'));
        tr.appendChild(el('td', null, String(p.status)));
        tr.appendChild(el('td', 'mono', shortHash(p.txid || '–')));
        body.appendChild(tr);
      });
      $('lookupout').classList.remove('hidden');
    } catch (e) {
      $('lookuperr').textContent = e.message;
    }
  }

  let explorerBase = '';
  const fmtTime = (ts) => {
    if (!ts) return '–';
    const d = new Date(Number(ts) * 1000);
    if (isNaN(d.getTime())) return '–';
    return d.toLocaleString(undefined, { month: 'short', day: 'numeric', hour: '2-digit', minute: '2-digit' });
  };
  const fmtAgo = (ts) => {
    if (!ts) return '';
    const s = Math.max(0, Math.floor(Date.now() / 1000 - Number(ts)));
    if (s < 90) return s + ' s ago';
    if (s < 5400) return Math.round(s / 60) + ' min ago';
    if (s < 129600) return (s / 3600).toFixed(1) + ' h ago';
    return Math.round(s / 86400) + ' days ago';
  };
  const fmtBbcShort = (base) => {
    const full = fmtBbc(base);
    const n = Number(full);
    if (!isFinite(n)) return full;
    return n.toLocaleString(undefined, { maximumFractionDigits: n >= 1000 ? 2 : 6 });
  };
  const isTxid = (t) => typeof t === 'string' && /^[0-9a-f]{64}$/i.test(t);

  function renderPayouts(j) {
    if (!j || j.error) { $('rp-none').textContent = 'Recent payouts unavailable right now.'; $('rp-none').classList.remove('hidden'); return; }
    if (typeof j.explorer_url === 'string' && /^https:\/\/[a-z0-9.-]+(:\d+)?$/i.test(j.explorer_url)) explorerBase = j.explorer_url;
    $('rp-total').textContent = fmtBbcShort(j.total_paid || '0') + ' BBC';
    $('rp-total').title = fmtBbc(j.total_paid || '0') + ' BBC';
    $('rp-last').textContent = fmtTime(j.last_payout_time);
    $('rp-last-ago').textContent = fmtAgo(j.last_payout_time);
    $('rp-count').textContent = j.confirmed_batches != null ? Number(j.confirmed_batches).toLocaleString() : '–';
    const list = Array.isArray(j.payouts) ? j.payouts : [];
    const body = $('rp-body');
    body.replaceChildren();
    list.forEach((p) => {
      const tr = document.createElement('tr');
      const t = el('td', 'num', fmtTime(p.time));
      if (p.time) t.title = new Date(Number(p.time) * 1000).toISOString();
      tr.appendChild(t);
      tr.appendChild(el('td', 'num', p.block != null ? Number(p.block).toLocaleString() : '–'));
      tr.appendChild(el('td', 'num rp-batch', String(p.batch_id)));
      tr.appendChild(el('td', 'num', String(p.miners != null ? p.miners : '–')));
      const amt = el('td', 'num');
      amt.appendChild(document.createTextNode(fmtBbcShort(p.total || '0')));
      amt.appendChild(el('span', 'rp-unit', ' BBC'));
      amt.title = fmtBbc(p.total || '0') + ' BBC';
      tr.appendChild(amt);
      const tx = document.createElement('td');
      tx.className = 'mono';
      if (isTxid(p.txid) && explorerBase) {
        const a = document.createElement('a');
        a.href = explorerBase + '/#/tx/' + p.txid;
        a.target = '_blank';
        a.rel = 'noopener noreferrer';
        a.appendChild(el('span', 'rp-tx-long', shortHash(p.txid)));
        a.appendChild(el('span', 'rp-tx-short', p.txid.slice(0, 6) + '…'));
        a.title = p.txid;
        tx.appendChild(a);
      } else {
        tx.textContent = '–';
      }
      tr.appendChild(tx);
      body.appendChild(tr);
    });
    $('rp-none').textContent = 'No confirmed payouts yet.';
    $('rp-none').classList.toggle('hidden', list.length > 0);
  }

  async function loadPayouts() {
    try {
      const r = await fetch('/api/payouts');
      const j = await r.json();
      if (!r.ok) throw new Error('payouts ' + r.status);
      renderPayouts(j);
    } catch (e) {
      if (!$('rp-body').children.length) { $('rp-none').textContent = 'Recent payouts unavailable right now.'; $('rp-none').classList.remove('hidden'); }
    }
  }

  $('lookupbtn').addEventListener('click', lookup);
  $('lookup').addEventListener('keydown', (ev) => { if (ev.key === 'Enter') lookup(); });
  loadStats();
  setInterval(loadStats, 5000);
  loadPayouts();
  setInterval(loadPayouts, 60000);
})();
