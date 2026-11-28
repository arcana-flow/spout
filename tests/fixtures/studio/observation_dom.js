
const fs = require('fs');
const payload = JSON.parse(fs.readFileSync(0, 'utf8'));

class FakeEvent {
  constructor(type, opts) { this.type = type; this.bubbles = Boolean(opts && opts.bubbles); }
}
global.Event = FakeEvent;

class FakeElement {
  get innerText() { return this.renderedText ?? this.textContent; }
  set innerText(value) { this.renderedText = undefined; this.textContent = value; }

  constructor(spec) {
    this.tagName = (spec.tag || 'DIV').toUpperCase();
    this.id = spec.id || '';
    this.attrs = Object.assign({}, spec.attrs || {});
    this.style = Object.assign({}, spec.style || {});
    this.classes = new Set(spec.classes || []);
    this.textContent = spec.text || '';
    this.renderedText = spec.innerText;
    this.value = spec.value !== undefined ? spec.value : '';
    this.checked = Boolean(spec.checked);
    this.clicks = Number(spec.clicks || 0);
    this.events = [];
    this.children = (spec.children || []).map(c => {
      const child = new FakeElement(c);
      child.parentElement = this;
      return child;
    });
    this.parentElement = null;
    this.disabled = Boolean(spec.disabled);
    this.videoId = spec.videoId !== undefined ? spec.videoId : undefined;
    this.video = spec.video !== undefined ? spec.video : undefined;
    this.rect = spec.rect !== undefined ? spec.rect : null;
    this.matchSelectors = spec.matchSelectors || [];
  }
  getBoundingClientRect() {
    if (this.rect) return { width: this.rect.w, height: this.rect.h, x: this.rect.x || 0, y: this.rect.y || 0 };
    return { width: 100, height: 24, x: 0, y: 0 };
  }
  getClientRects() {
    if (this.rect && (this.rect.w === 0 || this.rect.h === 0)) return [];
    return [this.getBoundingClientRect()];
  }
  contains(other) {
    let cur = other;
    while (cur) {
      if (cur === this) return true;
      cur = cur.parentElement;
    }
    return false;
  }
  closest(selectorList) {
    let cur = this;
    while (cur) {
      for (const sel of selectorList.split(',').map(s => s.trim()).filter(Boolean)) {
        if (cur.matchesSingle(sel)) return cur;
      }
      cur = cur.parentElement;
    }
    return null;
  }
  getAttribute(name) {
    if (name === 'id') return this.id || null;
    if (name === 'value' && this.attrs.value === undefined && this.value !== '') return this.value;
    return Object.prototype.hasOwnProperty.call(this.attrs, name) ? this.attrs[name] : null;
  }
  hasAttribute(name) {
    if (name === 'checked' && this.checked) return true;
    return Object.prototype.hasOwnProperty.call(this.attrs, name);
  }
  setAttribute(name, val) {
    this.attrs[name] = String(val);
    if (name === 'checked') this.checked = true;
  }
  click() {
    this.clicks += 1;
    if (this.tagName === 'TP-YT-PAPER-RADIO-BUTTON' || this.tagName === 'YTCP-CHECKBOX-LIT' || this.attrs.role === 'radio') {
      this.checked = true;
      this.attrs['checked'] = '';
      this.attrs['aria-checked'] = 'true';
    }
    if (this.attrs['data-on-click'] === 'confirm_receipt') {
      global.__onConfirmReceipt && global.__onConfirmReceipt();
    }
    if (this.attrs['data-on-click'] === 'record_midroll') {
      global.__onAddMidroll && global.__onAddMidroll();
    }
    if (this.attrs['data-on-click'] === 'close_midroll_editor') {
      root.children = root.children.filter(c => c.id !== 'midroll-editor');
    }
    if (this.attrs['data-on-click'] === 'close_dialog') {
      global.__onCloseDialog && global.__onCloseDialog();
    }
    if (this.attrs['data-on-click'] === 'open_create_menu') {
      global.__onOpenCreateMenu && global.__onOpenCreateMenu();
    }
    if (this.attrs['data-on-click'] === 'open_upload_dialog') {
      global.__onOpenUploadDialog && global.__onOpenUploadDialog();
    }
    if (this.attrs['data-on-click'] === 'reopen_draft_on_review') {
      global.__onReopenDraftOnReview && global.__onReopenDraftOnReview();
    }
    if (this.attrs['data-on-click'] === 'switch_to_details') {
      global.__onSwitchToDetails && global.__onSwitchToDetails();
    }
  }
  dispatchEvent(ev) { this.events.push(ev.type); }
  matchesSingle(sel) {
    sel = sel.trim();
    if (!sel) return false;
    if (this.matchSelectors.includes(sel)) return true;
    // Exact tag/id/class/attr parser sufficient for Studio bridge selectors.
    let rest = sel;
    // Handle descendant combinator
    if (rest.includes(' ')) {
      return false;
    }
    const attrMatches = [];
    rest = rest.replace(/\[([^\]]+)\]/g, (_, inner) => {
      attrMatches.push(inner.trim());
      return '';
    });
    const idMatch = rest.match(/#([A-Za-z0-9_-]+)/);
    if (idMatch) {
      if (this.id !== idMatch[1]) return false;
      rest = rest.replace(idMatch[0], '');
    }
    const classMatches = [...rest.matchAll(/\.([A-Za-z0-9_-]+)/g)];
    for (const cm of classMatches) {
      if (!this.classes.has(cm[1])) return false;
      rest = rest.replace(cm[0], '');
    }
    const tag = rest.trim();
    if (tag && tag !== '*' && this.tagName !== tag.toUpperCase()) return false;
    for (const attrExpr of attrMatches) {
      const m = attrExpr.match(/^([A-Za-z0-9_-]+)\s*(\*=|=)\s*"([^"]*)"(?:\s*i)?$/);
      if (m) {
        const [, aname, op, aval] = m;
        const actual = aname === 'value' ? (this.value || this.getAttribute('value') || '') : (this.getAttribute(aname) || '');
        const ci = attrExpr.endsWith(' i');
        const a = ci ? actual.toLowerCase() : actual;
        const b = ci ? aval.toLowerCase() : aval;
        if (op === '=' && a !== b) return false;
        if (op === '*=' && !a.includes(b)) return false;
      } else {
        if (!this.hasAttribute(attrExpr)) return false;
      }
    }
    return true;
  }
  allDescendants(out = []) {
    for (const c of this.children) {
      out.push(c);
      c.allDescendants(out);
    }
    return out;
  }
  querySelectorAll(selectorList) {
    const parts = selectorList.split(',').map(s => s.trim()).filter(Boolean);
    const nodes = this.allDescendants();
    const res = [];
    for (const sel of parts) {
      if (sel.includes(' ')) {
        const chain = sel.split(/\s+/).filter(Boolean);
        let frontier = [this];
        for (const part of chain) {
          const next = [];
          for (const anc of frontier) {
            for (const desc of anc.allDescendants()) {
              if (desc.matchesSingle(part) && !next.includes(desc)) next.push(desc);
            }
          }
          frontier = next;
        }
        for (const found of frontier) {
          if (!res.includes(found)) res.push(found);
        }
      } else {
        for (const n of nodes) {
          if (n.matchesSingle(sel) && !res.includes(n)) res.push(n);
        }
      }
    }
    return res;
  }
  querySelector(selectorList) {
    const all = this.querySelectorAll(selectorList);
    return all.length ? all[0] : null;
  }
}

