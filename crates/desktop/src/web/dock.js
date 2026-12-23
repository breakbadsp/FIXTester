/* Docked panels: the Workstation regions, and the dividers of the other two views.
   The rules match model/dock.rs. CSS flex does the fitting: stored sizes are wishes, and the
   minimum sizes in the style sheet win, so a small window never changes what the user chose. */
const LAYOUT_KEY = 'ft_layout';
const REGIONS = ['left', 'center', 'right', 'bottom'];
const PANELS = { sessions: 'Sessions', orders: 'Orders', timeline: 'Timeline', inspector: 'Inspector' };
const REGION_LABEL = { left: 'Left column', center: 'Center column', right: 'Right column', bottom: 'Bottom row' };
const defaultLayout = () => ({
  left: [['sessions', 1]],
  center: [['orders', 0.38], ['timeline', 0.62]],
  right: [['inspector', 1]],
  bottom: [],
  size: { left: 260, right: 360, bottom: 260, setup: 440, sources: 260, evidence: 400 },
});

/** Reads a stored layout. Each panel ends up in exactly one region, whatever the text holds. */
function readLayout(raw) {
  const layout = defaultLayout();
  let saved;
  try { saved = JSON.parse(raw); } catch { return layout; }
  if (!saved || typeof saved !== 'object') return layout;
  const seen = new Set();
  const read = Object.fromEntries(REGIONS.map((region) => [region,
    (Array.isArray(saved[region]) ? saved[region] : []).flatMap((slot) => {
      const [panel, share] = Array.isArray(slot) ? slot : [];
      if (!Object.hasOwn(PANELS, String(panel)) || seen.has(panel)) return [];
      seen.add(panel);
      return [[panel, share > 0 && share < 1e6 ? share : 1]];
    })]));
  for (const region of REGIONS) {
    read[region].push(...layout[region].filter(([panel]) => !seen.has(panel)));
  }
  for (const [name, value] of Object.entries(saved.size || {})) {
    if (Object.hasOwn(layout.size, name) && value >= 48 && value <= 4096) layout.size[name] = value;
  }
  return read.center.length ? { ...read, size: layout.size } : layout;
}

let layout = defaultLayout();
try { layout = readLayout(localStorage.getItem(LAYOUT_KEY)); } catch {}
function saveLayout() {
  try { localStorage.setItem(LAYOUT_KEY, JSON.stringify(layout)); } catch {}
}

const dockEl = $('dock');
const panelEls = Object.fromEntries([...dockEl.querySelectorAll('[data-panel]')].map((el) => [el.dataset.panel, el]));
const panelEl = (panel) => panelEls[panel];
const regionEl = (root, region) => root.querySelector(`[data-region="${region}"]`);
const reducedMotion = matchMedia('(prefers-reduced-motion: reduce)');

const placeOf = (of, panel) => {
  const region = REGIONS.find((name) => of[name].some(([p]) => p === panel));
  return { region, index: of[region].findIndex(([p]) => p === panel) };
};
/** Center never goes empty: its last panel stays. */
const canMove = (of, panel, region) => region === 'center' || of.center.some(([p]) => p !== panel);

/** A copy of `of` with `panel` before slot `index` of `region`, or null when nothing changes. */
function moved(of, panel, { region, index }) {
  const from = placeOf(of, panel);
  const same = from.region === region;
  if (!canMove(of, panel, region) || (same && (index === from.index || index === from.index + 1))) return null;
  const next = structuredClone(of);
  const [slot] = next[from.region].splice(from.index, 1);
  const stack = next[region];
  if (!same) slot[1] = stack.length ? stack.reduce((sum, [, share]) => sum + share, 0) / stack.length : 1;
  stack.splice(same && index > from.index ? index - 1 : index, 0, slot);
  // Without this, a stack that a large panel leaves would keep only small shares.
  for (const slots of [next[from.region], stack]) {
    const sum = slots.reduce((total, [, share]) => total + share, 0);
    for (const each of slots) each[1] /= sum;
  }
  return next;
}

