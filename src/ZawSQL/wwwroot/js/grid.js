// Virtualized data grid: renders only visible rows, supports cell selection, keyboard navigation,
// column resizing, reordering and hiding, sorting callbacks and in-place editing.
//
// Columns are addressed by their index in the data (`columns`, each row array) everywhere outside: cur.c, callbacks,
// widths. Only the layout uses display positions: `order` lists the shown columns' data indexes, left to right, and
// selRect() returns positions (selCols() gives the columns it covers).
import { h, esc, isNumericKind } from './util.js';
import { icon } from './icons.js';
import { needsPreview, previewText, placePreview, PREVIEW_DELAY } from './cellpreview.js';
import { arrange, layoutOf, moveColumn } from './gridlayout.js';
import { contextMenu, modal } from './dialogs.js';

// Must match .grid / .gh-t in app.css (font, cell padding) so measured widths fit.
const GRID_FONT = '12.5px "Segoe UI Variable Text", "Segoe UI", system-ui, -apple-system, Ubuntu, Cantarell, "Noto Sans", sans-serif';
const measureCtx = document.createElement('canvas').getContext('2d');

// One preview element for all grids.
let tipEl = null;
function cellTip() {
  if (!tipEl) {
    const text = h('div', { class: 'cell-tip-text' });
    const info = h('div', { class: 'cell-tip-info' });
    tipEl = { el: h('div', { class: 'cell-tip', role: 'tooltip' }, text, info), text, info };
    tipEl.el.style.display = 'none';
    document.body.append(tipEl.el);
    addEventListener('blur', () => { tipEl.el.style.display = 'none'; });
  }
  return tipEl;
}

export class Grid {
  constructor(opts = {}) {
    this.o = Object.assign({
      rowHeight: 23,
      editable: false,
      gutter: true,
      emptyText: '',
      onCellEdit: null,     // (r, c, value) => void
      onSort: null,         // (c) => void
      onContextMenu: null,  // (event, {r, c}) => void
      onRowChange: null,    // (prevRow, newRow) => void
      onActivate: null,     // (r, c) => void  (double click / Enter on read-only grid)
      onKey: null,          // (event) => void  (unhandled keys)
      arrange: false,       // columns can be dragged to another place and hidden (header context menu)
      onLayout: null,       // (layout | null) => void  after the user rearranged columns (see gridlayout.js)
    }, opts);
    this.rh = this.o.rowHeight;
    this.columns = [];
    this.rows = [];
    this.widths = [];
    this.seq = [];
    this.hidden = new Set();
    this.order = [];
    this.posOf = [];
    this.cur = { r: -1, c: -1 };
    this.anchor = { r: -1, c: -1 };
    this.sort = null;
    this.editing = null;

    this.headerInner = h('div', { class: 'grid-hdr-inner' });
    this.header = h('div', { class: 'grid-hdr' }, this.headerInner);
    this.rowsEl = h('div', { class: 'grid-rows' });
    this.spacer = h('div', { class: 'grid-spacer' }, this.rowsEl);
    this.body = h('div', { class: 'grid-body', tabindex: 0 }, this.spacer);
    this.emptyEl = h('div', { class: 'grid-empty' });
    this.el = h('div', { class: 'grid' }, this.header, this.body, this.emptyEl);

    this.body.addEventListener('scroll', () => {
      this.hidePreview();
      this.headerInner.style.transform = `translateX(${-this.body.scrollLeft}px)`;
      this.scheduleRender();
    });
    this.body.addEventListener('mousedown', () => this.hidePreview(), true);
    this.body.addEventListener('mousedown', e => this.onMouseDown(e));
    // Full text of a cell that doesn't fit, after the pointer rests on it.
    this.body.addEventListener('mousemove', e => this.onHover(e));
    // Link cells (columns with `link`) look clickable while Ctrl is held.
    const ctrlLook = e => this.el.classList.toggle('ctrl-down', e.ctrlKey || e.metaKey);
    this.body.addEventListener('mousemove', ctrlLook);
    this.body.addEventListener('keydown', ctrlLook);
    this.body.addEventListener('keyup', ctrlLook);
    this.body.addEventListener('mouseleave', () => this.hidePreview());
    this.body.addEventListener('keydown', () => this.hidePreview(), true);
    this.body.addEventListener('wheel', () => this.hidePreview(), { passive: true });
    this.body.addEventListener('contextmenu', e => this.onCtx(e));
    this.body.addEventListener('keydown', e => this.onKeyDown(e));
    this.header.addEventListener('mousedown', e => this.onHeaderDown(e));
    this.header.addEventListener('click', e => this.onHeaderClick(e));
    this.header.addEventListener('contextmenu', e => this.onHeaderCtx(e));
    this.header.addEventListener('dblclick', e => {
      const rz = e.target.closest('.gh-rz');
      if (rz) this.autoFit(+rz.dataset.rz);
    });
    new ResizeObserver(() => this.scheduleRender()).observe(this.body);
  }

