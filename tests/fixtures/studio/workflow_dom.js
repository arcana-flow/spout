
const fs = require('fs');
const payload = JSON.parse(fs.readFileSync(0, 'utf8'));
const statePath = payload.statePath;
const state = JSON.parse(fs.readFileSync(statePath, 'utf8'));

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
    this.disabled = Boolean(spec.disabled);
    this.complete = Boolean(spec.src);
    this.naturalWidth = spec.src ? 320 : 0;
    this.src = spec.src || '';
    this.videoId = spec.videoId !== undefined ? spec.videoId : undefined;
    this.video = spec.video !== undefined ? spec.video : undefined;
    this.rect = spec.rect !== undefined ? spec.rect : null;
    this.parentElement = null;
    this.children = (spec.children || []).map(c => {
      const child = new FakeElement(c);
      child.parentElement = this;
      return child;
    });
  }
  getBoundingClientRect() {
    if (this.rect) return { width: this.rect.w, height: this.rect.h, x: this.rect.x || 0, y: this.rect.y || 0 };
    return { width: 120, height: 28, x: 0, y: 0 };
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
  focus() {}
  dispatchEvent(_ev) {}
  click() {
    if (this.tagName === 'TP-YT-PAPER-RADIO-BUTTON' || this.tagName === 'YTCP-CHECKBOX-LIT' || this.attrs.role === 'radio') {
      this.checked = true;
      this.attrs['checked'] = '';
      this.attrs['aria-checked'] = 'true';
    }
    const hook = this.attrs['data-hook'];
    if (hook && global.__hooks[hook]) {
      global.__hooks[hook](this);
    }
  }
  matchesSingle(sel) {
    sel = sel.trim();
    if (!sel || sel.includes(' ')) return false;
    let rest = sel;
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
    for (const cm of [...rest.matchAll(/\.([A-Za-z0-9_-]+)/g)]) {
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
      } else if (!this.hasAttribute(attrExpr)) {
        return false;
      }
    }
    return true;
  }
  matchesChain(chain) {
    const parts = chain.trim().split(/\s+/).filter(Boolean);
    if (parts.length === 0) return false;
    if (!this.matchesSingle(parts[parts.length - 1])) return false;
    let cur = this.parentElement;
    for (let i = parts.length - 2; i >= 0; i--) {
      let found = false;
      while (cur) {
        if (cur.matchesSingle(parts[i])) { found = true; cur = cur.parentElement; break; }
        cur = cur.parentElement;
      }
      if (!found) return false;
    }
    return true;
  }
  querySelectorAll(selectorList) {
    const chains = selectorList.split(',').map(s => s.trim()).filter(Boolean);
    const out = [];
    const walk = (node) => {
      for (const ch of node.children) {
        if (chains.some(c => ch.matchesChain(c))) out.push(ch);
        walk(ch);
      }
    };
    walk(this);
    return out;
  }
  querySelector(selectorList) {
    return this.querySelectorAll(selectorList)[0] || null;
  }
}