/** Puts panels and dividers in the regions of `root`. `find` gives the element of a panel. */
function arrange(root, of, find) {
  for (const region of REGIONS) {
    const el = regionEl(root, region);
    el.classList.toggle('empty', !of[region].length);
    if (region !== 'center') el.style.flexBasis = `${of.size[region]}px`;
    const wanted = [];
    const smallest = Math.min(...of[region].map(([, share]) => share));
    of[region].forEach(([panel, share], at) => {
      if (at) wanted.push(stackDivider(root, of[region][at - 1][0], panel));
      const node = find(panel);
      // Flex leaves space empty when the factors add up to less than 1.
      node.style.flexGrow = share / smallest;
      wanted.push(node);
    });
    const fixed = [...el.children].filter((node) => node.hasAttribute('data-fixed'));
    const now = [...el.children].filter((node) => !node.hasAttribute('data-fixed'));
    if (now.length === wanted.length && now.every((node, at) => node === wanted[at])) continue;
    // Only a changed region moves its nodes; a moved node loses its scroll place and focus.
    el.replaceChildren(...fixed, ...wanted);
  }
}

const dividers = new Map();
function stackDivider(root, upper, lower) {
  const key = `${upper}/${lower}`;
  if (root !== dockEl) return Object.assign(document.createElement('div'), { className: 'divider flat' });
  if (!dividers.has(key)) {
    const el = document.createElement('div');
    makeDivider(el, `Resize ${PANELS[upper]} and ${PANELS[lower]}`, 'down', () => panelEl(upper), (size) => {
      const { region, index } = placeOf(layout, upper);
      const [a, b] = [layout[region][index], layout[region][index + 1]];
      const [ha, hb] = [panelEl(a[0]), panelEl(b[0])].map((node) => node.getBoundingClientRect().height);
      const min = (node) => parseFloat(getComputedStyle(node).minHeight) || 0;
      const both = ha + hb;
      const top = Math.max(min(panelEl(a[0])), Math.min(size, both - min(panelEl(b[0]))));
      const shares = a[1] + b[1];
      // Shares follow the shown heights, so a panel held at its minimum does not jump.
      a[1] = shares * top / both;
      b[1] = shares - a[1];
    });
    dividers.set(key, el);
  }
  return dividers.get(key);
}

/** Runs `change`, then slides each panel from its old place. */
function rearrange(change) {
  const all = Object.keys(PANELS).map(panelEl);
  const before = all.map((el) => el.getBoundingClientRect());
  const focused = document.activeElement;
  const scrolls = [...dockEl.querySelectorAll('*')]
    .filter((el) => el.scrollTop || el.scrollLeft)
    .map((el) => [el, el.scrollTop, el.scrollLeft]);
  change();
  renderDock();
  for (const [el, top, left] of scrolls) Object.assign(el, { scrollTop: top, scrollLeft: left });
  if (dockEl.contains(focused)) focused.focus({ preventScroll: true });
  if (reducedMotion.matches) return;
  all.forEach((el, at) => {
    const [a, b] = [before[at], el.getBoundingClientRect()];
    if (!a.width || !b.width || (a.x === b.x && a.y === b.y && a.width === b.width && a.height === b.height)) return;
    el.animate([
      { transformOrigin: '0 0', transform: `translate(${a.x - b.x}px,${a.y - b.y}px) scale(${a.width / b.width},${a.height / b.height})` },
      { transformOrigin: '0 0', transform: 'none' },
    ], { duration: 190, easing: 'cubic-bezier(.2,.8,.2,1)' });
  });
}

/** Puts each open toolbar menu at its button. A panel clips its content, so the menus are fixed. */
function placeMenus() {
  for (const box of dockEl.querySelectorAll('.col-menu > .col-menu-body:not([hidden])')) {
    const at = box.parentElement.getBoundingClientRect();
    const [above, below] = [at.top, innerHeight - at.bottom];
    const up = below < above / 2 && below < box.scrollHeight;
    Object.assign(box.style, {
      right: `${Math.max(0, Math.min(innerWidth - at.right, innerWidth - box.offsetWidth))}px`,
      top: up ? 'auto' : `${at.bottom}px`,
      bottom: up ? `${innerHeight - at.top}px` : 'auto',
      maxHeight: `min(var(--panel-lg), ${up ? above : below}px)`,
    });
  }
}
addEventListener('resize', placeMenus);
dockEl.addEventListener('scroll', placeMenus, true);

function renderDock() {
  arrange(dockEl, layout, panelEl);
  for (const region of ['left', 'right', 'bottom']) {
    dockEl.querySelector(`[data-divider="${region}"]`).hidden = !layout[region].length;
  }
  placeMenus();
}