  get gutterW() { return this.o.gutter ? 16 : 0; }

  focus() { this.body.focus({ preventScroll: true }); }

  /**
   * `layout`: the column order and hidden columns to start with ({ order, hidden } by name). With keepWidths and the
   * same columns as before, the current widths and arrangement stay instead.
   */
  setData(columns, rows, { keepWidths = false, keepPos = false, layout = null } = {}) {
    this.hidePreview();
    if (this.editing) this.cancelEdit();
    const same = keepWidths && columns.length === this.columns.length && columns.every((c, i) => c.name === this.columns[i].name);
    this.columns = columns;
    this.rows = rows;
    if (!same) {
      this.widths = this.computeWidths();
      const a = arrange(columns.map(c => c.name), this.o.arrange ? layout : null);
      this.setArrangement(a.seq, a.hidden);
    }
    if (!keepPos) {
      this.cur = { r: rows.length ? 0 : -1, c: this.order.length ? this.order[0] : -1 };
      this.anchor = { ...this.cur };
      this.body.scrollTop = 0;
      this.body.scrollLeft = 0;
    } else {
      this.cur.r = Math.min(this.cur.r, rows.length - 1);
      if (!(this.posOf[this.cur.c] >= 0)) this.cur.c = this.order.length ? this.order[0] : -1;
      if (this.cur.r < 0 && rows.length) this.cur.r = 0;
      this.anchor = { ...this.cur };
    }
    this.renderHeader();
    this.render();
  }

  cellText(v, col) {
    if (col.fmt) v = col.fmt(v);
    v = String(v);
    if (v.length > 400) v = v.slice(0, 400) + '…';
    return v.replace(/\r\n|\r|\n/g, '¶');
  }

  measureCol(i, sampleRows = 200) {
    const c = this.columns[i];
    measureCtx.font = `600 ${GRID_FONT}`;
    let w = measureCtx.measureText(c.name).width + (c.key ? 50 : 32);
    measureCtx.font = GRID_FONT;
    const n = Math.min(this.rows.length, sampleRows);
    for (let r = 0; r < n; r++) {
      const v = this.rows[r][i];
      if (v === undefined) continue;
      const t = v == null ? '(NULL)' : this.cellText(v, c);
      if (t.length > 100) { w = Math.max(w, 360); break; }
      w = Math.max(w, measureCtx.measureText(t).width + 20);
    }
    return Math.round(Math.min(Math.max(w, 36), 360));
  }

  computeWidths() {
    return this.columns.map((c, i) => c.width || this.measureCol(i));
  }

  autoFit(i) {
    this.widths[i] = Math.max(36, Math.min(this.measureCol(i, 2000), 800));
    this.renderHeader();
    this.render();
  }

  totalWidth() {
    let w = this.gutterW;
    for (const c of this.order) w += this.widths[c];
    return w;
  }

  /** Left edge of column c (a data index) from the first shown column. */
  colLeft(c) {
    let x = 0;
    for (let p = 0; p < this.posOf[c]; p++) x += this.widths[this.order[p]];
    return x;
  }

  // ---------- column order and hidden columns ----------