// Advance asynchronous multi-poll state transitions by 1 tick on every DOM evaluation.
const tick = () => {
  if (state.create_menu_ticks > 0 && state.create_menu_ticks < 2) state.create_menu_ticks += 1;
  if (state.picker_ticks > 0 && state.picker_ticks < 2) state.picker_ticks += 1;
  if (state.details_ticks > 0 && state.details_ticks < 2) state.details_ticks += 1;
  if (state.pending_next_step) {
    state.step_transition_ticks += 1;
    if (state.step_transition_ticks >= 2) {
      state.wizard_step = state.pending_next_step;
      state.pending_next_step = null;
      state.step_transition_ticks = 0;
    }
  }
  if (state.mon_dropdown_ticks > 0 && state.mon_dropdown_ticks < 2) state.mon_dropdown_ticks += 1;
  if (state.midroll_modal_ticks > 0 && state.midroll_modal_ticks < 2) state.midroll_modal_ticks += 1;
  if (state.ad_none_checked && state.ad_submit_ticks < 2) state.ad_submit_ticks += 1;
  if (state.sched_radio_ticks > 0 && state.sched_radio_ticks < 2) state.sched_radio_ticks += 1;
  if (state.reopen_ticks > 0) {
    state.reopen_ticks += 1;
    if (state.reopen_ticks >= 2) {
      state.wizard_open = true;
      state.details_ticks = 2;
      state.wizard_step = state.reopen_initial_step || 'visibility';
      state.reopen_ticks = 0;
    }
  }
  if (state.submit_ticks > 0) {
    state.submit_ticks += 1;
    if (state.submit_ticks >= 2) {
      state.submit_ticks = 0;
      state.upload_percent = 100;
      if (state.receipt_mode === 'dialog') {
        state.receipt_visible = true;
        state.wizard_open = false;
        state.picker_ticks = 0;
      } else if (state.receipt_mode === 'still_processing') {
        // Real Chrome 158 private save: upload dialog stays mounted behind
        // ytcp-uploads-still-processing-dialog (zero <a> links, Polymer videoId + draftStatus=NONE).
        state.still_processing_visible = true;
        state.wizard_open = true;
        state.done_disabled = true;
      } else if (state.receipt_mode === 'row_closed') {
        state.wizard_open = false;
        state.picker_ticks = 0;
        state.receipt_visible = false;
        const vid = state.draft_video_id;
        const visLabel = state.visibility_selected === 'public' ? '公开'
          : state.visibility_selected === 'unlisted' ? '不公开列出' : '私享';
        if ((state.row_save_delay_ticks || 0) > 0) {
          // Simulate Studio content table taking extra ticks to flip row from 草稿 -> 私享.
          state.row_pending_save_ticks = state.row_save_delay_ticks;
          state.row_pending_vis = visLabel;
          const existing = state.rows.find(r => r.video_id === vid);
          if (!existing) {
            state.rows.unshift({
              video_id: vid,
              title: state.title || 'Untitled',
              visibility_text: '草稿',
              is_draft: true,
              task_token: ''
            });
          }
        } else {
          const existing = state.rows.find(r => r.video_id === vid);
          if (existing) {
            existing.is_draft = false;
            existing.visibility_text = visLabel;
            existing.title = state.title || existing.title;
          } else {
            state.rows.unshift({
              video_id: vid,
              title: state.title || 'Untitled',
              visibility_text: visLabel,
              is_draft: false,
              task_token: ''
            });
          }
        }
      } else if (state.receipt_mode === 'still_draft') {
        // Click happened, upload reached 100%, but Studio still keeps the open dialog as a draft
        // with no positive receipt and no explicit rejection (mirrors live Chrome 158 JUmN4yXUIas).
        state.receipt_visible = false;
        state.wizard_open = true;
      }
    }
  }
  if ((state.row_pending_save_ticks || 0) > 0) {
    state.row_pending_save_ticks -= 1;
    if (state.row_pending_save_ticks === 0) {
      const vid = state.draft_video_id;
      const existing = state.rows.find(r => r.video_id === vid);
      if (existing) {
        existing.is_draft = false;
        existing.visibility_text = state.row_pending_vis || '私享';
        existing.title = state.title || existing.title;
      }
    }
  }
  if ((state.nav_delay_ticks || 0) > 0) {
    state.nav_delay_ticks -= 1;
    if (state.nav_delay_ticks === 0) {
      const t = state.tabs[payload.tabId];
      if (t) {
        t.url = `https://studio.youtube.com/channel/${state.hydrated_channel_id || state.channel_id}/videos/upload`;
        t.nav_loading = false;
      }
    }
  }
  if ((state.late_draft_id_ticks || 0) > 0 && state.visibility_selected) {
    state.upload_percent = 100;
    state.late_draft_id_ticks -= 1;
  }
};

tick();

const tab = state.tabs[payload.tabId] || { url: `https://studio.youtube.com/channel/${state.channel_id}/videos/upload`, is_list_tab: false };

