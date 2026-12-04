(() => {
const $ = s => document.querySelector(s);
const MOCK = new URLSearchParams(location.search).has('mock');
$('#token').value = localStorage.getItem('gw_admin') || '';
const fmt = (n, d = 2) => Number(n).toLocaleString(undefined, { maximumFractionDigits: d });
const esc = s => String(s ?? '').replace(/[&<>"]/g, c => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;' }[c]));

// Mock mode (?mock=1): deterministic data in the shape of the /admin responses.
function mock(path) {
  const models = ['fast', 'smart', 'embed-small'], keys = ['team-search', 'team-support', 'ci-bot'], provs = ['openai', 'anthropic', 'groq', 'mock'];
  if (path.startsWith('/admin/usage')) {
    const g = new URLSearchParams(path.split('?')[1]).get('group_by');
    const names = g === 'model' ? models : g === 'provider' ? provs : keys;
    return { group_by: g, rows: names.map((n, i) => ({ name: n, requests: 12000 - i * 3100, input_tokens: 900000 - i * 200000, output_tokens: 410000 - i * 90000, cost_usd: 42.5 - i * 11.3, errors: 20 + i * 15, cache_hits: 3000 - i * 700, p50_ms: 240 + i * 60, p95_ms: 610 + i * 140 })) };
  }
  if (path.startsWith('/admin/requests')) {
    const now = Date.now(), rows = [];
    for (let i = 0; i < 12; i++) rows.push({ ts: new Date(now - i * 7000).toISOString(), key: keys[i % 3], model: models[i % 3], provider: provs[i % 4], status: i === 4 ? 429 : i === 9 ? 502 : 200, latency_ms: 180 + (i * 37) % 400, cache: ['miss', 'hit', 'semantic', 'miss'][i % 4], cost_usd: 0.0004 * (i + 1), prompt: i % 3 === 0 ? 'Summarise the ticket from [EMAIL] about card [CARD]' : 'Translate the following paragraph to French' });
    return { rows };
  }
  if (path.startsWith('/admin/health')) return { providers: provs.map((p, i) => ({ name: p, breaker: i === 2 ? 'half_open' : 'closed', ewma_ttft_ms: 120 + i * 45, error_rate: i === 2 ? 0.07 : 0.004 })) };
  return {};
}

async function api(path) {
  if (MOCK) return mock(path);
  const r = await fetch(path, { headers: { Authorization: 'Bearer ' + $('#token').value } });
  if (!r.ok) throw new Error(path + ' ' + r.status);
  return r.json();
}
const rowsOf = d => d.rows || d.data || d.items || (Array.isArray(d) ? d : []);

function bars(el, rows, key) {
  const max = Math.max(...rows.map(r => r[key]), 1e-9);
  $(el).innerHTML = rows.map(r => `<div class="bar"><span class="n">${esc(r.name)}</span><span class="t"><span class="f" style="display:block;width:${(r[key] / max * 100).toFixed(1)}%"></span></span><span class="x">$${fmt(r[key])}</span></div>`).join('');
}
function line(rows) {
  const W = 600, H = 200, p = 28, max = Math.max(...rows.map(r => r.requests), 1);
  const bw = (W - 2 * p) / Math.max(rows.length, 1);
  $('#chart-req').innerHTML = rows.length === 0 ? '<text x="200" y="100">no data in range</text>'
    : `<text x="4" y="12">${fmt(max, 0)}</text><text x="4" y="${H - p}">0</text>`
    + rows.map((r, i) => `<rect x="${p + i * bw + 1}" y="${H - p - r.requests / max * (H - 2 * p)}" width="${Math.max(bw - 2, 1)}" height="${r.requests / max * (H - 2 * p)}" fill="#5b9dff"/>`
      + (i % Math.ceil(rows.length / 6) ? '' : `<text x="${p + i * bw}" y="${H - 8}">${esc(r.label)}</text>`)).join('');
}

async function load() {
  localStorage.setItem('gw_admin', $('#token').value);
  const to = Math.floor(Date.now() / 1000), from = to - +$('#range').value, rq = `from=${from}&to=${to}`;
  try {
    const [byModel, byKey, reqs, health] = await Promise.all([
      api(`/admin/usage?group_by=model&${rq}`), api(`/admin/usage?group_by=key&${rq}`),
      api('/admin/requests?limit=25'), api('/admin/health/providers')]);
    const m = rowsOf(byModel), k = rowsOf(byKey);
    const total = f => m.reduce((a, r) => a + (r[f] || 0), 0);
    const reqN = total('requests'), hits = total('cache_hits'), errs = total('errors');
    const p50 = m.reduce((a, r) => a + (r.p50_ms || 0) * r.requests, 0) / Math.max(reqN, 1);
    const p95 = Math.max(0, ...m.map(r => r.p95_ms || 0));
    $('#cards').innerHTML = [['Requests', fmt(reqN, 0)], ['Cost', '$' + fmt(total('cost_usd'))], ['Latency p50', fmt(p50, 0) + ' ms'], ['Latency p95', fmt(p95, 0) + ' ms'],
      ['Cache hit rate', fmt(hits / Math.max(reqN, 1) * 100, 1) + '%'], ['Error rate', fmt(errs / Math.max(reqN, 1) * 100, 2) + '%']]
      .map(([l, v]) => `<div class="card"><div class="v">${v}</div><div class="l">${l}</div></div>`).join('');
    bars('#bars-model', m, 'cost_usd'); bars('#bars-key', k, 'cost_usd');
    let series = [];
    try { series = rowsOf(await api(`/admin/usage?group_by=time&bucket=${Math.max(60, Math.floor((to - from) / 48))}&${rq}`)); } catch (_) {}
    if (MOCK && series.length < 2) series = Array.from({ length: 24 }, (_, i) => ({ requests: Math.round(reqN / 24 * (0.6 + 0.5 * Math.sin(i / 3 + 1))), bucket: i + 'h' }));
    series = series.map(r => ({ requests: r.requests, label: String(r.bucket ?? r.name ?? '') }));
    line(series);
    const hp = health.providers || rowsOf(health);
    $('#providers tbody').innerHTML = hp.map(p => `<tr><td>${esc(p.name)}</td><td class="s-${esc(p.breaker || p.state)}">${esc(p.breaker || p.state)}</td><td>${fmt(p.ewma_ttft_ms ?? 0, 0)} ms</td><td>${fmt((p.error_rate ?? 0) * 100, 2)}%</td></tr>`).join('');
    $('#requests tbody').innerHTML = rowsOf(reqs).map(r => `<tr><td>${esc(new Date(r.ts).toLocaleTimeString())}</td><td>${esc(r.key)}</td><td>${esc(r.model)}</td><td>${esc(r.provider)}</td><td class="${r.status < 400 ? 's-2xx' : 's-err'}">${r.status}</td><td>${fmt(r.latency_ms, 0)} ms</td><td>${esc(r.cache)}</td><td>$${fmt(r.cost_usd, 5)}</td><td class="p">${esc(r.prompt)}</td></tr>`).join('');
    $('#mode').textContent = MOCK ? 'mock data' : 'live';
  } catch (e) { $('#mode').textContent = 'error: ' + e.message; }
}
$('#refresh').onclick = load; $('#range').onchange = load;
load(); setInterval(load, 15000);
})();