  /** notify: the user changed it, so redraw and tell the owner (to remember it). */
  setArrangement(seq, hidden, notify = false) {
    if (notify && this.editing) this.commitEdit();
    this.seq = seq;
    this.hidden = hidden;
    this.order = seq.filter(c => !hidden.has(c));
    this.posOf = new Array(this.columns.length).fill(-1);
    this.order.forEach((c, p) => { this.posOf[c] = p; });
    // The current cell can't stay in a hidden column.
    for (const k of ['cur', 'anchor']) {
      if (this[k].c >= 0 && !(this.posOf[this[k].c] >= 0)) this[k] = { ...this[k], c: this.order[0] ?? -1 };
    }
    if (!notify) return;
    this.renderHeader();
    this.render();
    this.o.onLayout?.(layoutOf(this.columns.map(c => c.name), seq, hidden));
  }

  setHidden(c, hide) {
    const hidden = new Set(this.hidden);
    if (hide) {
      if (this.order.length <= 1) return;
      hidden.add(c);
    } else hidden.delete(c);
    this.setArrangement(this.seq, hidden, true);
  }

  isRearranged() { return this.hidden.size > 0 || this.seq.some((c, i) => c !== i); }

  resetArrangement() { this.setArrangement(this.columns.map((_, i) => i), new Set(), true); }

  /** A dialog to pick the shown columns, with a filter for wide tables. */
  async chooseColumns() {
    if (!this.columns.length) return;
    const boxes = this.seq.map(c => h('input', { type: 'checkbox', checked: !this.hidden.has(c) }));
    const items = this.seq.map((c, i) => h('label', { class: 'chk col-choice', title: this.columns[c].title || this.columns[c].type || '' }, boxes[i], ' ', this.columns[c].name));
    const filter = h('input', { class: 'inp', placeholder: 'Filter columns', spellcheck: false });
    filter.addEventListener('input', () => {
      const q = filter.value.trim().toLowerCase();
      items.forEach((el, i) => { el.style.display = !q || this.columns[this.seq[i]].name.toLowerCase().includes(q) ? '' : 'none'; });
    });
    const setShown = on => items.forEach((el, i) => { if (el.style.display !== 'none') boxes[i].checked = on; });
    const ok = await modal({
      title: 'Columns',
      width: 380,
      body: h('div', { class: 'col-chooser' },
        h('div', { class: 'col-chooser-head' }, filter,
          h('button', { class: 'btn', onclick: () => setShown(true) }, 'All'),
          h('button', { class: 'btn', onclick: () => setShown(false) }, 'None')),
        h('div', { class: 'col-chooser-list' }, items),
        h('div', { class: 'muted' }, 'Drag a column header to move the column.')),
      onOpen: () => filter.focus(),
      buttons: [{ label: 'OK', value: true, primary: true }, { label: 'Cancel', value: false }],
    });
    if (!ok) return;
    const hidden = new Set(this.seq.filter((_, i) => !boxes[i].checked));
    if (hidden.size >= this.columns.length) hidden.clear(); // nothing shown would be no grid at all
    this.setArrangement(this.seq, hidden, true);
  }

  onHeaderCtx(e) {
    e.preventDefault();
    if (!this.columns.length) return;
    const gh = e.target.closest('.gh[data-c]');
    const c = gh ? +gh.dataset.c : null;
    const name = c != null ? this.columns[c].name : '';
    contextMenu(e.clientX, e.clientY, [
      c != null && { label: 'Size to fit', onClick: () => this.autoFit(c) },
      ...(this.o.arrange ? [
        c != null && { label: `Hide column "${name.length > 30 ? name.slice(0, 30) + '…' : name}"`, disabled: this.order.length <= 1, onClick: () => this.setHidden(c, true) },
        { label: 'Choose columns…', icon: 'columns', onClick: () => this.chooseColumns() },
        '-',
        { label: `Show all columns${this.hidden.size ? ` (${this.hidden.size} hidden)` : ''}`, disabled: !this.hidden.size, onClick: () => this.setArrangement(this.seq, new Set(), true) },
        { label: 'Reset column order', disabled: this.seq.every((x, i) => x === i), onClick: () => this.setArrangement(this.columns.map((_, i) => i), this.hidden, true) },
      ] : []),
    ]);
  }