function movePanel(panel, drop) {
  const next = moved(layout, panel, drop);
  if (!next) return;
  rearrange(() => { layout = next; });
  saveLayout();
}

$('reset-layout').onclick = () => {
  rearrange(() => { layout = defaultLayout(); });
  applySplits();
  saveLayout();
};

/* ---- Dividers ---- */

/** Makes `el` a divider that sizes `target()`. `grow` is the way that a drag makes it larger. */
function makeDivider(el, label, grow, target, resize) {
  const across = grow === 'right' || grow === 'left';
  const sign = grow === 'right' || grow === 'down' ? 1 : -1;
  const sizeOf = () => target().getBoundingClientRect()[across ? 'width' : 'height'];
  el.classList.add('divider', ...(across ? [] : ['flat']));
  el.tabIndex = 0;
  el.setAttribute('role', 'separator');
  el.setAttribute('aria-label', label);
  el.setAttribute('aria-orientation', across ? 'vertical' : 'horizontal');
  const announce = () => el.setAttribute('aria-valuenow', String(Math.round(sizeOf())));
  el.addEventListener('focus', announce);
  el.addEventListener('pointerdown', (down) => {
    if (down.button) return;
    down.preventDefault();
    el.focus({ preventScroll: true });
    el.setPointerCapture(down.pointerId);
    el.classList.add('live');
    const size = sizeOf();
    const from = across ? down.clientX : down.clientY;
    const move = (ev) => {
      resize(size + sign * ((across ? ev.clientX : ev.clientY) - from), sizeOf());
      renderDock();
    };
    const end = () => {
      el.removeEventListener('pointermove', move);
      el.removeEventListener('pointerup', end);
      el.removeEventListener('pointercancel', end);
      el.classList.remove('live');
      announce();
      saveLayout();
    };
    el.addEventListener('pointermove', move);
    el.addEventListener('pointerup', end);
    el.addEventListener('pointercancel', end);
  });
  el.addEventListener('keydown', (ev) => {
    const step = { ArrowRight: across && 1, ArrowLeft: across && -1, ArrowDown: !across && 1, ArrowUp: !across && -1 }[ev.key];
    if (!step) return;
    ev.preventDefault();
    const size = sizeOf();
    resize(size + sign * step * 16, size);
    renderDock();
    announce();
    saveLayout();
  });
}

/** Clamps a wished size to what is shown: the panel keeps its minimum, and so does `rest`. */
function fitted(size, now, el, rest, axis) {
  const min = (node) => parseFloat(getComputedStyle(node)[axis === 'width' ? 'minWidth' : 'minHeight']) || 0;
  const spare = rest.getBoundingClientRect()[axis] - min(rest);
  return Math.max(min(el), Math.min(size, now + Math.max(0, spare)));
}

for (const [region, grow] of [['left', 'right'], ['right', 'left'], ['bottom', 'up']]) {
  const el = dockEl.querySelector(`[data-divider="${region}"]`);
  const own = regionEl(dockEl, region);
  const axis = region === 'bottom' ? 'height' : 'width';
  const rest = region === 'bottom' ? dockEl.querySelector('.dock-cols') : regionEl(dockEl, 'center');
  const name = region === 'bottom' ? 'Resize bottom row' : `Resize ${region} column`;
  makeDivider(el, name, grow, () => own, (size, now) => {
    // The other side keeps the width that it shows now.
    const other = { left: 'right', right: 'left' }[region];
    if (other && layout[other].length) layout.size[other] = regionEl(dockEl, other).getBoundingClientRect().width;
    layout.size[region] = fitted(size, now, own, rest, axis);
  });
}

const SPLITS = [
  ['setup', 'right', 'Resize setup'],
  ['sources', 'right', 'Resize left column'],
  ['evidence', 'left', 'Resize evidence'],
];
function applySplits() {
  for (const [name] of SPLITS) {
    document.querySelector(`[data-split="${name}"]`).style.flexBasis = `${layout.size[name]}px`;
  }
}
for (const [name, grow, label] of SPLITS) {
  const own = document.querySelector(`[data-split="${name}"]`);
  const rest = own.parentElement.querySelector('[data-rest]');
  makeDivider(document.querySelector(`[data-divider="${name}"]`), label, grow, () => own, (size, now) => {
    const wished = fitted(size, now, own, rest, 'width');
    // The other columns keep the width that they show now.
    for (const other of own.parentElement.querySelectorAll('[data-split]')) {
      layout.size[other.dataset.split] = other.getBoundingClientRect().width;
    }
    layout.size[name] = wished;
    applySplits();
  });
}