const root = new FakeElement({ tag: 'HTML', children: payload.dom.nodes || [] });
const midrollsRecorded = [];
global.__onAddMidroll = () => {
  const inp = root.querySelector('#ad-break-timestamp-input');
  if (inp) {
    midrollsRecorded.push(inp.value);
    inp.parentElement.children.push(new FakeElement({ tag: 'YTCP-AD-BREAK-ROW', attrs: { 'data-ad-break-timestamp': inp.value } }));
  }
};
global.__onConfirmReceipt = () => {
  if (payload.dom.confirmVideoId) {
    root.children.push(new FakeElement({
      tag: 'YTCP-VIDEO-SHARE-DIALOG',
      innerText: 'Video saved! Your video will be processed shortly.',
      children: [{
        tag: 'A',
        attrs: { href: `https://youtu.be/${payload.dom.confirmVideoId}` },
        text: `https://youtu.be/${payload.dom.confirmVideoId}`
      }]
    }));
  }
};
global.__onCloseDialog = () => {
  root.children = root.children.filter(c => !(c.tagName === 'YTCP-DIALOG' && c.hasAttribute('open')));
};
global.__onOpenCreateMenu = () => {
  const menu = root.querySelector('tp-yt-paper-dialog.ytcp-text-menu');
  if (menu) {
    delete menu.attrs['hidden'];
    menu.style.display = 'block';
  }
};
global.__onOpenUploadDialog = () => {
  if (!root.querySelector('ytcp-uploads-dialog')) {
    root.children.push(new FakeElement({
      tag: 'YTCP-UPLOADS-DIALOG',
      children: [{
        tag: 'INPUT',
        attrs: { type: 'file', name: 'Filedata' }
      }]
    }));
  }
};
global.__onReopenDraftOnReview = () => {
  const dlg = root.querySelector('ytcp-uploads-dialog');
  const inner = dlg && dlg.querySelector('tp-yt-paper-dialog');
  if (inner) {
    inner.style.display = 'block';
    inner.rect = { w: 960, h: 689 };
  }
};
global.__onSwitchToDetails = () => {
  const dlg = root.querySelector('ytcp-uploads-dialog');
  if (!dlg) return;
  const rev = dlg.querySelector('[test-id="REVIEW"]');
  const det = dlg.querySelector('[test-id="DETAILS"]');
  if (rev) delete rev.attrs['active'];
  if (det) det.attrs['active'] = '';
  const inner = dlg.querySelector('tp-yt-paper-dialog') || dlg;
  inner.children.push(new FakeElement({
    tag: 'DIV', id: 'textbox',
    attrs: { contenteditable: 'true', 'aria-label': '添加一个可描述你视频的标题', 'aria-disabled': 'false' },
    text: 'test',
  }));
  inner.children.push(new FakeElement({
    tag: 'DIV', id: 'textbox',
    attrs: { contenteditable: 'true', 'aria-label': '向观看者介绍你的视频', 'aria-disabled': 'false' },
    text: '',
  }));
  inner.children.push(new FakeElement({
    tag: 'TP-YT-PAPER-RADIO-BUTTON',
    attrs: { name: 'VIDEO_MADE_FOR_KIDS_NOT_MFK', role: 'radio', 'aria-checked': 'false' },
  }));
};