  /** Where a dragged column would go: before which column (null: last), and the x of that edge in the header. */
  dropAt(clientX) {
    const x = clientX - this.headerInner.getBoundingClientRect().left - this.gutterW;
    let acc = 0;
    for (const c of this.order) {
      const w = this.widths[c];
      if (x < acc + w / 2) return { before: c, x: this.gutterW + acc };
      acc += w;
    }
    return { before: null, x: this.gutterW + acc };
  }

  renderHeader() {
    const parts = [];
    if (this.o.gutter) parts.push(`<div class="gh gutter" style="width:${this.gutterW}px"></div>`);
    for (const i of this.order) {
      const c = this.columns[i];
      const s = this.sort && this.sort.c === i ? (this.sort.dir === 'desc' ? '▼' : '▲') : '';
      const key = c.key ? icon(c.key === 'pri' ? 'key' : c.key === 'uni' ? 'keyu' : 'keyi', 'gh-key') : c.link ? icon('fk', 'gh-key') : '';
      parts.push(`<div class="gh${isNumericKind(c.kind) ? ' num' : ''}" data-c="${i}" style="width:${this.widths[i]}px" title="${esc(c.title || c.type || c.name)}">${key}<span class="gh-t">${esc(c.name)}</span><span class="gh-s">${s}</span><div class="gh-rz" data-rz="${i}"></div></div>`);
    }
    this.headerInner.innerHTML = parts.join('');
    this.headerInner.style.width = this.totalWidth() + 40 + 'px';
  }

  scheduleRender() {
    if (this.raf) return;
    this.raf = requestAnimationFrame(() => { this.raf = 0; this.render(); });
  }

  /** The selection: rows r1..r2, and display positions c1..c2 (see selCols). */
  selRect() {
    if (this.cur.r < 0 || this.anchor.r < 0) return null;
    const a = this.posOf[this.anchor.c] ?? -1, b = this.posOf[this.cur.c] ?? -1;
    return {
      r1: Math.min(this.cur.r, this.anchor.r), r2: Math.max(this.cur.r, this.anchor.r),
      c1: Math.min(a, b), c2: Math.max(a, b),
    };
  }

  /** The selected columns' data indexes, left to right. */
  selCols() {
    const s = this.selRect();
    return s ? this.order.slice(s.c1, s.c2 + 1) : [];
  }

  selectedRowIndexes() {
    const s = this.selRect();
    if (!s) return [];
    const out = [];
    for (let r = s.r1; r <= s.r2; r++) out.push(r);
    return out;
  }

  render() {
    const total = this.totalWidth();
    this.spacer.style.height = Math.max(this.rows.length * this.rh, 1) + 'px';
    this.spacer.style.width = total + 'px';
    const top = this.body.scrollTop;
    const height = this.body.clientHeight || 400;
    const r0 = Math.max(0, Math.floor(top / this.rh) - 4);
    const r1 = Math.min(this.rows.length, Math.ceil((top + height) / this.rh) + 4);
    const sel = this.selRect();
    const multi = sel && (sel.r1 !== sel.r2 || sel.c1 !== sel.c2);
    // With one cell selected, other cells of its column holding the same value are marked.
    const same = multi ? null : this.sameValue();
    const out = [];
    for (let r = r0; r < r1; r++) {
      const row = this.rows[r];
      let cls = 'gr';
      if (r === this.cur.r) cls += ' cur';
      if (r & 1) cls += ' odd';
      if (row.$new) cls += ' new';
      else if (row.$dirty) cls += ' dirty';
      if (row.$cls) cls += ' ' + row.$cls; // set by the owner, e.g. to dim or mark a row
      out.push(`<div class="${cls}" style="top:${r * this.rh}px;width:${total}px;height:${this.rh}px">`);
      if (this.o.gutter) out.push(`<div class="gc gutter" style="width:${this.gutterW}px">${r === this.cur.r ? '▸' : row.$new ? '*' : ''}</div>`);
      for (let p = 0; p < this.order.length; p++) {
        const c = this.order[p];
        const col = this.columns[c];
        const v = row[c];
        let ccls = 'gc k-' + (col.kind || 'text');
        let txt;
        if (row.$new && row.$set && !row.$set.has(c)) { txt = '(default)'; ccls += ' null'; }
        else if (v === undefined) txt = ''; // not read (a column just shown, until its values arrive)
        else if (v == null) { txt = '(NULL)'; ccls += ' null'; }
        else {
          txt = esc(this.cellText(v, col));
          if (col.link && !row.$new) ccls += ' link';
        }
        if (multi && r >= sel.r1 && r <= sel.r2 && p >= sel.c1 && p <= sel.c2) ccls += ' sel';
        if (r === this.cur.r && c === this.cur.c) ccls += ' focus';
        else if (same && c === same.c && v === same.v && !(row.$new && row.$set && !row.$set.has(c))) ccls += ' same';
        if (row.$changed?.has(c)) ccls += ' changed';
        out.push(`<div class="${ccls}" style="width:${this.widths[c]}px">${txt}</div>`);
      }
      out.push('</div>');
    }
    this.rowsEl.innerHTML = out.join('');
    const showEmpty = !this.rows.length && this.o.emptyText;
    this.emptyEl.textContent = showEmpty ? this.o.emptyText : '';
    this.emptyEl.style.display = showEmpty ? '' : 'none';
  }

