// The OMS Negative & Fuzz Suite panel of FIX Conformance. tests.js owns shared helpers.
const fuzz = {
  plan: null,
  meta: null,
  report: null,
  message: null,
  busy: null,
  filter: 'all',
  search: '',
};

const FUZZ_INPUTS = [
  'preset',
  'disruptive',
  'random-count',
  'seed',
  'replay',
  'msg-types',
  'custom-tags',
  'custom-values',
  'symbol',
  'account',
  'probe-every',
  'pace-ms',
  'reply-ms',
  'connect-ms',
  'first-seq',
  'canary',
  'stop-fail',
  'user',
  'password',
];

function forgetFuzzPlan() {
  fuzz.plan = null;
  ct('fuzz-plan').textContent = '';
  ct('fuzz-run').hidden = true;
}

function fuzzSide() {
  const role = (S.snap?.profiles || []).find((p) => p.id === testProfile())?.role;
  return role === 'acceptor' ? 'venue' : 'client';
}

function applyFuzzPresetDefaults(preset) {
  const cats = ct('fuzz-cats').querySelectorAll('input[type=checkbox]');
  const setCats = (allowed) => {
    for (const cb of cats) cb.checked = allowed.includes(cb.value);
  };
  if (preset === 'quick_smoke') {
    ct('fuzz-disruptive').checked = false;
    ct('fuzz-random-count').value = '20';
    setCats(['field_types', 'required_duplicate', 'repeating_groups', 'semantic_state', 'random_fuzz']);
  } else if (preset === 'full_matrix') {
    ct('fuzz-disruptive').checked = true;
    ct('fuzz-random-count').value = '50';
    setCats([
      'session_header',
      'field_types',
      'required_duplicate',
      'repeating_groups',
      'semantic_state',
      'random_fuzz',
    ]);
  } else if (preset === 'aggressive_fuzz') {
    ct('fuzz-disruptive').checked = true;
    ct('fuzz-random-count').value = '150';
    for (const cb of cats) cb.checked = true;
    for (const cb of ct('fuzz-strategies').querySelectorAll('input[type=checkbox]')) cb.checked = true;
  }
}

function populateFuzzMeta(data) {
  if (fuzz.meta) return;
  fuzz.meta = data;
  ct('fuzz-preset').innerHTML = data.presets
    .map((p) => `<option value="${esc(p.preset)}">${esc(p.title)}</option>`)
    .join('');
  ct('fuzz-cats').innerHTML = data.categories
    .map(
      (c) => `<label title="${esc(c.summary)}"><input type="checkbox" value="${esc(c.category)}" checked /> ${esc(c.title)}${
        c.disruptive ? ' <span class="muted">(disruptive)</span>' : ''
      }</label>`,
    )
    .join('');
  ct('fuzz-strategies').innerHTML = data.strategies
    .map(
      (s) =>
        `<label><input type="checkbox" value="${esc(s.strategy)}" checked /> ${esc(s.title)}</label>`,
    )
    .join('');
  for (const cb of ct('fuzz-cats').querySelectorAll('input[type=checkbox]')) {
    cb.addEventListener('change', () => {
      ct('fuzz-preset').value = 'custom';
      forgetFuzzPlan();
    });
  }
  for (const cb of ct('fuzz-strategies').querySelectorAll('input[type=checkbox]')) {
    cb.addEventListener('change', forgetFuzzPlan);
  }
  applyFuzzPresetDefaults('quick_smoke');
}

function syncFuzzSide() {
  const client = fuzzSide() === 'client';
  ct('fuzz-login').hidden = !client;
  ct('fuzz-canary-wrap').hidden = !client;
  ct('fuzz-wait-wrap').hidden = client;
}

