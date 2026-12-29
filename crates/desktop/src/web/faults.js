// The Session faults panel of FIX Conformance. tests.js owns the shared helpers.
const faults = { plan: null, catalogue: null, side: null, message: null, busy: null };
const FAULT_FIELDS = ['case', 'ms', 'wait', 'seq', 'user', 'password'];

function forgetFaultPlan() {
  faults.plan = null;
  ct('faults-plan').textContent = '';
  ct('faults-run').hidden = true;
}
/** Shows the scenarios of the side that the chosen session plays. */
function faultCases() {
  const role = (S.snap?.profiles || []).find((p) => p.id === testProfile())?.role;
  const side = role === 'acceptor' ? 'venue' : 'client';
  if (!faults.catalogue || faults.side === side) return;
  faults.side = side;
  forgetFaultPlan();
  const groups = new Map();
  for (const s of faults.catalogue.filter((s) => s[side]))
    groups.set(s.group, [...(groups.get(s.group) || []), s]);
  ct('faults-case').innerHTML =
    '<option value="all_safe">All safe scenarios</option>' +
    '<option value="all">All scenarios (incl. disruptive)</option>' +
    [...groups]
      .map(
        ([group, list]) =>
          `<optgroup label="${esc(group)}">${list
            .map((s) => `<option value="${s.scenario}">${s.disruptive ? 'Disruptive · ' : ''}${esc(s.title)}</option>`)
            .join('')}</optgroup>`,
      )
      .join('');
  ct('faults-login').hidden = side === 'venue';
}
function faultConfig() {
  const chosen = ct('faults-case').value;
  const client = faults.side === 'client';
  return {
    profile: testProfile(),
    only: chosen.startsWith('all') ? null : chosen,
    disruptive: chosen === 'all',
    reply_ms: Number(ct('faults-ms').value),
    connect_ms: Number(ct('faults-wait').value),
    first_seq: Number(ct('faults-seq').value),
    username: client ? ct('faults-user').value : '',
    password: client ? ct('faults-password').value : '',
  };
}
function renderFaults(report) {
  ct('faults-summary').textContent = report
    ? `${report.profile} (${report.version}) · ${report.side} side · ` +
      ['Pass', 'Fail', 'Inconclusive', 'Skipped']
        .map((o) => `${report.results.filter((r) => r.outcome === o).length} ${testLabel(o).toLowerCase()}`)
        .join(' · ')
    : '';
  ct('faults-results').innerHTML = (report?.results || [])
    .map(
      (r) => `<details class="oms-case"><summary>${testPill(r.outcome)} <strong>${esc(r.title)}</strong>
      <span class="muted">${esc(r.reaction || r.reason)}</span></summary>
      <dl class="explain"><dt>Expected</dt><dd>${esc(r.expected)} · ${esc(r.reference)}</dd>
      <dt>Reaction</dt><dd>${esc(r.reaction || 'Not reached')}</dd><dt>Verdict</dt><dd>${esc(r.reason)}</dd></dl>
      ${r.notes.map((n) => `<div class="warn-box">${esc(n)}</div>`).join('')}
      <pre class="mono wrap">${r.transcript
        .map((l) => `${String(l.ms).padStart(5)} ms ${l.sent ? '→' : '←'} ${esc(l.raw)}`)
        .join('\n')}</pre></details>`,
    )
    .join('');
}
async function refreshFaults(status) {
  ct('faults-run').disabled = ct('faults-preview').disabled = status.busy;
  if (faults.message !== status.message || faults.busy !== status.busy) {
    const data = await api('/api/tests/faults');
    faults.message = status.message;
    faults.busy = status.busy;
    faults.catalogue = data.catalogue;
    renderFaults(data.report);
  }
  faultCases();
}
for (const name of FAULT_FIELDS) ct('faults-' + name).addEventListener('input', forgetFaultPlan);
ct('profile').addEventListener('input', () => {
  forgetFaultPlan();
  faultCases();
});
ct('faults-preview').onclick = testAction(async () => {
  forgetFaultPlan();
  const config = faultConfig();
  const p = await api('/api/tests/faults/preview', { method: 'POST', body: JSON.stringify(config) });
  if (JSON.stringify(config) !== JSON.stringify(faultConfig())) return;
  faults.plan = { ...config, target: p.target };
  ct('faults-plan').textContent =
    `${p.isolated ? 'DISRUPTIVE · dedicated test session only\n' : ''}${p.target}\nTemplates · time, IDs and numbers refresh at start\n${p.frames.join('\n')}`;
  ct('faults-run').hidden = false;
});
ct('faults-run').onclick = testAction(async () => {
  const plan = faults.plan;
  forgetFaultPlan();
  if (plan) await testsCommand('session_faults', plan);
});
