const ct = (id) => $('ct-' + id);
const tests = {
  generation: -1,
  tab: 'findings',
  result: null,
  focus: null,
  plan: null,
  selected: null,
  base: null,
};
const testLabel = (s) => (s === 'Skipped' ? 'Untested' : s.replaceAll('_', ' '));
const testPill = (s) =>
  `<span class="pill ${s === 'Fail' ? 'sell' : s === 'Pass' ? 'buy' : s === 'Skipped' ? '' : 'warn'}">${esc(testLabel(s))}</span>`;
const testAction = (fn) => async () => {
  try {
    await fn();
  } catch (e) {
    toast(e.message, true);
  }
};

function forgetPlan() {
  tests.plan = null;
  ct('plan').textContent = '';
  ct('run').hidden = true;
}
function testProfiles() {
  const choices = (S.snap?.profiles || [])
    .map((p) => `<option value="${p.id}">${esc(p.name)} · ${esc(p.phase)}</option>`)
    .join('');
  if (tests.profiles === choices) return;
  tests.profiles = choices;
  const prior = ct('profile').value || S.selectedProfile;
  ct('profile').innerHTML = choices || '<option value="">No saved sessions</option>';
  if (prior && [...ct('profile').options].some((o) => o.value == prior)) ct('profile').value = prior;
  forgetPlan();
}
async function refreshTests() {
  if (tests.fetching) return;
  tests.fetching = true;
  try {
    testProfiles();
    const status = await api('/api/tests');
    ct('status').textContent = status.message;
    ct('comparison').textContent = status.comparison;
    ct('stop').hidden = !status.busy;
    await refreshOms(status);
    for (const id of ['history', 'live', 'import', 'preview', 'run', 'clear', 'replay'])
      ct(id).disabled = status.busy;
    if (status.generation !== tests.generation) {
      const data = await api('/api/tests/results');
      tests.generation = data.generation;
      tests.result = data.results;
      tests.selected = tests.base = null;
      if (tests.result && !tests.result.rows.some((row) => row.id === tests.focus)) tests.focus = null;
      tests.highlight = null;
      tests.more = 150;
      tests.detailRequest = (tests.detailRequest || 0) + 1;
      for (const id of ['explain', 'links', 'inspect']) ct(id).replaceChildren();
      if (!ct('case').options.length)
        ct('case').innerHTML = data.catalogue
          .filter((s) => s.mode !== 'Observe')
          .map(
            (s) =>
              `<option value="${s.scenario}">${s.mode === 'Isolated' ? 'Isolated · ' : ''}${testLabel(s.scenario)}</option>`,
          )
          .join('');
      const r = tests.result;
      ct('overview').innerHTML = r
        ? `<strong>${r.source} · ${r.version}</strong> · ${r.rows.length} events · ${r.end_ms} ms<br>
        ${r.cases.filter((c) => c.outcome === 'Fail').length} failed · ${r.cases.filter((c) => c.outcome === 'Skipped').length} untested · ${r.reply_ms} ms reply policy
        ${r.limits.map((v) => `<div class="danger-text">${esc(v)}</div>`).join('')}
        <details><summary>Analysis details</summary><div class="wrap mono">FIXReagent ${r.revision}<br>Dictionary ${esc(r.digest)}</div></details>`
        : 'Analyze a saved session, import a recording or observe a running connection. These actions send no FIX messages.';
      renderTests();
      if (r && tests.focus && r.rows.some((row) => row.id === tests.focus)) {
        tests.tab = 'events';
        renderTests();
        inspectTest(tests.focus);
        tests.focus = null;
      }
    }
    ct('baseline').disabled = ct('save').disabled = ct('replay').disabled = status.busy || !tests.result;
  } catch (e) {
    ct('status').textContent = e.message;
  } finally {
    tests.fetching = false;
  }
}
function renderTests() {
  const r = tests.result,
    tab = tests.tab,
    q = ct('search').value.toLowerCase().trim();
  document
    .querySelectorAll('#ct-tabs button')
    .forEach((b) => b.classList.toggle('chosen', b.dataset.tab === tab));
  const list = ct('list');
  list.replaceChildren();
  if (!r) return;
  let count = 0;
  function item(outcome, label, extra, click) {
    if (![label, extra, testLabel(outcome)].join(' ').toLowerCase().includes(q) || ++count > tests.more)
      return;
    const b = document.createElement('button');
    b.className = 'rule';
    b.innerHTML = `${outcome ? testPill(outcome) : ''}<strong>${esc(label)}</strong><span class="muted">${esc(extra)}</span>`;
    b.onclick = () => {
      list.querySelector('.chosen')?.classList.remove('chosen');
      b.classList.add('chosen');
      click();
    };
    list.append(b);
  }
  if (tab === 'events') {
    for (const row of r.rows)
      item(
        '',
        `#${row.id} · ${row.ms} ms · ${row.flow}`,
        `${row.kind ? '35=' + row.kind + ' 34=' + row.seq : ''} ${row.request ? '112=' + row.request : ''} · tags ${row.tags.join(' ')}`,
        () => inspectTest(row.id),
      );
  } else {
    for (const c of r.cases) {
      if (tab === 'findings' && ['Pass', 'Skipped'].includes(c.outcome)) continue;
      if (tab === 'untested' && !['Skipped', 'Inconclusive'].includes(c.outcome)) continue;
      item(c.outcome, testLabel(c.spec.scenario), c.suggested ? 'Suggested test' : c.spec.mode, () =>
        showCase(c),
      );
    }
    if (tab === 'findings') {
      list.insertAdjacentHTML('beforeend', '<h4>Diagnostics · both directions</h4>');
      for (const { finding: f, events } of r.checks)
        item(
          f.outcome,
          f.rule,
          `${f.source} ${f.tag ? '· tag ' + f.tag : ''} · #${events.join(', #')}`,
          () => {
            explain(`${f.rule} · ${f.source}\nExpected ${f.expected}\nObserved ${f.observed}`, events, f.tag);
          },
        );
    }
  }
  if (!count)
    list.insertAdjacentHTML(
      'beforeend',
      '<p class="muted">No matching results. Open Coverage to see every scenario.</p>',
    );
  if (count > tests.more) {
    const more = document.createElement('button');
    more.textContent = 'Show more';
    more.onclick = () => {
      tests.more += 150;
      renderTests();
    };
    list.append(more);
  }
}
function showCase(c) {
  const s = c.spec;
  const evidence = c.evidence.filter((e) => e.outcome === c.outcome);
  const ids = [...new Set(evidence.flatMap((e) => e.events))];
  explain(
    `${testLabel(s.scenario)} · ${s.reference}\nGiven ${s.given}\nExpected ${s.expect}\nObserved ${[...new Set(evidence.map((e) => e.reason))].join(' · ') || 'No evidence'}`,
    ids,
    s.scenario === 'test_request' ? 112 : null,
  );
  if (s.mode !== 'Observe') {
    const b = document.createElement('button');
    b.textContent = s.mode === 'Isolated' ? 'Prepare isolated test' : 'Prepare active test';
    b.onclick = () => {
      forgetPlan();
      ct('active').open = true;
      ct('case').value = s.scenario;
      ct('preview').focus();
    };
    ct('links').append(b);
  }
}
function explain(text, ids, tag) {
  ct('explain').textContent = text;
  ct('links').replaceChildren();
  ct('inspect').replaceChildren();
  tests.highlight = tag;
  tests.base = null;
  const rows = tests.result.rows;
  const linked = new Set(ids);
  tests.detailRequest++;
  const first = rows.findIndex((e) => linked.has(e.id));
  if (first < 0) return;
  const request = rows[first];
  const context = rows.filter(
    (e, i) =>
      linked.has(e.id) ||
      Math.abs(i - first) <= 3 ||
      (tag === 112 &&
        e.kind === '0' &&
        e.session === request.session &&
        e.connection === request.connection &&
        e.ms >= request.ms &&
        e.ms - request.ms <= tests.result.reply_ms),
  );
  for (const e of context) {
    const b = document.createElement('button');
    b.className = 'rule mono';
    b.textContent = `${linked.has(e.id) ? 'Evidence' : 'Context'} #${e.id} +${e.ms} ms ${e.flow} ${e.kind ? '35=' + e.kind : ''} ${e.request ? '112=' + e.request : ''}`;
    b.onclick = () => inspectTest(e.id);
    ct('links').append(b);
  }
  inspectTest(rows[first].id);
}
async function inspectTest(id, reveal = false) {
  const request = ++tests.detailRequest;
  const row = tests.result.rows.find((e) => e.id === id);
  tests.selected = id;
  const node = ct('inspect');
  node.innerHTML = `<hr><strong>#${id} · ${esc(row.flow)} · +${row.ms} ms</strong><div class="muted wrap">${esc(row.session)} / ${row.connection} · UTC ms ${row.utc_ms ?? 'unknown'}</div>`;
  const query = new URLSearchParams({ id, generation: tests.generation, reveal });
  if (tests.base !== null) query.set('base', tests.base);
  try {
    const d = await api('/api/tests/detail?' + query);
    if (request !== tests.detailRequest) return;
    node.insertAdjacentHTML(
      'beforeend',
      `<div class="row"><button id="ct-pin">Compare from #${id}</button><button id="ct-reveal">${reveal ? 'Mask values' : 'Reveal original'}</button></div>
      <h4>Fields</h4><table>${d.fields.map((f) => `<tr class="${f.tag === tests.highlight ? 'important' : ''}"><td>${f.tag}</td><td>${esc(f.name)}</td><td class="mono">${esc(f.value)}</td></tr>`).join('')}</table>
      <h4>Raw · ${reveal ? 'escaped bytes' : 'masked'}</h4><pre>${esc(d.raw)}</pre>
      ${tests.base !== null ? `<h4>Diff from #${tests.base}</h4>${d.diff.map((v) => esc(v.kind) + ' ' + (v.tag ?? '')).join(' · ') || 'No differences'}` : ''}`,
    );
    ct('pin').onclick = () => {
      tests.base = id;
      inspectTest(id);
    };
    ct('reveal').onclick = () => inspectTest(id, !reveal);
  } catch (e) {
    if (request === tests.detailRequest) node.append(e.message);
  }
}
async function testsCommand(op, extra = {}) {
  await api('/api/tests', { method: 'POST', body: JSON.stringify({ op, ...extra }) });
  await refreshTests();
}
const testProfile = () => Number(ct('profile').value);
ct('history').onclick = testAction(() => testsCommand('history', { profile: testProfile() }));
ct('live').onclick = testAction(() => testsCommand('observe', { profile: testProfile() }));
$('tests-history').onclick = testAction(async () => {
  setView('tests');
  ct('profile').value = S.selectedProfile;
  tests.focus = S.selectedEntry;
  await testsCommand('history', { profile: S.selectedProfile, focus: S.selectedEntry });
});
for (const op of ['stop', 'clear', 'replay', 'baseline'])
  ct(op).onclick = testAction(() => testsCommand(op, { generation: tests.generation }));