function fuzzConfig() {
  const client = fuzzSide() === 'client';
  const seedRaw = ct('fuzz-seed').value.trim();
  const replayRaw = ct('fuzz-replay').value.trim();
  const categories = [...ct('fuzz-cats').querySelectorAll('input[type=checkbox]:checked')].map(
    (cb) => cb.value,
  );
  const strategies = [...ct('fuzz-strategies').querySelectorAll('input[type=checkbox]:checked')].map(
    (cb) => cb.value,
  );
  return {
    profile: testProfile(),
    preset: ct('fuzz-preset').value || 'quick_smoke',
    categories,
    allow_disruptive: ct('fuzz-disruptive').checked,
    msg_types: ct('fuzz-msg-types').value.trim(),
    random_count: Number(ct('fuzz-random-count').value) || 0,
    strategies,
    seed: seedRaw ? Number(seedRaw) : null,
    replay_case: replayRaw ? Number(replayRaw) : null,
    custom_tags: ct('fuzz-custom-tags').value.trim(),
    custom_values: ct('fuzz-custom-values').value.trim(),
    symbol: ct('fuzz-symbol').value.trim() || 'AAPL',
    account: ct('fuzz-account').value.trim(),
    probe_every: Number(ct('fuzz-probe-every').value) || 10,
    pace_ms: Number(ct('fuzz-pace-ms').value) || 0,
    reply_ms: Number(ct('fuzz-reply-ms').value) || 3000,
    connect_ms: Number(ct('fuzz-connect-ms').value) || 30000,
    first_seq: Number(ct('fuzz-first-seq').value) || 1,
    canary_order: client && ct('fuzz-canary').checked,
    stop_on_fail: ct('fuzz-stop-fail').checked,
    username: client ? ct('fuzz-user').value : '',
    password: client ? ct('fuzz-password').value : '',
  };
}

function fuzzOutcomePill(outcome) {
  const cls =
    outcome === 'Fail' ? 'sell' : outcome === 'Pass' ? 'buy' : outcome === 'Warning' ? 'warn' : '';
  return `<span class="pill ${cls}">${esc(outcome)}</span>`;
}

function renderFuzz(report) {
  fuzz.report = report;
  const summary = ct('fuzz-summary');
  const results = ct('fuzz-results');
  if (!report) {
    summary.innerHTML = '';
    results.innerHTML = '';
    return;
  }
  const h = report.health;
  const count = (o) => report.results.filter((r) => r.outcome === o).length;
  const cls = h.oms_survived ? 'buy' : 'sell';
  const headline = h.oms_survived ? 'OMS SURVIVED' : 'OMS BROKE — FAILURE DETECTED';
  summary.innerHTML = `<div class="verdict ${cls}">
    <strong>${headline}</strong>
    <div>${esc(report.profile)} (${esc(report.version)}) · ${esc(report.side)} side · Seed <span class="mono">${report.seed}</span></div>
    <div>${count('Pass')} pass · ${count('Warning')} warn · ${count('Fail')} fail · ${count('Skipped')} skipped · Probes ${h.probes_passed}/${h.probes_run} · Reconnects ${h.reconnects} · Canary: ${esc(h.canary_status)}</div>
    <div class="row" style="margin-top: var(--space-sm); flex-wrap: wrap">
      <button id="ct-fuzz-use-seed">Use seed ${report.seed}</button>
      <button id="ct-fuzz-export">Export JSON report</button>
    </div>
  </div>
  <div class="row chips" id="ct-fuzz-chips">
    ${[
      ['all', `All (${report.results.length})`],
      ['Fail', `Fail (${count('Fail')})`],
      ['Warning', `Warn (${count('Warning')})`],
      ['Pass', `Pass (${count('Pass')})`],
      ['Skipped', `Skip (${count('Skipped')})`],
    ]
      .map(
        ([key, label]) =>
          `<button class="chip ${fuzz.filter === key ? 'chosen' : ''}" data-fuzz-filter="${key}">${label}</button>`,
      )
      .join('')}
  </div>
  <input id="ct-fuzz-search" value="${esc(fuzz.search)}" placeholder="Filter cases by title, MsgType, reaction or wire bytes" style="width: 100%; margin-bottom: var(--space-sm)" />`;

  ct('fuzz-use-seed').onclick = () => {
    ct('fuzz-seed').value = String(report.seed);
    ct('fuzz').open = true;
    forgetFuzzPlan();
  };
  ct('fuzz-export').onclick = () => {
    const blob = new Blob([JSON.stringify(report, null, 2)], { type: 'application/json' });
    const a = document.createElement('a');
    a.href = URL.createObjectURL(blob);
    a.download = `fixtester-fuzz-seed-${report.seed}.json`;
    a.click();
    URL.revokeObjectURL(a.href);
  };
  ct('fuzz-chips').onclick = (e) => {
    const btn = e.target.closest('[data-fuzz-filter]');
    if (!btn) return;
    fuzz.filter = btn.dataset.fuzzFilter;
    renderFuzz(report);
  };
  ct('fuzz-search').oninput = (e) => {
    fuzz.search = e.target.value;
    renderFuzzCases(report);
  };
  renderFuzzCases(report);
}