/* ---- Moving a panel ---- */

const EDGE = 56;

/** The drop place under a point: the near edge of an empty region, or half of a panel. */
function dropAt(panel, x, y) {
  const box = dockEl.getBoundingClientRect();
  if (x < box.left || x > box.right || y < box.top || y > box.bottom) return null;
  let drop = null;
  if (!layout.bottom.length && y > box.bottom - EDGE) drop = { region: 'bottom', index: 0 };
  else if (!layout.left.length && x < box.left + EDGE) drop = { region: 'left', index: 0 };
  else if (!layout.right.length && x > box.right - EDGE) drop = { region: 'right', index: 0 };
  else {
    const inside = (r) => x >= r.left && x <= r.right && y >= r.top && y <= r.bottom;
    const region = REGIONS.find((name) => layout[name].length && inside(regionEl(dockEl, name).getBoundingClientRect()));
    if (!region) return null;
    const at = layout[region].findIndex(([p]) => {
      const r = panelEl(p).getBoundingClientRect();
      return y < r.top + r.height / 2;
    });
    drop = { region, index: at < 0 ? layout[region].length : at };
  }
  return canMove(layout, panel, drop.region) ? drop : null;
}

/** The exact place that `panel` would take, measured on a hidden copy of the regions. */
function previewRect(panel, drop) {
  const next = moved(layout, panel, drop) || layout;
  const copy = dockEl.cloneNode(false);
  copy.removeAttribute('id');
  copy.classList.add('dock-copy');
  copy.innerHTML = `<div class="dock-cols">
    <div class="dock-region" data-region="left"></div><div class="divider" data-side="left"></div>
    <div class="dock-region dock-center" data-region="center"><div data-fixed></div></div>
    <div class="divider" data-side="right"></div><div class="dock-region" data-region="right"></div>
  </div><div class="divider flat" data-side="bottom"></div><div class="dock-region dock-bottom" data-region="bottom"></div>`;
  dockEl.append(copy);
  const blank = {};
  for (const name of Object.keys(PANELS)) {
    blank[name] = Object.assign(document.createElement('div'), { className: 'panel' });
    blank[name].dataset.panel = name;
  }
  arrange(copy, next, (name) => blank[name]);
  for (const el of copy.querySelectorAll('[data-side]')) el.hidden = !next[el.dataset.side].length;
  copy.querySelector('[data-fixed]').style.height = `${$('dock-bar').getBoundingClientRect().height}px`;
  const rect = blank[panel].getBoundingClientRect();
  copy.remove();
  return rect;
}

function startDrag(panel, down) {
  const target = Object.assign(document.createElement('div'), { className: 'dock-target' });
  const tag = Object.assign(document.createElement('div'), { className: 'drag-tag', textContent: PANELS[panel] });
  document.body.append(target, tag);
  document.body.classList.add('dragging-panel');
  panelEl(panel).classList.add('lifted');
  let drop = null;
  let shown = '';
  const move = (ev) => {
    drop = dropAt(panel, ev.clientX, ev.clientY);
    tag.style.transform = `translate(${ev.clientX + 12}px,${ev.clientY + 12}px)`;
    document.body.classList.toggle('no-drop', !drop);
    target.classList.toggle('on', Boolean(drop));
    const key = drop ? `${drop.region}:${drop.index}` : '';
    if (!drop || key === shown) return;
    shown = key;
    const r = previewRect(panel, drop);
    Object.assign(target.style, { left: `${r.left}px`, top: `${r.top}px`, width: `${r.width}px`, height: `${r.height}px` });
  };
  const end = (ev) => {
    removeEventListener('pointermove', move);
    removeEventListener('pointerup', end);
    removeEventListener('pointercancel', end);
    removeEventListener('keydown', cancel, true);
    target.remove();
    tag.remove();
    document.body.classList.remove('dragging-panel', 'no-drop');
    panelEl(panel).classList.remove('lifted');
    if (ev.type === 'pointerup' && drop) movePanel(panel, drop);
  };
  const cancel = (ev) => {
    if (ev.key !== 'Escape') return;
    ev.preventDefault();
    ev.stopPropagation();
    end(ev);
  };
  addEventListener('pointermove', move);
  addEventListener('pointerup', end);
  addEventListener('pointercancel', end);
  addEventListener('keydown', cancel, true);
  move(down);
}