const buildNodes = () => {
  const nodes = [];
  // Studio header with Create button (zh-Hans-CN localized when state.locale === 'zh')
  const createLabel = state.locale === 'zh' ? '创建' : 'Create';
  const uploadMenuLabel = state.locale === 'zh' ? '上传视频' : 'Upload videos';
  nodes.push({
    tag: 'HEADER',
    children: [
      { tag: 'YTCP-BUTTON', id: 'create-icon-btn', attrs: { 'aria-label': createLabel, 'data-hook': 'open_create_menu' }, text: createLabel }
    ]
  });
  if (state.create_menu_ticks >= 2 && !state.wizard_open && state.picker_ticks === 0) {
    nodes.push({
      tag: 'TP-YT-PAPER-LISTBOX',
      classes: ['ytcp-text-menu'],
      children: [
        { tag: 'TP-YT-PAPER-ITEM', attrs: { 'test-id': 'upload-videos-menu-item', 'data-hook': 'click_upload_menu' }, text: uploadMenuLabel }
      ]
    });
  }

  // Channel video rows (always visible in content list background or list tab)
  for (const row of state.rows) {
    const rowChildren = [
      { tag: 'A', id: 'video-title', text: row.title || '' },
      { tag: 'SPAN', classes: ['label-span', 'visibility-label'], text: row.visibility_text || (row.is_draft ? '草稿' : '私享') }
    ];
    const rowAttrs = {};
    if (row.task_token) {
      rowAttrs['data-task-token'] = row.task_token;
    }
    if (row.is_draft) {
      rowChildren.push({
        tag: 'YTCP-BUTTON',
        classes: ['edit-draft-button'],
        attrs: { 'data-hook': 'reopen_draft', 'data-row-vid': row.video_id },
        text: state.locale === 'zh' ? '编辑草稿' : 'Edit draft'
      });
    }
    nodes.push({
      tag: 'YTCP-VIDEO-ROW',
      attrs: rowAttrs,
      video: { videoId: row.video_id },
      innerText: `${row.title || ''} ${row.visibility_text || ''} ${row.is_draft ? (state.locale === 'zh' ? '编辑草稿' : 'Edit draft') : ''}`,
      children: rowChildren
    });
  }

  // Upload wizard dialog (only on primary tab, not fresh list tab)
  if (!tab.is_list_tab && (state.wizard_open || state.picker_ticks >= 2)) {
    const dlgChildren = [];
    if (state.picker_ticks >= 2 && state.details_ticks < 2 && !state.wizard_open) {
      dlgChildren.push({
        tag: 'INPUT',
        attrs: { type: 'file', name: 'Filedata' },
        text: 'Select files'
      });
    } else if (state.wizard_open) {
      if (state.thumbnail_files.length) {
        dlgChildren.push({
          tag: 'YTCP-VIDEO-THUMBNAIL-EDITOR',
          children: [{ tag: 'IMG', src: 'https://example.test/custom-thumbnail.png' }]
        });
      }
      const steps = state.monetized
        ? [
            ['DETAILS', 'details'],
            ['MONETIZATION', 'monetization'],
            ['CONTENT_RATINGS', 'ad_suitability'],
            ['VIDEO_ELEMENTS', 'video_elements'],
            ['CHECKS', 'checks'],
            ['REVIEW', 'visibility']
          ]
        : [
            ['DETAILS', 'details'],
            ['VIDEO_ELEMENTS', 'video_elements'],
            ['CHECKS', 'checks'],
            ['REVIEW', 'visibility']
          ];
      dlgChildren.push({
        tag: 'YTCP-STEPPER',
        children: steps.map(([tid, key]) => {
          const attrs = {
            'test-id': tid,
            state: state.wizard_step === key ? 'active' : 'incomplete',
            'data-hook': tid === 'DETAILS' ? 'switch_to_details' : ''
          };
          if (state.wizard_step === key) attrs['active'] = '';
          return {
            tag: 'BUTTON',
            classes: ['step'],
            attrs,
            text: tid
          };
        })
      });
      const draftIdVisibleNow = Boolean(state.draft_video_id) && !((state.late_draft_id_ticks || 0) > 0);
      if (draftIdVisibleNow) {
        dlgChildren.push({
          tag: 'A',
          attrs: { href: `https://youtu.be/${state.draft_video_id}` },
          text: `https://youtu.be/${state.draft_video_id}`
        });
      }
      dlgChildren.push({
        tag: 'YTCP-VIDEO-UPLOAD-PROGRESS',
        innerText: `${state.upload_percent}% uploaded`,
        children: [
          { tag: 'DIV', attrs: { role: 'progressbar', 'aria-valuenow': String(state.upload_percent) } }
        ]
      });

      if (state.wizard_step === 'details' && state.details_ticks >= 2) {
        dlgChildren.push({
          tag: 'YTCP-VIDEO-TITLE',
          children: [{ tag: 'DIV', id: 'textbox', attrs: { contenteditable: 'true' }, text: state.title }]
        });
        dlgChildren.push({
          tag: 'YTCP-VIDEO-DESCRIPTION',
          children: [{ tag: 'DIV', id: 'textbox', attrs: { contenteditable: 'true' }, text: state.description }]
        });
        dlgChildren.push({
          tag: 'TP-YT-PAPER-RADIO-BUTTON',
          checked: state.audience === 'made_for_kids',
          attrs: { name: 'VIDEO_MADE_FOR_KIDS_MFK', 'data-hook': 'pick_mfk' },
          text: 'Yes, made for kids'
        });
        dlgChildren.push({
          tag: 'TP-YT-PAPER-RADIO-BUTTON',
          checked: state.audience === 'not_made_for_kids',
          attrs: { name: 'VIDEO_MADE_FOR_KIDS_NOT_MFK', 'data-hook': 'pick_not_mfk' },
          text: 'No, not made for kids'
        });
        dlgChildren.push({
          tag: 'INPUT',
          id: 'file-loader',
          attrs: { type: 'file', accept: 'image/*' }
        });
        dlgChildren.push({
          tag: 'YTCP-BUTTON',
          id: 'next-button',
          attrs: { 'data-hook': 'next_step' },
          text: state.locale === 'zh' ? '继续' : 'Next'
        });
      } else if (state.wizard_step === 'monetization') {
        dlgChildren.push({
          tag: 'YTCP-VIDEO-MONETIZATION',
          children: [
            { tag: 'DIV', id: 'trigger', attrs: { 'data-hook': 'open_mon_dd' }, text: 'Select' }
          ]
        });
        if (state.mon_dropdown_ticks >= 2) {
          dlgChildren.push({
            tag: 'TP-YT-PAPER-RADIO-BUTTON',
            checked: state.mon_on_selected,
            attrs: { name: 'MONETIZATION_ON', 'data-hook': 'select_mon_on' },
            text: 'On'
          });
          dlgChildren.push({
            tag: 'YTCP-BUTTON',
            id: 'save-button',
            attrs: { label: 'Done', 'data-hook': 'mon_done' },
            text: 'Done'
          });
        }
        if (state.monetization_branches) {
          dlgChildren.push({
            tag: 'TP-YT-PAPER-RADIO-BUTTON',
            id: 'auto-midrolls-radio',
            attrs: { name: 'AUTO_MIDROLLS', 'data-branch-id': 'auto_midrolls', 'data-hook': 'branch_auto' },
            text: 'Automatic mid-rolls'
          });
          dlgChildren.push({
            tag: 'YTCP-BUTTON',
            id: 'manage-midrolls-button',
            attrs: { 'data-branch-id': 'manual_midroll_editor', 'data-hook': 'open_midrolls' },
            text: 'Manage mid-rolls'
          });
        } else if (state.mon_done) {
          dlgChildren.push({
            tag: 'YTCP-BUTTON',
            id: 'manage-midrolls-button',
            attrs: { 'data-hook': 'open_midrolls' },
            text: 'Manage mid-rolls'
          });
        }
        if (state.mon_done && !state.monetization_branches) {
          dlgChildren.push({ tag: 'TP-YT-PAPER-RADIO-BUTTON', id: 'auto-midrolls-radio',
            attrs: { name: 'AUTO_MIDROLLS', 'data-hook': 'branch_auto' },
            checked: state.branch_selected === 'auto_midrolls' });
        }
        if (state.midroll_modal_ticks >= 2 && !state.midrolls_saved) {
          const editorChildren = [];
          for (const slot of state.midrolls_added) {
            editorChildren.push({ tag: 'YTCP-AD-BREAK-ROW', attrs: { 'data-ad-break-timestamp': slot } });
          }
          editorChildren.push(
            { tag: 'INPUT', id: 'ad-break-timestamp-input', value: state.midroll_input || '' },
            { tag: 'YTCP-CHECKBOX-LIT', id: 'auto-midrolls-checkbox', checked: true },
            { tag: 'YTCP-BUTTON', id: 'add-ad-break-button', attrs: { 'data-hook': 'add_midroll' }, text: 'Add break' },
            { tag: 'YTCP-BUTTON', id: 'save-midrolls-button', attrs: { 'data-hook': 'save_midrolls' }, text: 'Continue' }
          );
          dlgChildren.push({ tag: 'DIV', attrs: { role: 'dialog', 'aria-label': 'Mid-roll ad slots' }, children: editorChildren });
        }
        dlgChildren.push({
          tag: 'YTCP-BUTTON',
          id: 'next-button',
          attrs: { 'data-hook': 'next_step' },
          text: 'Next'
        });
      } else if (state.wizard_step === 'ad_suitability') {
        const submitAttrs = { 'data-hook': 'submit_ad_rating' };
        if (state.ad_submit_ticks < 2) submitAttrs['aria-disabled'] = 'true';
        dlgChildren.push({
          tag: 'YTCP-CHECKBOX-LIT',
          id: 'none-of-the-above',
          checked: state.ad_none_checked,
          attrs: { 'data-hook': 'check_ad_none' },
          text: 'None of the above'
        });
        dlgChildren.push(state.ad_submitted ? { tag: 'DIV', text: 'Safe for ads' } : {
          tag: 'BUTTON', attrs: submitAttrs, text: 'Submit rating'
        });
        dlgChildren.push({
          tag: 'YTCP-BUTTON',
          id: 'next-button',
          attrs: Object.assign({ 'data-hook': 'next_step' }, state.ad_submitted ? {} : { 'aria-disabled': 'true' }),
          text: 'Next'
        });
      } else if (state.wizard_step === 'video_elements' || state.wizard_step === 'checks') {
        dlgChildren.push({
          tag: 'DIV',
          attrs: { 'test-id': 'checks-status' },
          text: 'Checks complete. No issues found.'
        });
        dlgChildren.push({
          tag: 'YTCP-BUTTON',
          id: 'next-button',
          attrs: { 'data-hook': 'next_step' },
          text: state.locale === 'zh' ? '继续' : 'Next'
        });
      } else if (state.wizard_step === 'visibility') {
        dlgChildren.push({
          tag: 'TP-YT-PAPER-RADIO-BUTTON',
          checked: state.visibility_selected === 'private',
          attrs: { name: 'PRIVATE', 'data-hook': 'vis_private' },
          text: 'Private'
        });
        dlgChildren.push({
          tag: 'TP-YT-PAPER-RADIO-BUTTON',
          checked: state.visibility_selected === 'unlisted',
          attrs: { name: 'UNLISTED', 'data-hook': 'vis_unlisted' },
          text: 'Unlisted'
        });
        dlgChildren.push({
          tag: 'TP-YT-PAPER-RADIO-BUTTON',
          checked: state.visibility_selected === 'public',
          attrs: { name: 'PUBLIC', 'data-hook': 'vis_public' },
          text: 'Public'
        });
        dlgChildren.push({
          tag: 'TP-YT-PAPER-RADIO-BUTTON',
          id: 'schedule-radio-button',
          checked: state.sched_radio_ticks > 0,
          attrs: { name: 'SCHEDULE', 'data-hook': 'expand_sched' },
          text: 'Schedule'
        });
        if (state.sched_radio_ticks >= 2) {
          dlgChildren.push({
            tag: 'DIV',
            id: 'datepicker-trigger',
            children: [{ tag: 'INPUT', attrs: { 'aria-label': 'date' }, value: state.sched_date }]
          });
          dlgChildren.push({
            tag: 'DIV',
            id: 'time-of-day-trigger',
            children: [{ tag: 'INPUT', attrs: { 'aria-label': 'time' }, value: state.sched_time }]
          });
          dlgChildren.push({
            tag: 'SELECT',
            id: 'timezone-select-button',
            attrs: { 'aria-label': 'time zone' },
            value: state.sched_tz
          });
        }
        dlgChildren.push({
          tag: 'YTCP-BUTTON',
          id: 'done-button',
          attrs: { 'data-hook': 'submit_done' },
          text: state.locale === 'zh' ? '保存' : 'Save'
        });
      }
    }
    nodes.push({
      tag: 'YTCP-UPLOADS-DIALOG',
      children: [{ tag: 'TP-YT-PAPER-DIALOG', id: 'dialog', children: dlgChildren }]
    });
  }

  // Post-submit confirmation dialogs
  if (!tab.is_list_tab && state.receipt_visible) {
    nodes.push({
      tag: 'YTCP-VIDEO-SHARE-DIALOG',
      innerText: state.sched_radio_ticks > 0 ? 'Your video will be published on December 1' : `Video saved. Your video is set to ${state.visibility_selected}.`,
      children: [
        { tag: 'A', attrs: { href: `https://youtu.be/${state.draft_video_id}` }, text: `https://youtu.be/${state.draft_video_id}` }
      ]
    });
  }
  if (!tab.is_list_tab && state.still_processing_visible) {
    // Include realistic 4px ytcp-uploads-dialog top loading bar (value="0") that must be ignored!
    nodes.push({
      tag: 'TP-YT-PAPER-PROGRESS',
      classes: ['style-scope', 'ytcp-uploads-dialog'],
      attrs: { value: '0' },
      rect: { w: 960, h: 4 }
    });
    const visEnum = state.visibility_selected === 'public' ? 'VIDEO_USER_SET_VISIBILITY_PUBLIC'
      : state.visibility_selected === 'unlisted' ? 'VIDEO_USER_SET_VISIBILITY_UNLISTED'
      : 'VIDEO_USER_SET_VISIBILITY_PRIVATE';
    nodes.push({
      tag: 'YTCP-UPLOADS-STILL-PROCESSING-DIALOG',
      videoId: state.draft_video_id,
      video: {
        videoId: state.draft_video_id,
        channelId: state.hydrated_channel_id || state.channel_id,
        draftStatus: 'DRAFT_STATUS_NONE',
        visibility: { userSetVisibility: visEnum }
      },
      innerText: `正在处理视频\n系统仍在处理你私享视频的标清 (SD) 画质。\n${state.title || ''}\n检查完毕。未发现任何问题。\n关闭`,
      children: [
        {
          tag: 'TP-YT-PAPER-DIALOG',
          id: 'dialog',
          attrs: { 'aria-modal': 'true' },
          innerText: `正在处理视频\n系统仍在处理你私享视频的标清 (SD) 画质。\n${state.title || ''}\n检查完毕。未发现任何问题。\n关闭`,
          children: [
            { tag: 'IMG', attrs: { src: `https://i9.ytimg.com/vi/${state.draft_video_id}/mqdefault.jpg` } }
          ]
        }
      ]
    });
  }

  return nodes;
};

