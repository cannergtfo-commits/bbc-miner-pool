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
    $('s-fee').textContent = String(st.pool_fee_percent != null ? st.pool_fee_percent : 0) + '%';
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

  $('lookupbtn').addEventListener('click', lookup);
  $('lookup').addEventListener('keydown', (ev) => { if (ev.key === 'Enter') lookup(); });
  loadStats();
  setInterval(loadStats, 5000);
})();