  /** The current cell's column and value, when it has one to match (not NULL, not an unset new-row default). */
  sameValue() {
    const { r, c } = this.cur;
    const row = this.rows[r];
    if (!row || c < 0) return null;
    const v = row[c];
    if (v == null || (row.$new && row.$set && !row.$set.has(c))) return null;
    return { c, v };
  }

  onHover(e) {
    if (e.buttons || this.editing) return this.hidePreview();
    const cell = e.target.closest?.('.gc');
    const p = cell && !cell.classList.contains('gutter') ? this.hit(e) : null;
    if (!p || p.r < 0 || p.c < 0) return this.hidePreview();
    const key = `${p.r}:${p.c}`;
    if (key === this.tipKey) return;
    this.hidePreview();
    this.tipKey = key;
    this.tipTimer = setTimeout(() => this.showPreview(p.r, p.c, cell), PREVIEW_DELAY);
  }

  showPreview(r, c, cell) {
    if (!cell.isConnected || this.editing) return;
    const col = this.columns[c];
    let v = this.rows[r]?.[c];
    if (v == null) return;
    if (col.fmt) v = col.fmt(v);
    if (!needsPreview(v, cell.scrollWidth > cell.clientWidth + 1)) return;
    const p = previewText(v);
    const tip = cellTip();
    tip.text.textContent = p.text;
    tip.text.classList.toggle('mono', p.json || col.kind === 'binary');
    tip.info.textContent = p.info + (p.more ? ` · ${p.more.toLocaleString('en-US')} more not shown` : '');
    tip.el.style.visibility = 'hidden';
    tip.el.style.display = 'block';
    const at = placePreview(cell.getBoundingClientRect(), { width: tip.el.offsetWidth, height: tip.el.offsetHeight }, { width: innerWidth, height: innerHeight });
    Object.assign(tip.el.style, { left: at.left + 'px', top: at.top + 'px', visibility: '' });
    this.tipShown = true;
  }

  hidePreview() {
    clearTimeout(this.tipTimer);
    this.tipKey = null;
    if (this.tipShown) {
      this.tipShown = false;
      if (tipEl) tipEl.el.style.display = 'none';
    }
  }

  hit(e) {
    const rect = this.body.getBoundingClientRect();
    const bx = e.clientX - rect.left, by = e.clientY - rect.top;
    if (bx > this.body.clientWidth || by > this.body.clientHeight) return null; // scrollbar
    const y = by + this.body.scrollTop;
    const x = bx + this.body.scrollLeft - this.gutterW;
    const r = Math.floor(y / this.rh);
    let c = -1;
    if (x < 0) c = this.cur.c >= 0 ? this.cur.c : this.order[0] ?? -1;
    else {
      let acc = 0;
      for (const i of this.order) {
        if (x < acc + this.widths[i]) { c = i; break; }
        acc += this.widths[i];
      }
      if (c < 0) c = this.order.at(-1) ?? -1;
    }
    return { r: r < this.rows.length ? r : -1, c };
  }

  /** The column `step` places left (−) or right (+) of column c on screen, stopping at the edges. */
  colStep(c, step) {
    const p = Math.max(0, Math.min(this.order.length - 1, (this.posOf[c] ?? 0) + step));
    return this.order[p];
  }

