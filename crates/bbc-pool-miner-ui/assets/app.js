'use strict';
(function () {
  let token = '';
  const hash = location.hash.slice(1);
  try { history.replaceState(null, '', location.pathname); } catch (e) { /* ignore */ }
  const launchNonce = hash.startsWith('n=') ? hash.slice(2) : '';
  const $ = (id) => document.getElementById(id);
  const DEFAULT_POOL = 'pool.blazarforce.net:3333';
  let S = null;
  let busy = false;
  let hist = [];
  let hwTab = 'cpu';
  let lastLogSeq = -1;
  let lastHwSig = '';
  let lastGpuSig = '';
  let addrTimer = 0;
  let liveAddrOk = false;
  let liveAddrMsg = '';

  async function api(path, body) {
    const opt = { headers: { 'X-BBC-Token': token } };
    if (body !== undefined) {
      opt.method = 'POST';
      opt.headers['Content-Type'] = 'application/json';
      opt.body = JSON.stringify(body);
    }
    const r = await fetch(path, opt);
    let j = {};
    try { j = await r.json(); } catch (e) { /* not json */ }
    if (!r.ok) throw new Error(j.error || ('Request failed (' + r.status + ')'));
    return j;
  }

  const fmtRate = (h) => {
    const u = ['H/s', 'kH/s', 'MH/s', 'GH/s', 'TH/s'];
    let i = 0;
    while (h >= 1000 && i < u.length - 1) { h /= 1000; i++; }
    return (i === 0 ? Math.round(h).toString() : h.toFixed(h >= 100 ? 0 : 2)) + ' ' + u[i];
  };
  const fmtTime = (s) => {
    s = Math.floor(s);
    const h = Math.floor(s / 3600), m = Math.floor((s % 3600) / 60), x = s % 60;
    return (h ? h + 'h ' : '') + (h || m ? m + 'm ' : '') + x + 's';
  };
  const el = (tag, cls, text) => {
    const e = document.createElement(tag);
    if (cls) e.className = cls;
    if (text != null) e.textContent = text;
    return e;
  };

  function drawSpark() {
    const c = $('spark'), g = c.getContext('2d');
    g.clearRect(0, 0, c.width, c.height);
    if (hist.length < 2) return;
    const max = Math.max(...hist, 1) * 1.15;
    const step = c.width / 89;
    const y = (v) => c.height - 6 - (v / max) * (c.height - 14);
    const css = getComputedStyle(document.documentElement);
    const color = (name) => css.getPropertyValue(name).trim();
    const grad = g.createLinearGradient(0, 0, c.width, 0);
    grad.addColorStop(0, color('--chart-0'));
    if (color('--chart-mid-at') !== '0') grad.addColorStop(parseFloat(color('--chart-mid-at')), color('--chart-mid'));
    grad.addColorStop(1, color('--chart-1'));
    g.beginPath();
    hist.forEach((v, i) => { const x = (90 - hist.length + i) * step; i ? g.lineTo(x, y(v)) : g.moveTo(x, y(v)); });
    g.strokeStyle = grad; g.lineWidth = 2.5; g.lineJoin = 'round'; g.stroke();
    g.lineTo(c.width, c.height); g.lineTo((90 - hist.length) * step, c.height); g.closePath();
    g.fillStyle = color('--chart-fill'); g.fill();
  }

  // Visual theme only. The miner program saves the choice, because its port changes per launch.
  let themeSaving = false;
  function applyTheme(choice) {
    const theme = choice === 'classic' ? 'classic' : 'gold';
    if (document.documentElement.dataset.theme === theme && lastTheme === theme) return;
    lastTheme = theme;
    document.documentElement.dataset.theme = theme;
    const icon = theme === 'classic' ? '/favicon-classic.svg' : '/favicon-gold.svg';
    document.querySelector('link[rel="icon"]').setAttribute('href', icon);
    $('brandicon').setAttribute('src', icon);
    document.querySelectorAll('#themeswitch button').forEach((b) => {
      b.setAttribute('aria-pressed', String(b.dataset.themeChoice === theme));
    });
    drawSpark();
  }
  let lastTheme = '';
  function showThemeError(text) {
    const e = $('themeerror');
    e.textContent = text;
    e.classList.toggle('hidden', !text);
  }
  document.querySelectorAll('#themeswitch button').forEach((b) => {
    b.addEventListener('click', async () => {
      const choice = b.dataset.themeChoice;
      const previous = document.documentElement.dataset.theme;
      if (!token || themeSaving || choice === previous) return;
      themeSaving = true;
      showThemeError('');
      applyTheme(choice);
      try {
        const r = await api('/api/theme', { theme: choice });
        applyTheme(r.theme);
      } catch (e) {
        applyTheme(previous);
        showThemeError('Could not save theme: ' + e.message);
      } finally {
        themeSaving = false;
      }
    });
  });

  function setBanner(text, bad) {
    const b = $('banner');
    if (!text) { b.classList.add('hidden'); return; }
    b.textContent = text; b.className = 'banner' + (bad ? ' bad' : '');
  }

  function render(st) {
    S = st;
    const s = st.settings, m = st.miner;
    const paused = m.state === 'paused' || !!m.paused;
    const active = m.state === 'mining' || m.state === 'connecting' || paused;
    const stopping = m.state === 'stopping';
    const running = active || stopping;
    $('ver').textContent = 'v' + st.version;
    $('netpill').textContent = 'beta mainnet';

    const np = $('poolpill').querySelector('.dot');
    np.className = 'dot ' + ((m.state === 'mining' || paused) ? 'run' : (m.state === 'error' ? 'off' : ''));
    $('poolpilltext').textContent = paused ? 'pool · paused' : (m.state === 'mining' ? 'pool · mining' : (m.status || 'pool'));

    if (m.state === 'error' && m.last_error) setBanner(m.last_error, true);
    else setBanner('');

    $('hashrate').textContent = paused ? 'Paused' : (active ? (m.hashrate > 0 ? fmtRate(m.hashrate) : 'Measuring…') : '0 H/s');
    const sd = $('statusdot');
    sd.className = 'dot ' + ((m.state === 'mining' || paused) ? 'run' : (m.state === 'error' ? 'off' : ''));
    $('statustext').textContent = stopping ? 'Stopping…' : (m.status || (paused ? 'Paused' : (active ? 'Mining' : 'Idle')));
    if (active && !paused) { hist.push(m.hashrate || 0); if (hist.length > 90) hist.shift(); } else if (!active && hist.length) { hist = []; }
    drawSpark();

    $('startbtn').classList.toggle('hidden', running);
    $('pausebtn').classList.toggle('hidden', !running || stopping);
    $('pausebtn').disabled = busy || stopping;
    $('pausebtn').textContent = paused ? 'Resume' : 'Pause';
    $('pausebtn').classList.toggle('pause', !paused);
    $('stopbtn').classList.toggle('hidden', !running);
    $('stopbtn').disabled = busy || stopping;
    $('stopbtn').textContent = stopping ? 'Stopping…' : 'Stop mining';
    const typed = ($('address').value || '').trim();
    const addrReady = liveAddrOk || (!typed && s.address_ok) || (typed === (s.address || '') && s.address_ok);
    $('startbtn').disabled = busy || !addrReady;
    $('starthint').textContent = !addrReady && !running ? 'Enter a valid bbc1… payout address first.' : '';

    $('s-accepted').textContent = m.accepted;
    $('s-rejected').textContent = m.rejected;
    $('s-stale').textContent = m.stale;
    $('s-diff').textContent = m.difficulty ? String(m.difficulty) : '–';
    $('s-height').textContent = m.height != null ? String(m.height) : '–';
    $('s-job').textContent = m.job_id ? ('job ' + m.job_id) : 'no job yet';
    $('s-uptime').textContent = active ? fmtTime(m.uptime_secs || 0) : '–';
    const gpuBackend = (s.backend || hwTab) !== 'cpu';
    const usageNow = gpuBackend ? (m.gpu_usage || s.gpu_usage || 100) : (m.cpu_usage || s.cpu_usage || 100);
    $('s-usage').textContent = usageNow + '%';
    $('s-usage-sub').textContent = paused ? 'paused · pool still connected' : ((gpuBackend ? 'GPU' : 'CPU') + ' load target');
    $('connhint').textContent = m.status || 'Idle';

    if (document.activeElement !== $('pool')) $('pool').value = s.pool || DEFAULT_POOL;
    if (document.activeElement !== $('address')) $('address').value = s.address || '';
    if (document.activeElement !== $('worker')) $('worker').value = s.worker || 'rig1';
    if (document.activeElement !== $('tls')) $('tls').checked = !!s.tls;
    $('tls').disabled = running;
    $('pool').disabled = running;
    $('address').disabled = running;
    $('worker').disabled = running;
    $('applybtn').disabled = running;

    const hint = $('addrhint');
    if (typed && typed !== (s.address || '')) {
      hint.textContent = liveAddrMsg || 'Checking address…';
      hint.className = 'hint' + (liveAddrOk ? ' addr-ok' : (liveAddrMsg ? ' addr-bad' : ''));
    } else if (!s.address && !typed) {
      hint.textContent = 'Paste a mainnet bbc1… address. Validation is live bech32m.';
      hint.className = 'hint';
    } else if (s.address_ok || liveAddrOk) {
      hint.textContent = 'Valid bech32m payout address.';
      hint.className = 'hint addr-ok';
    } else {
      hint.textContent = s.address_error || liveAddrMsg || 'Invalid bech32m address.';
      hint.className = 'hint addr-bad';
    }

    renderHardware(st, running);
    renderLog(st.logs || []);
  }

  function renderHardware(st, running) {
    const s = st.settings;
    const g = st.gpus || {};
    const linked = { cpu: true, opencl: !!g.opencl_linked, cuda: !!g.cuda_linked };
    const tabs = ['cpu', 'cuda', 'opencl'];
    if (!tabs.includes(hwTab)) hwTab = (g.opencl && g.opencl.length) ? 'opencl' : 'cpu';
    const hw = $('hwseg');
    const labels = { cpu: 'CPU', cuda: 'GPU · NVIDIA (CUDA)', opencl: 'GPU · OpenCL' };
    const hwSig = hwTab + '|' + (linked.cuda ? '1' : '0') + (linked.opencl ? '1' : '0')
      + '|' + (g.cuda_error || '') + '|' + (g.opencl_error || '');
    if (hwSig !== lastHwSig) {
      lastHwSig = hwSig;
      hw.replaceChildren();
      tabs.forEach((t) => {
        const locked = !linked[t];
        const b = el('button', (hwTab === t ? 'sel ' : '') + (locked ? 'locked' : ''), (locked ? '🔒 ' : '') + labels[t]);
        b.disabled = running || locked;
        if (locked) b.title = (g[t + '_error'] || 'This build does not include the ' + t + ' backend.');
        b.addEventListener('click', () => {
          if (b.disabled) return;
          hwTab = t;
          const patch = { backend: t };
          const device = (S && S.settings) ? (S.settings.device || 0) : 0;
          if (t !== 'cpu') patch.device = device;
          act(() => api('/api/settings', patch), 'seterr');
        });
        hw.appendChild(b);
      });
    } else {
      tabs.forEach((t, i) => {
        const b = hw.children[i];
        if (!b) return;
        const locked = !linked[t];
        b.disabled = running || locked;
        b.className = (hwTab === t ? 'sel ' : '') + (locked ? 'locked' : '');
      });
    }
    $('cpuopts').classList.toggle('hidden', hwTab !== 'cpu');
    $('gpuopts').classList.toggle('hidden', hwTab === 'cpu');
    const th = $('threads');
    if (Number(th.max) !== Number(st.cpu_cores)) th.max = st.cpu_cores;
    const cur_t = s.threads || 1;
    if (document.activeElement !== th) th.value = cur_t;
    $('threadsval').textContent = th.value + ' of ' + st.cpu_cores + ' threads';
    th.disabled = running;
    const cpuUsage = $('cpuusage');
    const cpuCur = s.cpu_usage || 100;
    if (document.activeElement !== cpuUsage) cpuUsage.value = cpuCur;
    $('cpuusageval').textContent = cpuUsage.value + '%';
    markPresets($('cpupresets'), Number(cpuUsage.value));
    if (hwTab !== 'cpu') {
      const sel = $('devsel');
      const list = g[hwTab] || [];
      const err = (typeof g[hwTab + '_error'] === 'string') ? g[hwTab + '_error'] : '';
      const gpuSig = hwTab + '|' + JSON.stringify(list) + '|' + err;
      const want = String(s.device || 0);
      const pick = () => ([...sel.options].some((o) => o.value === want) ? want : '0');
      if (gpuSig !== lastGpuSig) {
        lastGpuSig = gpuSig;
        sel.replaceChildren();
        if (!list.length) {
          const o = el('option', null, err || 'No graphics card found');
          o.value = '0';
          sel.appendChild(o);
        } else {
          list.forEach((name, i) => {
            const o = el('option', null, i + ': ' + name);
            o.value = String(i);
            sel.appendChild(o);
          });
        }
        sel.value = pick();
      } else if (document.activeElement !== sel) {
        const next = pick();
        if (sel.value !== next) sel.value = next;
      }
      sel.disabled = running || !list.length;
      $('gpuhint').textContent = list.length
        ? 'OpenCL ProgPoW 0.9.4. The first job builds the epoch DAG (about 3 GB of GPU memory). One card at a time.'
        : (err || 'Looking for graphics cards…');
      const gpuUsage = $('gpuusage');
      const gpuCur = s.gpu_usage || 100;
      if (document.activeElement !== gpuUsage) gpuUsage.value = gpuCur;
      $('gpuusageval').textContent = gpuUsage.value + '%';
      markPresets($('gpupresets'), Number(gpuUsage.value));
    }
  }

  function markPresets(box, usage) {
    [...box.children].forEach((b) => {
      b.classList.toggle('sel', Number(b.getAttribute('data-usage')) === usage);
    });
  }

  function renderLog(lines) {
    if (!lines.length) return;
    const last = lines[lines.length - 1].seq;
    if (last === lastLogSeq) return;
    lastLogSeq = last;
    const box = $('log');
    const atBottom = box.scrollTop + box.clientHeight >= box.scrollHeight - 30;
    box.replaceChildren();
    lines.forEach((l) => {
      const d = el('div', 'l-' + l.level);
      const t = new Date((l.ts || 0) * 1000);
      d.appendChild(el('span', 't', t.toLocaleTimeString()));
      d.appendChild(document.createTextNode(l.msg || ''));
      box.appendChild(d);
    });
    if (atBottom) box.scrollTop = box.scrollHeight;
  }

  async function act(fn, errId, after) {
    if (busy) return;
    busy = true;
    $(errId).textContent = '';
    try { const st = await fn(); if (after) after(); if (st && st.settings) render(st); }
    catch (e) { $(errId).textContent = e.message; }
    busy = false;
    if (S) render(S);
  }

  function collectSettings() {
    const body = {
      pool: $('pool').value,
      tls: $('tls').checked,
      address: $('address').value,
      worker: $('worker').value,
      threads: parseInt($('threads').value, 10) || 1,
      backend: hwTab,
      gpu_usage: parseInt($('gpuusage').value, 10) || 100,
      cpu_usage: parseInt($('cpuusage').value, 10) || 100
    };
    if (hwTab !== 'cpu') {
      const v = parseInt($('devsel').value, 10);
      body.device = Number.isFinite(v) ? v : 0;
    }
    return body;
  }

  $('startbtn').addEventListener('click', () => {
    act(() => api('/api/settings', collectSettings()).then(() => api('/api/mine/start', {})).then(() => api('/api/state')), 'starthint');
  });
  $('pausebtn').addEventListener('click', () => {
    const paused = S && S.miner && (S.miner.state === 'paused' || S.miner.paused);
    act(() => api(paused ? '/api/mine/resume' : '/api/mine/pause', {}), 'starthint');
  });
  $('stopbtn').addEventListener('click', () => {
    if (busy) return;
    if (S && S.miner && S.miner.state !== 'idle' && S.miner.state !== 'stopping') {
      S.miner.state = 'stopping';
      S.miner.status = 'Stopping…';
      render(S);
    }
    act(() => api('/api/mine/stop', {}), 'starthint');
  });
  $('applybtn').addEventListener('click', () => act(() => api('/api/settings', collectSettings()), 'seterr'));
  $('threads').addEventListener('input', () => {
    $('threadsval').textContent = $('threads').value + ' of ' + (S ? S.cpu_cores : '') + ' threads';
  });
  $('threads').addEventListener('change', () => {
    act(() => api('/api/settings', { threads: parseInt($('threads').value, 10) }), 'seterr');
  });
  $('devsel').addEventListener('change', () => {
    const v = parseInt($('devsel').value, 10);
    if (!Number.isFinite(v)) return;
    act(() => api('/api/settings', { device: v }), 'seterr');
  });
  function bindUsage(sliderId, labelId, field) {
    const slider = $(sliderId);
    slider.addEventListener('input', () => {
      $(labelId).textContent = slider.value + '%';
    });
    slider.addEventListener('change', () => {
      const body = {};
      body[field] = parseInt(slider.value, 10) || 100;
      act(() => api('/api/settings', body), 'seterr');
    });
  }
  bindUsage('gpuusage', 'gpuusageval', 'gpu_usage');
  bindUsage('cpuusage', 'cpuusageval', 'cpu_usage');
  function bindPresets(boxId, sliderId, labelId, field) {
    $(boxId).addEventListener('click', (ev) => {
      const btn = ev.target.closest('button');
      if (!btn) return;
      const usage = parseInt(btn.getAttribute('data-usage'), 10);
      if (!Number.isFinite(usage)) return;
      $(sliderId).value = usage;
      $(labelId).textContent = usage + '%';
      const body = {};
      body[field] = usage;
      act(() => api('/api/settings', body), 'seterr');
    });
  }
  bindPresets('gpupresets', 'gpuusage', 'gpuusageval', 'gpu_usage');
  bindPresets('cpupresets', 'cpuusage', 'cpuusageval', 'cpu_usage');
  $('address').addEventListener('input', () => {
    clearTimeout(addrTimer);
    addrTimer = setTimeout(() => {
      api('/api/validate-address', { address: $('address').value }).then((r) => {
        liveAddrOk = !!r.ok;
        liveAddrMsg = r.ok ? 'Valid bech32m payout address.' : (r.error || 'Invalid bech32m address.');
        if (S) render(S);
        else {
          const hint = $('addrhint');
          hint.textContent = liveAddrMsg;
          hint.className = 'hint' + (liveAddrOk ? ' addr-ok' : ' addr-bad');
        }
      }).catch((e) => {
        liveAddrOk = false;
        liveAddrMsg = e.message;
        $('addrhint').textContent = e.message;
        $('addrhint').className = 'hint addr-bad';
      });
    }, 200);
  });

  async function redeem() {
    if (!launchNonce) {
      setBanner('Open the one-time address printed by the BBC Pool Miner program (it is valid for about a minute).', true);
      return false;
    }
    try {
      const r = await fetch('/api/session', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ nonce: launchNonce })
      });
      let j = {};
      try { j = await r.json(); } catch (e) { /* not json */ }
      if (!r.ok || !j.token) throw new Error(j.error || ('Request failed (' + r.status + ')'));
      token = j.token;
      return true;
    } catch (e) {
      setBanner('Could not start the session: ' + e.message + ' Open a fresh address from the program.', true);
      return false;
    }
  }
  async function tick() {
    if (!token) return;
    try {
      if (busy) return;
      const st = await api('/api/state');
      if (!S && st.settings && st.settings.backend) hwTab = st.settings.backend;
      render(st);
    } catch (e) { setBanner('Lost contact with the BBC Pool Miner program: ' + e.message, true); }
  }
  applyTheme(document.documentElement.dataset.theme);
  (async () => {
    if (!await redeem()) return;
    await tick();
    setInterval(tick, 1000);
  })();
})();