/* The grip: drag it to move the panel, or click it for the same moves as a menu. */
const dockMenu = $('dock-menu');
function closeDockMenu(focus) {
  if (dockMenu.hidden) return;
  dockMenu.hidden = true;
  const grip = dockEl.querySelector('.grip[aria-expanded="true"]');
  grip?.setAttribute('aria-expanded', 'false');
  if (focus) grip?.focus();
}

function openDockMenu(panel, grip) {
  const here = placeOf(layout, panel);
  const items = REGIONS.map((region) => ({
    label: REGION_LABEL[region],
    drop: region !== here.region && canMove(layout, panel, region) ? { region, index: layout[region].length } : null,
    why: region === here.region ? 'The panel is here now.' : 'Move another panel to the center first.',
  }));
  items.push(
    { label: 'Move up', drop: here.index > 0 ? { region: here.region, index: here.index - 1 } : null },
    { label: 'Move down', drop: here.index + 1 < layout[here.region].length ? { region: here.region, index: here.index + 2 } : null },
  );
  dockMenu.replaceChildren(...items.map(({ label, drop, why }) => {
    const item = document.createElement('button');
    item.type = 'button';
    item.setAttribute('role', 'menuitem');
    item.textContent = label;
    item.disabled = !drop;
    if (!drop && why) item.title = why;
    item.onclick = () => {
      closeDockMenu(true);
      movePanel(panel, drop);
    };
    return item;
  }));
  dockMenu.setAttribute('aria-label', `Arrange ${PANELS[panel]}`);
  dockMenu.hidden = false;
  grip.setAttribute('aria-expanded', 'true');
  const r = grip.getBoundingClientRect();
  const { width, height } = dockMenu.getBoundingClientRect();
  dockMenu.style.left = `${Math.min(r.left, innerWidth - width - EDGE / 7)}px`;
  dockMenu.style.top = `${Math.min(r.bottom, innerHeight - height - EDGE / 7)}px`;
  // The menu takes the focus when no move is possible, so that Escape still closes it.
  (dockMenu.querySelector('button:not(:disabled)') || dockMenu).focus();
}
dockMenu.addEventListener('keydown', (ev) => {
  const items = [...dockMenu.querySelectorAll('button:not(:disabled)')];
  const step = { ArrowDown: 1, ArrowUp: -1 }[ev.key];
  if (step) {
    ev.preventDefault();
    items[(items.indexOf(document.activeElement) + step + items.length) % items.length]?.focus();
  } else if (ev.key === 'Escape') {
    ev.stopPropagation();
    closeDockMenu(true);
  } else if (ev.key === 'Tab') closeDockMenu(false);
});
addEventListener('pointerdown', (ev) => {
  if (!dockMenu.contains(ev.target) && !ev.target.closest?.('.grip')) closeDockMenu(false);
});

for (const grip of dockEl.querySelectorAll('.grip')) {
  const { panel } = grip.closest('[data-panel]').dataset;
  const name = `Arrange ${PANELS[panel]}`;
  grip.setAttribute('aria-label', name);
  grip.setAttribute('aria-haspopup', 'menu');
  grip.setAttribute('aria-expanded', 'false');
  grip.title = 'Drag to move this panel. Click for options.';
  let dragged = false;
  // The title beside a grip drags the panel too.
  for (const handle of [grip, ...grip.parentElement.querySelectorAll('.grip-title')]) {
    handle.addEventListener('pointerdown', (down) => {
      dragged = false;
      // The style sheet hides the grips of a page that is too narrow to dock.
      if (down.button || !grip.offsetWidth) return;
      const watch = (ev) => {
        if (Math.hypot(ev.clientX - down.clientX, ev.clientY - down.clientY) < 5) return;
        stop();
        dragged = true;
        closeDockMenu(false);
        startDrag(panel, ev);
      };
      const stop = () => {
        removeEventListener('pointermove', watch);
        removeEventListener('pointerup', stop);
        removeEventListener('pointercancel', stop);
      };
      addEventListener('pointermove', watch);
      addEventListener('pointerup', stop);
      addEventListener('pointercancel', stop);
    });
  }
  grip.addEventListener('click', () => {
    if (dragged) return;
    if (dockMenu.hidden) openDockMenu(panel, grip);
    else closeDockMenu(true);
  });
}

renderDock();
applySplits();