ct('import').onclick = () => ct('file').click();
ct('file').onchange = testAction(async () => {
  const file = ct('file').files[0];
  ct('file').value = '';
  if (!file) return;
  await api('/api/tests/import/' + ct('version').value, {
    method: 'POST',
    body: file,
    headers: { 'Content-Type': 'application/octet-stream' },
  });
  await refreshTests();
});
ct('save').onclick = () => {
  location.href = '/api/tests/recording?generation=' + tests.generation;
};
ct('search').oninput = renderTests;
for (const b of document.querySelectorAll('#ct-tabs button'))
  b.onclick = () => {
    tests.tab = b.dataset.tab;
    tests.more = 150;
    renderTests();
  };
for (const name of ['profile', 'case', 'ms']) ct(name).oninput = forgetPlan;
ct('preview').onclick = testAction(async () => {
  forgetPlan();
  const profile = testProfile(),
    scenario = ct('case').value,
    reply_ms = Number(ct('ms').value);
  const p = await api('/api/tests/preview?' + new URLSearchParams({ profile, scenario, reply_ms }));
  if (testProfile() !== profile || ct('case').value !== scenario || Number(ct('ms').value) !== reply_ms)
    return;
  tests.plan = { profile, scenario, reply_ms, target: p.target };
  ct('plan').textContent =
    `${p.isolated ? 'DISRUPTIVE · isolated session only\n' : ''}${p.target}\nTemplates · time and IDs refresh at start\n${p.frames.join('\n')}`;
  ct('run').hidden = false;
});
ct('run').onclick = testAction(async () => {
  const plan = tests.plan;
  forgetPlan();
  if (plan) await testsCommand('run', plan);
});
function omsProfiles() {
  const list = S.snap?.profiles || [];
  const options = (role) =>
    list
      .filter((p) => p.role === role)
      .map((p) => `<option value="${p.id}">${esc(p.name)} · ${esc(p.phase)}</option>`)
      .join('') || `<option value="">No ${role.toLowerCase()} sessions</option>`;
  const key = list.map((p) => `${p.id}${p.role}${p.name}${p.phase}`).join();
  if (tests.omsProfiles === key) return;
  tests.omsProfiles = key;
  for (const [id, role] of [
    ['oms-client', 'Initiator'],
    ['oms-venue', 'Acceptor'],
  ]) {
    const prior = ct(id).value;
    ct(id).innerHTML = options(role);
    if (prior && [...ct(id).options].some((o) => o.value === prior)) ct(id).value = prior;
  }
}
function renderOms(report) {
  ct('oms-summary').textContent = report
    ? `${report.client} (${report.client_version}) → OMS → ${report.venue} (${report.venue_version}) · ` +
      ['Pass', 'Fail', 'Inconclusive', 'Skipped']
        .map((o) => `${report.results.filter((r) => r.outcome === o).length} ${testLabel(o).toLowerCase()}`)
        .join(' · ')
    : '';
  ct('oms-results').innerHTML = (report?.results || [])
    .map(
      (r) => `<details class="oms-case"><summary>${testPill(r.outcome)} <strong>${esc(r.title)}</strong>
      <span class="muted">${esc(r.reason)}</span></summary>
      ${r.notes.map((n) => `<div class="warn-box">${esc(n)}</div>`).join('')}
      <pre class="mono wrap">${r.transcript
        .map((l) => `${String(l.ms).padStart(5)} ms ${l.leg.padEnd(6)} ${l.sent ? '→' : '←'} ${esc(l.raw)}`)
        .join('\n')}</pre></details>`,
    )
    .join('');
}
async function refreshOms(status) {
  omsProfiles();
  ct('oms-run').disabled = status.busy;
  if (tests.omsMessage === status.message && tests.omsBusy === status.busy) return;
  tests.omsMessage = status.message;
  tests.omsBusy = status.busy;
  const data = await api('/api/tests/oms');
  if (!ct('oms-case').options.length)
    ct('oms-case').innerHTML =
      '<option value="">All scenarios</option>' +
      data.catalogue.map((s) => `<option value="${s.scenario}">${esc(s.title)}</option>`).join('');
  renderOms(data.report);
}
ct('oms-run').onclick = testAction(async () => {
  const only = ct('oms-case').value || null;
  await testsCommand('suite', {
    client: Number(ct('oms-client').value),
    venue: Number(ct('oms-venue').value),
    symbol: ct('oms-symbol').value,
    side: ct('oms-side').value,
    qty: Number(ct('oms-qty').value),
    price: ct('oms-price').value,
    extra: ct('oms-extra').value,
    reply_ms: Number(ct('oms-ms').value),
    only,
  });
});
setInterval(() => {
  if (S.view === 'tests') refreshTests();
}, 600);
