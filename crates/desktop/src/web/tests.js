const ct = (id) => $('ct-' + id);
const tests = {
  generation: -1,
  tab: 'findings',
  result: null,
  focus: null,
  plan: null,
  selected: null,
  base: null,
  private: false,
  open: null,
  focusProblem: null,
  all: {},
  sev: 'all',
  dir: 'all',
  kind: 'all',
  byMessage: new Map(),
};
const SEVERITY = {
  MustFix: ['Must fix', 'sell'],
  CouldNotCheck: ['Could not check', 'warn'],
  Note: ['Note', 'rx'],
};
const sevPill = (s) => `<span class="pill ${SEVERITY[s][1]}">${SEVERITY[s][0]}</span>`;
const dirLabel = (d) => ({ Sent: 'We sent', Received: 'Peer sent' })[d] || 'Direction unknown';
const plural = (n, word) => `${n} ${word}${n === 1 ? '' : 's'}`;
const testRow = (id) => tests.result.rows.find((e) => e.id === id);
function verdictHtml(r) {
  const s = r.summary;
  const cls = { MustFix: 'sell', CouldNotCheck: 'warn' }[s.level] || 'buy';
  return `<div class="verdict ${cls}"><strong>${esc(s.headline)}</strong><div>${esc(s.detail)}</div>
    ${s.fix_first ? '<div>Start with <b>Fix first</b>: later results can depend on it.</div>' : ''}</div>`;
}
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
    await refreshFaults(status);
    await refreshFuzz(status);
    for (const id of ['history', 'dma-history', 'oms-analyze', 'live', 'import', 'preview', 'run', 'clear', 'replay'])
      ct(id).disabled = status.busy;
    if (status.generation !== tests.generation) {
      const data = await api('/api/tests/results');
      tests.generation = data.generation;
      tests.result = data.results;
      ct('custom-tags').value = tests.result?.custom_tags || '';
      ct('replay-error').textContent = '';
      tests.selected = tests.base = tests.open = tests.focusProblem = null;
      tests.all = {};
      tests.kind = 'all';
      tests.byMessage = new Map();
      (tests.result?.problems || []).forEach((p, i) => {
        for (const h of p.hits) tests.byMessage.set(h.id, [...(tests.byMessage.get(h.id) || []), i]);
      });
      if (tests.result && !tests.result.rows.some((row) => row.id === tests.focus)) tests.focus = null;
      tests.highlight = null;
      tests.more = 150;
      tests.detailRequest = (tests.detailRequest || 0) + 1;
      for (const id of ['explain', 'links', 'inspect']) ct(id).replaceChildren();
      if (!ct('case').options.length)
        ct('case').innerHTML =
          '<option value="all_safe">All safe scenarios</option>' +
          '<option value="all">Isolated · All scenarios (incl. disruptive)</option>' +
          data.catalogue
            .filter((s) => s.mode !== 'Observe')
            .map(
              (s) =>
                `<option value="${s.scenario}">${s.mode === 'Isolated' ? 'Isolated · ' : ''}${testLabel(s.scenario)}</option>`,
            )
            .join('');
      const r = tests.result;
      ct('overview').innerHTML = r
        ? `${verdictHtml(r)}<strong>${r.source} · ${r.version}</strong> · ${r.rows.length} events · ${r.end_ms} ms<br>
        ${r.cases.filter((c) => c.outcome === 'Skipped').length} scenarios untested · ${r.reply_ms} ms reply policy
        ${r.custom_tags ? `<div>Allowed tags and values · ${esc(r.custom_tags)}</div>` : ''}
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
    ct('strict').disabled = ct('custom-tags').disabled = ct('baseline').disabled = ct('save').disabled = ct('replay').disabled =
      status.busy || !tests.result;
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
        () => {
          tests.focusProblem = tests.highlight = null;
          inspectTest(row.id);
        },
      );
  } else if (tab === 'findings') {
    renderProblems(list, q);
    return;
  } else {
    for (const c of r.cases) {
      if (tab === 'untested' && !['Skipped', 'Inconclusive'].includes(c.outcome)) continue;
      item(c.outcome, testLabel(c.spec.scenario), c.suggested ? 'Suggested test' : c.spec.mode, () =>
        showCase(c),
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
function renderProblems(list, q) {
  const r = tests.result;
  const chip = (key, value, label) =>
    `<button class="chip ${tests[key] === value ? 'chosen' : ''}" data-filter="${key}" data-value="${value}">${label}</button>`;
  const count = (s) => r.problems.filter((p) => p.severity === s).length;
  let html = `<div class="row chips">${chip('sev', 'all', 'All')}${Object.entries(SEVERITY)
    .map(([s, [label]]) => chip('sev', s, `${label} ${count(s)}`))
    .join('')}<span class="muted">|</span>${chip('dir', 'all', 'Both directions')}${chip('dir', 'Sent', 'We sent')}${chip('dir', 'Received', 'Peer sent')}</div>`;
  const types = new Map();
  for (const p of r.problems) types.set(p.kind, [p.message, (types.get(p.kind)?.[1] || 0) + 1]);
  if (types.size > 1)
    html += `<div class="row chips">${chip('kind', 'all', 'All types')}${[...types]
      .sort((a, b) => a[1][0].localeCompare(b[1][0]))
      .map(([kind, [label, n]]) => chip('kind', esc(kind), `${esc(label)} ${n}`))
      .join('')}</div>`;
  const shown = r.problems
    .map((p, i) => [p, i])
    .filter(
      ([p]) =>
        (tests.sev === 'all' || p.severity === tests.sev) &&
        (tests.dir === 'all' || p.direction === tests.dir) &&
        (tests.kind === 'all' || p.kind === tests.kind) &&
        (!q || [p.title, p.rule, p.tag, p.severity, ...p.hits.map((h) => '#' + h.id)].join(' ').toLowerCase().includes(q)),
    );
  for (const [s, [label]] of Object.entries(SEVERITY)) {
    const group = shown.filter(([p]) => p.severity === s);
    if (group.length) html += `<h4>${label}</h4>${group.map(([p, i]) => problemCard(p, i)).join('')}`;
  }
  if (!shown.length)
    html += `<p class="muted">${r.problems.length ? 'No problems match these filters.' : 'No problems found. Open Coverage to see every scenario.'}</p>`;
  list.innerHTML = html;
}
function problemCard(p, i) {
  const open = tests.open === i;
  const first = p.hits.length ? testRow(p.hits[0].id) : null,
    last = p.hits.length ? testRow(p.hits.at(-1).id) : null;
  const limit = tests.all[i] ? p.hits.length : 5;
  const hidden = tests.private && !p.public;
  const rows = p.hits
    .slice(0, limit)
    .map((h) => {
      const row = testRow(h.id);
      if (!row) return '';
      const more = (tests.byMessage.get(h.id) || []).length - 1;
      return `<tr class="pick ${tests.selected === h.id && tests.focusProblem === i ? 'chosen' : ''}" data-msg="${h.id}" data-problem="${i}">
        <td class="mono">#${h.id}</td><td class="mono">${row.time}</td><td>${dirLabel(row.direction)}</td><td class="mono">${row.kind ? '35=' + esc(row.kind) : esc(row.flow)}</td><td class="mono">${esc(row.seq)}</td>
        <td class="mono">${hidden ? '🔒 hidden' : esc(h.observed)}${more > 0 ? ` <span class="pill">+${plural(more, 'other problem')}</span>` : ''}</td></tr>`;
    })
    .join('');
  return `<div class="problem ${open ? 'open' : ''}">
    <button class="problem-head" data-open="${i}">
      <div class="row">${sevPill(p.severity)}${p.fix_first ? '<span class="pill sell">Fix first</span>' : ''}<span class="muted">${p.area} · ${dirLabel(p.direction)}</span><span class="count">${plural(p.hits.length, 'message')}</span></div>
      <div class="title">${esc(p.title)}</div>
      ${first ? `<div class="muted">First #${first.id} at ${first.time}${p.hits.length > 1 && last ? ` · last #${last.id} at ${last.time}` : ''}</div>` : ''}
    </button>
    ${
      open
        ? `<div class="problem-body">
      <dl class="explain"><dt>What this means</dt><dd>${esc(p.what)}</dd><dt>Why it matters</dt><dd>${esc(p.why)}</dd><dt>How to fix</dt><dd>${esc(p.fix)}</dd><dt>Rule</dt><dd class="mono muted">${esc(p.rule)}</dd></dl>
      ${exceptionButton(p, i)}
      <strong>Messages with this problem</strong> <span class="muted">· select one to see its fields</span>
      <table class="hits"><tr><th>Msg</th><th>Time</th><th>Direction</th><th>Type</th><th>Seq (34)</th><th>Observed</th></tr>${rows}</table>
      ${p.hits.length > limit ? `<button class="link" data-all="${i}">Show all ${p.hits.length} messages</button>` : ''}
    </div>`
        : ''
    }</div>`;
}
function exceptionButton(p, i) {
  if (!['field.version', 'field.disallowed', 'field.venue'].includes(p.rule) ||
      !p.tag || !/^[A-Za-z0-9]+$/.test(p.kind)) return '';
  const item = `${p.kind}:${p.tag}`;
  const remove = tests.result.custom_tags.split(',').some((v) => v.trim() === item);
  return `<div><button data-exception="${i}">${remove ? 'Remove' : 'Treat as note'} ${esc(item)} · Replay offline</button></div>`;
}
function selectProblemMessage(i, id) {
  tests.open = i;
  tests.focusProblem = i;
  tests.selected = id;
  const p = tests.result.problems[i];
  ct('explain').textContent = '';
  ct('links').replaceChildren();
  tests.highlight = p.tag;
  tests.base = null;
  renderTests();
  inspectTest(id);
}
ct('list').addEventListener('click', (e) => {
  const t = e.target.closest('[data-open],[data-msg],[data-all],[data-filter],[data-exception]');
  if (!t) return;
  const d = t.dataset;
  if (d.exception !== undefined) {
    if (ct('replay').disabled) return;
    const p = tests.result.problems[d.exception];
    const item = `${p.kind}:${p.tag}`;
    const entries = ct('custom-tags').value.split(',').map((v) => v.trim()).filter(Boolean);
    const keep = entries.filter((v) => v !== item);
    if (!tests.result.custom_tags.split(',').some((v) => v.trim() === item)) keep.push(item);
    replayTests(keep.join(', '));
  } else if (d.filter) {
    tests[d.filter] = d.value;
    renderTests();
  } else if (d.all) {
    tests.all[d.all] = true;
    renderTests();
  } else if (d.msg) selectProblemMessage(Number(d.problem), Number(d.msg));
  else if (Number(d.open) === tests.open) {
    tests.open = null;
    renderTests();
  } else selectProblemMessage(Number(d.open), tests.result.problems[d.open].hits[0].id);
});
ct('private').onchange = () => {
  tests.private = ct('private').checked;
  if (tests.result) renderTests();
  if (tests.selected !== null) inspectTest(tests.selected);
};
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
  tests.focusProblem = null;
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
async function inspectTest(id, original = false) {
  const request = ++tests.detailRequest;
  const r = tests.result;
  const row = testRow(id);
  tests.selected = id;
  const node = ct('inspect');
  node.innerHTML = `<hr><strong>Message #${id}${row.kind ? ' · 35=' + esc(row.kind) : ''} · ${dirLabel(row.direction)}${row.seq ? ' · 34=' + esc(row.seq) : ''} · ${row.time}</strong><div class="muted wrap">${esc(row.flow)} · ${esc(row.session)} / ${row.connection} · +${row.ms} ms</div>`;
  const view = tests.private ? 'private' : original ? 'original' : 'full';
  const query = new URLSearchParams({ id, generation: tests.generation, view });
  if (tests.base !== null) query.set('base', tests.base);
  try {
    const d = await api('/api/tests/detail?' + query);
    if (request !== tests.detailRequest) return;
    const mine = (tests.byMessage.get(id) || []).map((i) => [i, r.problems[i]]);
    const bad = new Map();
    for (const [, p] of mine) if (p.tag != null && !bad.has(p.tag)) bad.set(p.tag, p);
    if (tests.highlight != null && !bad.has(tests.highlight)) bad.set(tests.highlight, null);
    const fieldRow = (tag, name, value, p) =>
      `<tr class="${!bad.has(tag) ? '' : p && p.severity !== 'MustFix' ? 'bad warn' : 'bad'}"><td>${tag}</td><td class="name">${esc(name)}</td><td class="mono">${value}${p ? `<div class="why">⚠ ${esc(p.title)}</div>` : ''}</td></tr>`;
    const rows = d.fields.map((f) => fieldRow(f.tag, f.name, esc(f.value), bad.get(f.tag)));
    for (const [tag, p] of bad)
      if (p && !d.fields.some((f) => f.tag === tag))
        rows.splice(Math.max(rows.length - 1, 0), 0, fieldRow(tag, '', '<span class="why">Missing</span>', p));
    const raw = original
      ? esc(d.raw)
      : d.raw
          .split('|')
          .filter(Boolean)
          .map((part) => (bad.has(Number(part.split('=')[0])) ? `<mark>${esc(part)}|</mark>` : `${esc(part)}|`))
          .join('');
    const others = mine.filter(([i]) => i !== tests.focusProblem);
    node.insertAdjacentHTML(
      'beforeend',
      `${others.length ? `<div class="chips"><span class="muted">Also in this message:</span>${others.map(([i, p]) => `<button class="chip" data-jump="${i}">${sevPill(p.severity)} ${esc(p.title)}</button>`).join('')}</div>` : ''}
      <div class="row"><button id="ct-pin">Compare from #${id}</button>${tests.private ? '' : `<button id="ct-reveal">${original ? 'Hide original bytes' : 'Show original bytes'}</button>`}</div>
      <h4>Fields</h4><table>${rows.join('')}</table>
      <h4>Raw · ${tests.private ? 'private mode' : original ? 'original bytes' : 'credentials hidden'}</h4><pre>${raw}</pre>
      ${tests.base !== null ? `<h4>Diff from #${tests.base}</h4>${d.diff.map((v) => esc(v.kind) + ' ' + (v.tag ?? '')).join(' · ') || 'No differences'}` : ''}`,
    );
    for (const b of node.querySelectorAll('[data-jump]'))
      b.onclick = () => selectProblemMessage(Number(b.dataset.jump), id);
    ct('pin').onclick = () => {
      tests.base = id;
      inspectTest(id);
    };
    if (ct('reveal')) ct('reveal').onclick = () => inspectTest(id, !original);
  } catch (e) {
    if (request === tests.detailRequest) node.append(e.message);
  }
}
async function testsCommand(op, extra = {}) {
  await api('/api/tests', { method: 'POST', body: JSON.stringify({ op, ...extra }) });
  await refreshTests();
}
const testProfile = () => Number(ct('profile').value);
function pickDmaPair() {
  omsProfiles();
  const list = S.snap?.profiles || [];
  let client = Number(ct('oms-client').value) || null;
  let venue = Number(ct('oms-venue').value) || null;
  const sel = list.find((p) => p.id === S.selectedProfile);
  if (!client) client = (sel?.role === 'initiator' ? sel.id : list.find((p) => p.role === 'initiator')?.id) || null;
  if (!venue) venue = (sel?.role === 'acceptor' ? sel.id : list.find((p) => p.role === 'acceptor')?.id) || null;
  if (client) ct('oms-client').value = String(client);
  if (venue) ct('oms-venue').value = String(venue);
  return { client, venue };
}
async function runDmaHistory() {
  const { client, venue } = pickDmaPair();
  if (!client || !venue) {
    ct('oms').open = true;
    throw new Error('Select a client initiator and a venue acceptor session for DMA history.');
  }
  await testsCommand('dma_history', { client, venue });
}
ct('history').onclick = testAction(() => testsCommand('history', { profile: testProfile() }));
ct('dma-history').onclick = testAction(runDmaHistory);
ct('oms-analyze').onclick = testAction(runDmaHistory);
ct('live').onclick = testAction(() => testsCommand('observe', { profile: testProfile() }));
$('tests-history').onclick = testAction(async () => {
  setView('tests');
  ct('profile').value = S.selectedProfile;
  tests.focus = S.selectedEntry;
  await testsCommand('history', { profile: S.selectedProfile, focus: S.selectedEntry });
});
$('tests-dma-history').onclick = testAction(async () => {
  setView('tests');
  await runDmaHistory();
});
async function replayTests(list) {
  ct('replay-error').textContent = '';
  try {
    await testsCommand('replay', { generation: tests.generation, custom_tags: list });
  } catch (e) {
    ct('replay-error').textContent = e.message;
    ct('custom-tags').focus();
  }
}
ct('replay').onclick = () => replayTests(ct('custom-tags').value);
ct('strict').onclick = () => replayTests('');
for (const op of ['stop', 'clear', 'baseline'])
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
  if (!plan) return;
  if (plan.scenario === 'all_safe' || plan.scenario === 'all') {
    await testsCommand('run_all', {
      profile: plan.profile,
      include_isolated: plan.scenario === 'all',
      target: plan.target,
      reply_ms: plan.reply_ms,
    });
  } else {
    await testsCommand('run', plan);
  }
});
function omsProfiles() {
  const list = S.snap?.profiles || [];
  const options = (role) =>
    list
      .filter((p) => p.role === role)
      .map((p) => `<option value="${p.id}">${esc(p.name)} · ${esc(p.phase)}</option>`)
      .join('') || `<option value="">No ${role} sessions</option>`;
  const key = list.map((p) => `${p.id}${p.role}${p.name}${p.phase}${p.version}`).join();
  if (tests.omsProfiles === key) return;
  tests.omsProfiles = key;
  for (const [id, role] of [
    ['oms-client', 'initiator'],
    ['oms-venue', 'acceptor'],
  ]) {
    const prior = ct(id).value;
    ct(id).innerHTML = options(role);
    if (prior && [...ct(id).options].some((o) => o.value === prior)) ct(id).value = prior;
  }
  previewOms();
}
function renderOms(report, summary) {
  ct('oms-summary').textContent = report
    ? `${report.client} (${report.client_version}) → OMS → ${report.venue} (${report.venue_version}) · ` +
      (report.preflight ? `${summary} · ` : '') +
      (report.mixed ? `${report.mixed.together} orders at a time, seed ${report.mixed.seed} · ` : '') +
      ['Pass', 'Fail', 'Inconclusive', 'Skipped']
        .map((o) => `${report.results.filter((r) => r.outcome === o).length} ${testLabel(o).toLowerCase()}`)
        .join(' · ')
    : '';
  ct('oms-results').innerHTML = (report?.results || [])
    .map(
      (r) => `<details class="oms-case"><summary>${testPill(r.outcome)} <strong>${esc(r.title)}</strong>
      <span class="muted">${esc(r.reason)}</span></summary>
      ${r.notes.map((n) => `<div class="warn-box">${esc(n)}</div>`).join('')}
      ${r.differences.map((d) => `<div>${esc(`${d.leg} leg: ${d.field} is ${d.received ?? 'missing'}, sent ${d.sent}`)}</div>`).join('')}
      <pre class="mono wrap">${r.transcript
        .map((l) => `${String(l.ms).padStart(5)} ms ${l.leg.padEnd(6)} ${l.sent ? '→' : '←'} ${esc(l.raw)}`)
        .join('\n')}</pre></details>`,
    )
    .join('');
}
const oms = { data: null, group: null, level: '' };
/** The settings of the chosen level. A scenario key has no colon, a group key starts with one. */
function omsLayer(level = oms.level) {
  const suite = oms.group.suite;
  if (!level) return suite.all;
  const [map, key] = level[0] === ':' ? ['groups', level.slice(1)] : ['scenarios', level];
  suite[map] ??= {};
  return (suite[map][key] ??= {});
}
const omsHas = (level) => Object.values(omsLayer(level)).some((v) => v.trim());
/** What a blank value becomes: the nearest level above that has one. Tag lists add up. */
function omsAbove(input) {
  const suite = oms.group.suite;
  const shared = {
    instrument: 'normal',
    side: '1',
    reply_ms: '5000',
    account: oms.group.account,
    customer: oms.group.customer,
    client_tags: oms.group.additional_tags,
  };
  const layers = [shared];
  if (oms.level) layers.push(suite.all);
  if (oms.level && oms.level[0] !== ':') {
    const group = oms.data.catalogue.find((s) => s.scenario === oms.level).group;
    layers.push(suite.groups?.[group] || {});
  }
  const values = layers.map((layer) => (layer[input.key] || '').trim()).filter(Boolean);
  return /_tags$|_expect$/.test(input.key) ? values.join(';') : values.pop() || '';
}
function omsInputs(id, inputs, values, above) {
  const field = (i) => {
    const value = values[i.key] || '';
    const blank = above(i);
    const attrs = `id="ct-oms-${id}-${i.key}" data-key="${i.key}" title="${esc(i.hint)}"`;
    if (i.choices.length) {
      const name = i.choices.find(([code]) => code === blank)?.[1] || '';
      const list = [['', `Default: ${name}`], ...i.choices];
      const option = ([code, text]) =>
        `<option value="${code}" ${code === value ? 'selected' : ''}>${esc(text)}</option>`;
      return `<select ${attrs}>${list.map(option).join('')}</select>`;
    }
    const hint = `placeholder="${esc(blank || i.hint)}"`;
    return i.key === 'legs'
      ? `<textarea ${attrs} ${hint} rows="2">${esc(value)}</textarea>`
      : `<input ${attrs} ${hint} value="${esc(value)}" />`;
  };
  const node = ct(`oms-${id}`);
  node.innerHTML = inputs.map((i) => `<label>${esc(i.label)} ${field(i)}</label>`).join('');
  node.oninput = (e) => {
    values[e.target.dataset.key] = e.target.value;
  };
}
function omsLevels() {
  const name = (level, title) => esc(title) + (omsHas(level) ? ' · has settings' : '');
  const option = (level, title) => `<option value="${level}">${name(level, title)}</option>`;
  ct('oms-level').innerHTML =
    '<option value="">Every scenario</option>' +
    oms.data.groups
      .map(({ group, title }) => {
        const own = oms.data.catalogue.filter((s) => s.group === group);
        return `<optgroup label="${esc(title)}">${option(`:${group}`, `All: ${title}`)}${own
          .map((s) => option(s.scenario, s.title))
          .join('')}</optgroup>`;
      })
      .join('');
  ct('oms-level').value = oms.level;
}
function drawOmsForm() {
  const labels = oms.data.profiles.map((p) => p.label);
  ct('oms-profile').innerHTML =
    '<option value="">New</option>' + labels.map((l) => `<option value="${esc(l)}">${esc(l)}</option>`).join('');
  ct('oms-profile').value = labels.includes(oms.group.label) ? oms.group.label : '';
  ct('oms-label').value = oms.group.label;
  omsLevels();
  ct('oms-tags').value = oms.group.additional_tags || '';
  ct('oms-system-allowed').value = oms.group.suite.system.allowed || '';
  omsInputs('system', oms.data.inputs.system.filter((i) => i.key !== 'allowed'), oms.group.suite.system, () => '');
  omsInputs('layer', oms.data.inputs.layer, omsLayer(), omsAbove);
  previewOms();
}
function loadOms(group, level = '') {
  oms.group = structuredClone(group);
  oms.level = level;
  drawOmsForm();
}
const omsSaved = (label) => oms.data.profiles.find((p) => p.label === label);
ct('oms-profile').onchange = () => loadOms(omsSaved(ct('oms-profile').value) || oms.data.new_profile);
ct('oms-default').onclick = testAction(async () => {
  oms.data = await api('/api/tests/oms');
  if (oms.data.notice) throw new Error(oms.data.notice);
  loadOms(omsSaved(oms.data.default_label) || oms.data.new_profile);
});
ct('oms-tags').oninput = () => {
  oms.group.additional_tags = ct('oms-tags').value;
  omsInputs('layer', oms.data.inputs.layer, omsLayer(), omsAbove);
};
ct('oms-system-allowed').oninput = () => (oms.group.suite.system.allowed = ct('oms-system-allowed').value);
for (const [button, id] of [['clear-tags', 'tags'], ['clear-allowed', 'system-allowed']]) {
  ct('oms-' + button).onclick = () => {
    const input = ct('oms-' + id);
    input.value = '';
    input.dispatchEvent(new Event('input', { bubbles: true }));
    input.focus();
  };
}
ct('oms-repair').onclick = () => {
  ct('oms-advanced').open = true;
  if (ct('oms-case').value) oms.level = ct('oms-case').value;
  drawOmsForm();
  ct('oms-level').focus();
};
ct('oms-label').oninput = () => (oms.group.label = ct('oms-label').value);
ct('oms-level').onchange = () => {
  oms.level = ct('oms-level').value;
  drawOmsForm();
};
ct('oms-save').onclick = testAction(async () => {
  const label = oms.group.label.trim();
  await api('/api/load/globals', { method: 'POST', body: JSON.stringify(oms.group) });
  oms.data = await api('/api/tests/oms');
  loadOms(omsSaved(label), oms.level);
  toast('Test profile saved.');
});
const omsChecked = (text) => api('/api/tests/oms/profile', { method: 'POST', body: text });
ct('oms-import').onclick = () => ct('oms-file').click();
ct('oms-file').onchange = testAction(async () => {
  const file = ct('oms-file').files[0];
  if (!file) return;
  try {
    loadOms(await omsChecked(await file.text()));
    toast('Test profile imported, not saved yet.');
  } finally {
    ct('oms-file').value = '';
  }
});
ct('oms-export').onclick = testAction(async () => {
  const group = await omsChecked(JSON.stringify(oms.group));
  const link = document.createElement('a');
  link.href = URL.createObjectURL(new Blob([JSON.stringify(group, null, 2)], { type: 'application/json' }));
  link.download = `${group.label.replace(/[^\w-]+/g, '-')}.json`;
  link.click();
  URL.revokeObjectURL(link.href);
});
async function refreshOms(status) {
  omsProfiles();
  ct('oms-run').disabled = ct('oms-check').disabled = status.busy;
  if (tests.omsMessage === status.message && tests.omsBusy === status.busy) return;
  tests.omsMessage = status.message;
  tests.omsBusy = status.busy;
  const data = await api('/api/tests/oms');
  if (!ct('oms-case').options.length)
    ct('oms-case').innerHTML =
      '<option value="">All scenarios</option>' +
      data.catalogue.map((s) => `<option value="${s.scenario}">${esc(s.title)}</option>`).join('');
  if (!ct('oms-outage').options.length)
    ct('oms-outage').innerHTML =
      '<option value="">None</option>' +
      data.outages.map((o) => `<option value="${o.outage}">${esc(o.title)}</option>`).join('');
  oms.data = data;
  if (!oms.group) {
    loadOms(omsSaved(data.default_label) || data.new_profile);
    if (data.notice) toast(data.notice, true);
  }
  renderOms(data.report, data.summary);
}
function omsCommand() {
  const outage = ct('oms-outage');
  const mode = [];
  if (outage.value && outage.value !== 'restart_command') mode.push(outage.selectedOptions[0].textContent);
  if (outage.value === 'restart_command')
    mode.push(`Runs on the FIXTester computer: ${oms.group.suite.system.restart_command || '(no command)'}`);
  if (omsNumber('oms-together') > 1) mode.push(`${omsNumber('oms-together')} orders at a time`);
  if (omsNumber('oms-seed') !== null) mode.push(`Seed ${omsNumber('oms-seed')}`);
  ct('oms-command').textContent = mode.join(' · ');
}
const omsNumber = (id) => (ct(id).value.trim() === '' ? null : Number(ct(id).value));
function omsConfig(preflight) {
  return {
    client: Number(ct('oms-client').value),
    venue: Number(ct('oms-venue').value),
    profile: oms.group,
    only: ct('oms-case').value || null,
    preflight,
    together: preflight ? null : omsNumber('oms-together'),
    seed: preflight ? null : omsNumber('oms-seed'),
    outage: preflight ? null : ct('oms-outage').value || null,
    reconnect_ms: preflight ? 0 : omsNumber('oms-reconnect') ?? 0,
  };
}
let previewTimer;
function previewOms() {
  if (!oms.group) return;
  const group = oms.group, all = group.suite.all;
  ct('oms-values').textContent = [
    `Symbols ${group.symbols || '—'}`, `Customers ${all.customer || group.customer || '—'}`,
    `Account ${all.account || group.account || '—'}`,
  ].filter(Boolean).join(' · ');
  omsCommand();
  const config = omsConfig(true);
  const node = ct('oms-preview');
  ct('oms-error').textContent = '';
  ct('oms-repair').hidden = true;
  clearTimeout(previewTimer);
  previewTimer = null;
  node.textContent = '';
  if (!ct('oms').open || !config.client || !config.venue) return;
  node.textContent = 'Resolving order…';
  const timer = previewTimer = setTimeout(async () => {
    try {
      const text = await api('/api/tests/oms/preview', { method: 'POST', body: JSON.stringify(config) });
      if (timer === previewTimer) node.textContent = text;
    } catch (e) {
      if (timer === previewTimer) {
        node.textContent = '';
        ct('oms-error').textContent = e.message;
        ct('oms-repair').hidden = false;
      }
    }
  }, 120);
}
ct('oms').ontoggle = previewOms;
ct('oms').oninput = previewOms;
const runOms = (preflight) => async () => {
  clearTimeout(previewTimer);
  previewTimer = null;
  ct('oms-error').textContent = '';
  ct('oms-repair').hidden = true;
  try {
    await testsCommand('suite', omsConfig(preflight));
  } catch (e) {
    ct('oms-error').textContent = e.message;
    ct('oms-repair').hidden = false;
    toast(e.message, true);
  }
};
ct('oms-run').onclick = runOms(false);
ct('oms-check').onclick = runOms(true);
setInterval(() => {
  if (S.view === 'tests') refreshTests();
}, 600);