const root = new FakeElement({ tag: 'BODY', children: buildNodes() });
const collectText = (n) => [n.innerText || n.textContent || '', ...n.children.map(collectText)].filter(Boolean).join(' ');
root.innerText = collectText(root);

const effectiveChannelId = tab.nav_loading ? null : (state.hydrated_channel_id || state.channel_id);
global.window = {
  location: { href: tab.nav_loading ? 'about:blank' : tab.url },
  ytcfg: effectiveChannelId ? { get: (k) => (k === 'CHANNEL_ID' ? effectiveChannelId : null) } : undefined
};
global.document = {
  title: 'Channel content - YouTube Studio',
  body: root,
  querySelector: (s) => root.querySelector(s),
  querySelectorAll: (s) => root.querySelectorAll(s),
  execCommand: () => false
};

global.__hooks = {
  open_create_menu: () => { if (state.create_menu_ticks === 0) state.create_menu_ticks = 1; },
  click_upload_menu: () => { if (state.picker_ticks === 0) state.picker_ticks = 1; },
  switch_to_details: () => { state.wizard_step = 'details'; state.details_ticks = 2; },
  pick_mfk: () => { state.audience = 'made_for_kids'; },
  pick_not_mfk: () => { state.audience = 'not_made_for_kids'; },
  open_mon_dd: () => { if (state.mon_dropdown_ticks === 0) state.mon_dropdown_ticks = 1; },
  select_mon_on: () => { state.mon_on_selected = true; },
  mon_done: () => { state.mon_done = true; state.mon_configure_calls = (state.mon_configure_calls || 0) + 1; },
  branch_auto: () => { state.branch_selected = 'auto_midrolls'; },
  open_midrolls: () => {
    state.branch_selected = 'manual_midroll_editor';
    if (state.midroll_modal_ticks === 0) state.midroll_modal_ticks = 1;
  },
  add_midroll: () => {
    const inp = document.querySelector('#ad-break-timestamp-input');
    if (inp && inp.value) state.midrolls_added.push(inp.value);
  },
  save_midrolls: () => { state.midrolls_saved = true; },
  check_ad_none: () => { state.ad_none_checked = true; },
  submit_ad_rating: () => {
    state.ad_submitted = true;
    state.ad_submit_calls = (state.ad_submit_calls || 0) + 1;
  },
  vis_private: () => { state.visibility_selected = 'private'; },
  vis_unlisted: () => { state.visibility_selected = 'unlisted'; },
  vis_public: () => { state.visibility_selected = 'public'; },
  expand_sched: () => { if (state.sched_radio_ticks === 0) state.sched_radio_ticks = 1; },
  reopen_draft: (el) => {
    const rv = el.getAttribute('data-row-vid');
    if (rv) {
      state.draft_video_id = rv;
      state.reopen_ticks = 1;
    }
  },
  next_step: () => {
    const order = state.monetized
      ? ['details', 'monetization', 'ad_suitability', 'video_elements', 'checks', 'visibility']
      : ['details', 'video_elements', 'checks', 'visibility'];
    const idx = order.indexOf(state.wizard_step);
    if (idx >= 0 && idx + 1 < order.length) {
      state.pending_next_step = order[idx + 1];
      state.step_transition_ticks = 0;
    }
  },
  submit_done: () => {
    state.submit_clicks += 1;
    if (state.disconnect_after_submit) {
      state.trigger_disconnect = 'simulated browser disconnect after final Save click';
      return;
    }
    state.submit_ticks = 1;
  }
};

const fn = eval('(' + payload.fn + ')');
const result = fn(...(payload.args || []));

// Persist any direct text/input edits made by bridge JS back into durable DOM state.
const titleEl = document.querySelector('ytcp-video-title #textbox');
if (titleEl && titleEl.textContent) state.title = titleEl.textContent;
const descEl = document.querySelector('ytcp-video-description #textbox');
if (descEl && descEl.textContent) state.description = descEl.textContent;
const dateEl = document.querySelector('#datepicker-trigger input');
const midrollInput = document.querySelector('#ad-break-timestamp-input');
if (midrollInput) state.midroll_input = midrollInput.value;
if (dateEl && dateEl.value) state.sched_date = dateEl.value;
const timeEl = document.querySelector('#time-of-day-trigger input');
if (timeEl && timeEl.value) state.sched_time = timeEl.value;
const tzEl = document.querySelector('#timezone-select-button');
if (tzEl && tzEl.value) state.sched_tz = tzEl.value;

const disconnectMsg = state.trigger_disconnect || null;
state.trigger_disconnect = null;
fs.writeFileSync(statePath, JSON.stringify(state));
process.stdout.write(JSON.stringify({ result, disconnect: disconnectMsg }));