  setCur(r, c, extend = false) {
    if (!this.rows.length || !this.order.length) return;
    r = Math.max(0, Math.min(this.rows.length - 1, r));
    if (!(this.posOf[c] >= 0)) c = this.order[0];
    const prevR = this.cur.r;
    this.cur = { r, c };
    if (!extend) this.anchor = { r, c };
    this.ensureVisible(r, c);
    this.render();
    if (prevR !== r) this.o.onRowChange?.(prevR, r);
  }

  ensureVisible(r, c) {
    const b = this.body;
    const top = r * this.rh;
    if (top < b.scrollTop) b.scrollTop = top;
    else if (top + this.rh > b.scrollTop + b.clientHeight) b.scrollTop = top + this.rh - b.clientHeight;
    if (c >= 0) {
      const left = this.colLeft(c);
      const w = this.widths[c];
      const viewW = b.clientWidth - this.gutterW;
      if (left < b.scrollLeft) b.scrollLeft = left;
      else if (left + w > b.scrollLeft + viewW) b.scrollLeft = Math.min(left, left + w - viewW);
    }
  }

  selectAll() {
    if (!this.rows.length) return;
    this.anchor = { r: 0, c: this.order[0] };
    this.cur = { r: this.rows.length - 1, c: this.order.at(-1) };
    this.render();
  }

  onMouseDown(e) {
    const p = this.hit(e);
    if (!p || p.r < 0) return;
    if (this.editing) this.commitEdit();
    if (e.button === 2) {
      const s = this.selRect();
      const pp = this.posOf[p.c];
      if (!s || p.r < s.r1 || p.r > s.r2 || pp < s.c1 || pp > s.c2) this.setCur(p.r, p.c);
      return;
    }
    if (e.button !== 0) return;
    // Double clicks are detected here rather than with the dblclick event: rendering on mousedown
    // replaces the row elements, so the browser can't pair the two clicks into a dblclick.
    const now = Date.now();
    const last = this.lastDown;
    const isDouble = !e.shiftKey && last && now - last.t < 500 && last.r === p.r && last.c === p.c;
    this.lastDown = isDouble ? null : { t: now, r: p.r, c: p.c };
    this.setCur(p.r, p.c, e.shiftKey);
    // Ctrl+click on a link cell (e.g. a foreign key value): the owner follows it.
    if ((e.ctrlKey || e.metaKey) && !e.shiftKey && this.o.onLinkClick && this.columns[p.c]?.link && this.rows[p.r]?.[p.c] != null && !this.rows[p.r].$new) {
      e.preventDefault();
      this.lastDown = null;
      this.o.onLinkClick(p.r, p.c);
      return;
    }
    if (isDouble) {
      e.preventDefault();
      this.activate(p);
      return;
    }
    const move = ev => {
      const q = this.hit(ev);
      if (q && q.r >= 0 && q.c >= 0 && (q.r !== this.cur.r || q.c !== this.cur.c)) {
        this.cur = q;
        this.ensureVisible(q.r, q.c);
        this.render();
      }
    };
    const up = () => { window.removeEventListener('mousemove', move); window.removeEventListener('mouseup', up); };
    window.addEventListener('mousemove', move);
    window.addEventListener('mouseup', up);
  }

  /** Double click: edit the cell, or let the owner act on the row (e.g. open the object). */
  activate(p) {
    if (this.o.editable && !this.columns[p.c]?.readOnly) this.startEdit();
    else this.o.onActivate?.(p.r, p.c);
  }

  onCtx(e) {
    e.preventDefault();
    const p = this.hit(e) || { r: -1, c: -1 };
    this.o.onContextMenu?.(e, p);
  }