function renderFuzzCases(report) {
  const q = fuzz.search.toLowerCase().trim();
  const filtered = report.results.filter(
    (r) =>
      (fuzz.filter === 'all' || r.outcome === fuzz.filter) &&
      (!q ||
        [r.title, r.detail, r.msg_type, r.reaction, r.reason, r.wire_sent]
          .join(' ')
          .toLowerCase()
          .includes(q)),
  );
  ct('fuzz-results').innerHTML = filtered
    .slice(0, 250)
    .map(
      (r) => `<details class="oms-case"><summary>${fuzzOutcomePill(r.outcome)} <strong>#${r.index} [${esc(r.msg_type)}] ${esc(r.title)}</strong>
      <span class="muted">${esc(r.reaction || r.reason)}</span></summary>
      <dl class="explain"><dt>Category</dt><dd>${esc(r.category)} · ${esc(r.detail)}</dd>
      <dt>Reaction</dt><dd>${esc(r.reaction || 'None')}</dd>
      <dt>Verdict</dt><dd>${esc(r.reason)}</dd></dl>
      <div class="row" style="margin-bottom: var(--space-sm)">
        <button data-fuzz-copy="${r.index}">Copy wire bytes</button>
        <button data-fuzz-replay="${r.index}">Replay this case</button>
      </div>
      <pre class="mono wrap">${r.transcript
        .map((l) => `${String(l.ms).padStart(5)} ms ${l.sent ? '->' : '<-'} ${esc(l.raw)}`)
        .join('\n')}</pre></details>`,
    )
    .join('');
}

ct('fuzz-results').addEventListener('click', (e) => {
  const copyBtn = e.target.closest('[data-fuzz-copy]');
  if (copyBtn && fuzz.report) {
    const item = fuzz.report.results.find((r) => r.index === Number(copyBtn.dataset.fuzzCopy));
    if (item && navigator.clipboard) navigator.clipboard.writeText(item.wire_sent);
    toast('Copied wire payload');
    return;
  }
  const replayBtn = e.target.closest('[data-fuzz-replay]');
  if (replayBtn && fuzz.report) {
    ct('fuzz-seed').value = String(fuzz.report.seed);
    ct('fuzz-replay').value = replayBtn.dataset.fuzzReplay;
    ct('fuzz').open = true;
    forgetFuzzPlan();
    toast(`Prepared replay for case #${replayBtn.dataset.fuzzReplay}`);
  }
});

async function refreshFuzz(status) {
  ct('fuzz-run').disabled = ct('fuzz-preview').disabled = status.busy;
  if (fuzz.message !== status.message || fuzz.busy !== status.busy) {
    const data = await api('/api/tests/fuzz');
    fuzz.message = status.message;
    fuzz.busy = status.busy;
    populateFuzzMeta(data);
    renderFuzz(data.report);
  }
  syncFuzzSide();
}

for (const name of FUZZ_INPUTS) {
  const el = ct('fuzz-' + name);
  if (el) el.addEventListener('input', forgetFuzzPlan);
}
ct('fuzz-preset').addEventListener('change', () => {
  applyFuzzPresetDefaults(ct('fuzz-preset').value);
  forgetFuzzPlan();
});
ct('profile').addEventListener('input', () => {
  forgetFuzzPlan();
  syncFuzzSide();
});

ct('fuzz-preview').onclick = testAction(async () => {
  forgetFuzzPlan();
  const config = fuzzConfig();
  const p = await api('/api/tests/fuzz/preview', { method: 'POST', body: JSON.stringify(config) });
  fuzz.plan = { ...config, seed: p.seed, target: p.target };
  const cats = p.category_counts.map(([name, n]) => `  ${name}: ${n}`).join('\n');
  const samples = p.sample_cases
    .slice(0, 6)
    .map((s) => `#${s.index} [${s.msg_type}] ${s.title}\n  ${s.sample}`)
    .join('\n');
  ct('fuzz-plan').textContent =
    `${p.disruptive_cases ? `DISRUPTIVE · ${p.disruptive_cases} wire/session cases · dedicated test session only\n` : ''}${p.target}\n` +
    `${p.total_cases} total cases · Seed ${p.seed}\n${cats}\n\nSamples:\n${samples}`;
  ct('fuzz-run').hidden = false;
});

ct('fuzz-run').onclick = testAction(async () => {
  const plan = fuzz.plan;
  forgetFuzzPlan();
  if (plan) await testsCommand('fuzz', plan);
});