global.getComputedStyle = (el) => ({
  display: (el && el.style && el.style.display) || 'block',
  visibility: (el && el.style && el.style.visibility) || 'visible',
});
global.window = {
  location: { href: payload.dom.url || '' },
  ytcfg: payload.dom.ytcfgChannelId ? { get: (k) => (k === 'CHANNEL_ID' ? payload.dom.ytcfgChannelId : null) } : undefined
};
global.document = {
  title: payload.dom.title || 'YouTube Studio',
  body: { innerText: payload.dom.bodyText || '' },
  querySelector: (s) => root.querySelector(s),
  querySelectorAll: (s) => root.querySelectorAll(s),
};

const fn = eval('(' + payload.js + ')');
const result = fn(...(payload.args || []));

const serialize = (el) => ({
  tag: el.tagName.toLowerCase(),
  id: el.id,
  attrs: el.attrs,
  style: el.style,
  classes: [...el.classes],
  text: el.textContent,
  innerText: el.innerText,
  value: el.value,
  checked: el.checked,
  disabled: el.disabled,
  videoId: el.videoId,
  video: el.video,
  rect: el.rect,
  clicks: el.clicks,
  events: el.events,
  matchSelectors: el.matchSelectors,
  children: el.children.map(serialize),
});

process.stdout.write(JSON.stringify({
  result,
  midrollsRecorded,
  dom: Object.assign({}, payload.dom, { nodes: root.children.map(serialize) }),
}));