  onKeyDown(e) {
    if (this.editing) return;
    const ctrl = e.ctrlKey || e.metaKey;
    const { r, c } = this.cur;
    const page = Math.max(1, Math.floor(this.body.clientHeight / this.rh) - 1);
    let nr = r, nc = c;
    switch (e.key) {
      case 'ArrowDown': nr++; break;
      case 'ArrowUp': nr--; break;
      case 'ArrowLeft': nc = this.colStep(c, -1); break;
      case 'ArrowRight': nc = this.colStep(c, 1); break;
      case 'PageDown': nr += page; break;
      case 'PageUp': nr -= page; break;
      case 'Home': if (ctrl) nr = 0; nc = this.order[0]; break;
      case 'End': if (ctrl) nr = this.rows.length - 1; nc = this.order.at(-1); break;
      case 'Tab': nc = this.colStep(c, e.shiftKey ? -1 : 1); break;
      case 'Enter':
      case 'F2':
        e.preventDefault();
        if (this.o.editable) this.startEdit();
        else this.o.onActivate?.(r, c);
        return;
      default:
        if (ctrl && e.key.toLowerCase() === 'a') { e.preventDefault(); this.selectAll(); return; }
        if (ctrl && e.key.toLowerCase() === 'c') { e.preventDefault(); this.copy(); return; }
        if (this.o.editable && !ctrl && !e.altKey && e.key.length === 1 && !this.columns[c]?.readOnly) {
          e.preventDefault();
          this.startEdit(e.key);
          return;
        }
        this.o.onKey?.(e);
        return;
    }
    e.preventDefault();
    this.setCur(nr, nc, e.shiftKey && e.key !== 'Tab');
  }

  onHeaderDown(e) {
    const rz = e.target.closest('.gh-rz');
    if (!rz) return this.dragColumn(e);
    e.preventDefault();
    e.stopPropagation();
    const i = +rz.dataset.rz;
    const sx = e.clientX, sw = this.widths[i];
    document.body.classList.add('resizing-x');
    const move = ev => {
      this.widths[i] = Math.max(24, sw + ev.clientX - sx);
      this.renderHeader();
      this.render();
    };
    const up = () => {
      window.removeEventListener('mousemove', move);
      window.removeEventListener('mouseup', up);
      document.body.classList.remove('resizing-x');
      this.justResized = Date.now();
    };
    window.addEventListener('mousemove', move);
    window.addEventListener('mouseup', up);
  }

  /** Dragging a header moves its column; a plain click (no movement) still sorts. */
  dragColumn(e) {
    const gh = e.target.closest('.gh[data-c]');
    if (!gh || !this.o.arrange || e.button !== 0) return;
    const c = +gh.dataset.c, sx = e.clientX;
    const marker = h('div', { class: 'gh-drop' });
    let dragging = false, before = c;
    const move = ev => {
      if (!dragging && Math.abs(ev.clientX - sx) < 5) return;
      if (!dragging) {
        dragging = true;
        gh.classList.add('dragging');
        document.body.classList.add('dragging-col');
        this.headerInner.append(marker);
      }
      const at = this.dropAt(ev.clientX);
      before = at.before;
      marker.style.left = at.x - 1 + 'px';
    };
    const up = () => {
      window.removeEventListener('mousemove', move);
      window.removeEventListener('mouseup', up);
      if (!dragging) return;
      marker.remove();
      gh.classList.remove('dragging');
      document.body.classList.remove('dragging-col');
      this.justResized = Date.now(); // no sorting from the click that ends the drag
      const seq = moveColumn(this.seq, c, before);
      if (seq.some((x, i) => x !== this.seq[i])) this.setArrangement(seq, this.hidden, true);
    };
    window.addEventListener('mousemove', move);
    window.addEventListener('mouseup', up);
  }

  onHeaderClick(e) {
    if (Date.now() - (this.justResized || 0) < 250 || e.target.closest('.gh-rz')) return;
    const gh = e.target.closest('.gh[data-c]');
    if (gh && this.o.onSort) this.o.onSort(+gh.dataset.c);
  }

  // ---------- clipboard ----------

  /** The selected cells as tab separated text; `several` quotes cells as for a multi-cell copy even when one is selected. */
  selectedText(several = false) {
    const s = this.selRect();
    if (!s) return '';
    several ||= s.r1 !== s.r2 || s.c1 !== s.c2;
    const lines = [];
    const cols = this.selCols();
    for (let r = s.r1; r <= s.r2; r++) {
      const vals = [];
      for (const c of cols) {
        vals.push(clipCell(this.rows[r][c], several));
      }
      lines.push(vals.join('\t'));
    }
    return lines.join('\n');
  }

  async copy(text = this.selectedText()) {
    try { await navigator.clipboard.writeText(text); } catch { /* clipboard denied */ }
  }

  // ---------- editing ----------

  startEdit(initial) {
    const { r, c } = this.cur;
    if (r < 0 || c < 0 || !this.o.editable) return;
    const col = this.columns[c];
    if (col.readOnly) return;
    const row = this.rows[r];
    const val = row.$new && row.$set && !row.$set.has(c) ? null : row[c];
    this.ensureVisible(r, c);
    const left = this.gutterW + this.colLeft(c);
    const top = r * this.rh;
    const w = this.widths[c];
    const multi = /text|json|blob/i.test(col.type || '') || (val != null && (val.includes('\n') || val.length > 120));
    let ed;
    if (col.enumValues && initial == null) {
      ed = h('select', { class: 'grid-ed' }, col.enumValues.map(v => h('option', { value: v, selected: v === val }, v)));
    } else if (multi) {
      ed = h('textarea', { class: 'grid-ed multi', spellcheck: false, title: 'Ctrl+Enter to apply, Esc to cancel' });
    } else {
      ed = h('input', { class: 'grid-ed', spellcheck: false });
    }
    if (ed.tagName !== 'SELECT') ed.value = initial != null ? initial : val ?? '';
    Object.assign(ed.style, {
      left: left + 'px',
      top: top + 'px',
      width: (multi ? Math.max(w, 380) : Math.max(w, 60)) + 'px',
      height: multi ? '160px' : this.rh + 'px',
    });
    this.spacer.append(ed);
    this.editing = { r, c, el: ed, orig: val };
    ed.focus();
    if (initial == null && ed.select && !multi) ed.select();
    ed.addEventListener('keydown', ev => {
      ev.stopPropagation();
      if (ev.key === 'Escape') { ev.preventDefault(); this.cancelEdit(); }
      else if (ev.key === 'Enter' && (!multi || ev.ctrlKey)) { ev.preventDefault(); this.commitEdit(); this.focus(); }
      else if (ev.key === 'Tab') { ev.preventDefault(); this.commitEdit(); this.setCur(r, this.colStep(c, ev.shiftKey ? -1 : 1)); this.focus(); }
      else if (!multi && ed.tagName === 'INPUT' && (ev.key === 'ArrowUp' || ev.key === 'ArrowDown')) {
        ev.preventDefault();
        this.commitEdit();
        this.setCur(r + (ev.key === 'ArrowUp' ? -1 : 1), c);
        this.focus();
      }
    });
    ed.addEventListener('blur', () => { if (this.editing?.el === ed) this.commitEdit(); });
  }

  commitEdit() {
    const e = this.editing;
    if (!e) return;
    this.editing = null;
    const v = e.el.value;
    e.el.remove();
    const unchanged = e.orig == null ? v === '' : v === e.orig;
    if (!unchanged) this.o.onCellEdit?.(e.r, e.c, v);
    this.render();
  }

  cancelEdit() {
    const e = this.editing;
    if (!e) return;
    this.editing = null;
    e.el.remove();
    this.focus();
  }
}

/**
 * A cell as copied to the clipboard. With several cells, one holding a tab, line break or quote is quoted the way
 * spreadsheets read it ("…" with "" inside), so it stays one cell; a single cell is copied as it is.
 */
export function clipCell(v, several) {
  if (v == null) return 'NULL';
  return several && /[\t\r\n"]/.test(v) ? '"' + v.replace(/"/g, '""') + '"' : v;
}

/** Sorts rows in place by column; used for client-side sorting of result grids. */
export function sortRows(rows, c, dir, numeric) {
  const m = dir === 'desc' ? -1 : 1;
  rows.sort((a, b) => {
    const x = a[c], y = b[c];
    if (x == null) return y == null ? 0 : -m;
    if (y == null) return m;
    if (numeric) {
      const p = parseFloat(x), q = parseFloat(y);
      if (!isNaN(p) && !isNaN(q)) return (p - q) * m;
    }
    return (x < y ? -1 : x > y ? 1 : 0) * m;
  });
}
