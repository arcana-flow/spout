//! Full-stack production-bridge end-to-end integration tests for ADR 0005.
//!
//! Unlike the offline fake-bridge tests in `tests/studio.rs`, every test in this file runs:
//!   REAL `spout` binary
//!   -> REAL `ProcessStudioBridge` (NDJSON stdio + wall-clock timeouts)
//!   -> REAL production `bridge/studio_bridge.py` (`StudioBridgeRuntime`)
//!   -> REAL JavaScript snippets inside `bridge/studio_bridge.py` executed in `node`
//!      against a persistent, stateful, multi-step asynchronous YouTube Studio DOM!

#![recursion_limit = "256"]

use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::thread;

use serde_json::{Value, json};
use tempfile::TempDir;

type HttpHandler = Arc<dyn Fn(&str, &str, &str) -> (u16, String) + Send + Sync>;

struct LocalHttpServer {
    base_url: String,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl LocalHttpServer {
    fn start(handler: HttpHandler) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind local test server");
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);

        let handle = thread::spawn(move || {
            while !stop_bg.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let mut buf = vec![0u8; 65536];
                        let n = stream.read(&mut buf).unwrap_or(0);
                        let req_text = String::from_utf8_lossy(&buf[..n]);
                        let first_line = req_text.lines().next().unwrap_or("");
                        let mut parts = first_line.split_whitespace();
                        let method = parts.next().unwrap_or("GET");
                        let path = parts.next().unwrap_or("/");
                        let body = req_text
                            .split_once("\r\n\r\n")
                            .map(|(_, b)| b)
                            .unwrap_or("");
                        let (status, resp_body) = handler(method, path, body);
                        let reason = match status {
                            200 => "OK",
                            400 => "Bad Request",
                            404 => "Not Found",
                            _ => "Error",
                        };
                        let resp = format!(
                            "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                            resp_body.len()
                        );
                        let _ = stream.write_all(resp.as_bytes());
                        let _ = stream.flush();
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(std::time::Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            base_url: format!("http://127.0.0.1:{}", addr.port()),
            stop,
            handle: Some(handle),
        }
    }

    fn cdp_server(browser_label: &str) -> Self {
        let label = browser_label.to_string();
        Self::start(Arc::new(move |_, path, _| {
            if path == "/json/version" {
                (
                    200,
                    json!({
                        "Browser": label,
                        "Protocol-Version": "1.3",
                        "webSocketDebuggerUrl": "ws://127.0.0.1:9222/devtools/browser/e2e-mock"
                    })
                    .to_string(),
                )
            } else {
                (404, "{}".to_string())
            }
        }))
    }
}

impl Drop for LocalHttpServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

/// Persistent Node.js DOM engine that executes the REAL JS strings sent by
/// `bridge/studio_bridge.py` against a realistic multi-step async YouTube Studio DOM.
const NODE_STUDIO_DOM_ENGINE: &str = r##"
const fs = require('fs');
const payload = JSON.parse(fs.readFileSync(0, 'utf8'));
const statePath = payload.statePath;
const state = JSON.parse(fs.readFileSync(statePath, 'utf8'));

class FakeEvent {
  constructor(type, opts) { this.type = type; this.bubbles = Boolean(opts && opts.bubbles); }
}
global.Event = FakeEvent;

class FakeElement {
  constructor(spec) {
    this.tagName = (spec.tag || 'DIV').toUpperCase();
    this.id = spec.id || '';
    this.attrs = Object.assign({}, spec.attrs || {});
    this.style = Object.assign({}, spec.style || {});
    this.classes = new Set(spec.classes || []);
    this.textContent = spec.text || '';
    this.innerText = spec.innerText !== undefined ? spec.innerText : (spec.text || '');
    this.value = spec.value !== undefined ? spec.value : '';
    this.checked = Boolean(spec.checked);
    this.disabled = Boolean(spec.disabled);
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
            attrs: { name: 'MONETIZATION_ON' },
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
          for (const slot of state.midrolls_added) {
            dlgChildren.push({ tag: 'YTCP-AD-BREAK-ROW', attrs: { 'data-ad-break-timestamp': slot } });
          }
          dlgChildren.push({ tag: 'INPUT', id: 'ad-break-timestamp-input', value: state.midroll_input || '' });
          dlgChildren.push({ tag: 'YTCP-BUTTON', id: 'add-ad-break-button', attrs: { 'data-hook': 'add_midroll' }, text: 'Add break' });
          dlgChildren.push({ tag: 'YTCP-BUTTON', id: 'save-midrolls-button', attrs: { 'data-hook': 'save_midrolls' }, text: 'Continue' });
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
        dlgChildren.push({
          tag: 'YTCP-BUTTON',
          id: 'submit-questionnaire-button',
          attrs: submitAttrs,
          text: 'Submit rating'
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
      innerText: state.sched_radio_ticks > 0 ? 'Video scheduled' : `Video saved. Your video is set to ${state.visibility_selected}.`,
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
  submit_ad_rating: () => { state.ad_submitted = true; },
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
"##;

/// Python `browser_use` test shim on PYTHONPATH matching the verified `browser-use==0.13.14`
/// contract (`BrowserSession(cdp_url=..., keep_alive=True)`, `start()`, `new_page()`, `get_pages()`,
/// `get_or_create_cdp_session(target_id=..., focus=False)`, `stop()`). Delegates EVERY `evaluate()`
/// directly to `NODE_STUDIO_DOM_ENGINE` so the REAL JS in `bridge/studio_bridge.py` executes!
const BROWSER_USE_NODE_SHIM_PY: &str = r##"
import json
import os
import subprocess

STATE_PATH = os.environ["SPOUT_E2E_STATE_FILE"]
ENGINE_PATH = os.environ["SPOUT_E2E_NODE_ENGINE"]
LOG_PATH = os.environ["SPOUT_E2E_LIFECYCLE_LOG"]

def _log(entry):
    with open(LOG_PATH, "a", encoding="utf-8") as f:
        f.write(json.dumps(entry) + "\n")

def _load_state():
    with open(STATE_PATH, "r", encoding="utf-8") as f:
        return json.load(f)

def _save_state(st):
    with open(STATE_PATH, "w", encoding="utf-8") as f:
        json.dump(st, f)

class _NodeDOMClient:
    def __init__(self, page):
        self._page = page
        self.send = self
        self.DOM = self

    async def enable(self, session_id=None):
        _log({"call": "DOM.enable", "session_id": session_id})
        return {}

    async def getDocument(self, params=None, session_id=None):
        return {"root": {"nodeId": 1}}

    async def querySelector(self, params, session_id=None):
        sel = params.get("selector", "")
        st = _load_state()
        if "file-loader" in sel or "image" in sel:
            if st.get("wizard_open") and st.get("wizard_step") == "details" and st.get("details_ticks", 0) >= 2:
                return {"nodeId": 88}
            return {"nodeId": 0}
        if "Filedata" in sel or 'type="file"' in sel:
            if st.get("picker_ticks", 0) >= 2:
                return {"nodeId": 77}
            return {"nodeId": 0}
        return {"nodeId": 0}

    async def setFileInputFiles(self, params, session_id=None):
        node_id = params.get("nodeId")
        files = list(params.get("files") or [])
        _log({"call": "DOM.setFileInputFiles", "node_id": node_id, "files": files, "session_id": session_id})
        st = _load_state()
        if node_id == 88:
            st["thumbnail_files"].extend(files)
            _save_state(st)
            return {}
        st["video_files"].extend(files)
        if st.get("disconnect_after_file"):
            st["disconnect_after_file"] = False
            st["wizard_open"] = False
            st["picker_ticks"] = 0
            _save_state(st)
            raise ConnectionError("simulated browser disconnect immediately after file selection")
        st["wizard_open"] = True
        st["wizard_step"] = "details"
        st["details_ticks"] = 1  # Async: Details mounts on next poll tick!
        st["upload_percent"] = 45
        _save_state(st)
        return {}

class _NodeCDPSession:
    def __init__(self, page, session_id):
        self.cdp_client = _NodeDOMClient(page)
        self.session_id = session_id

class _NodePage:
    def __init__(self, target_id, url):
        self._target_id = target_id
        self._session_id = None  # Matches browser-use 0.13.14 lazy session_id
        self._url = url

    async def get_url(self):
        st = _load_state()
        t = st.get("tabs", {}).get(self._target_id)
        return (t or {}).get("url") or self._url

    async def goto(self, url):
        st = _load_state()
        st.setdefault("tabs", {})[self._target_id] = {"url": url, "is_list_tab": False}
        _save_state(st)
        self._url = url

    async def press(self, key):
        _log({"call": "page.press", "key": key})

    async def evaluate(self, js, *args):
        st = _load_state()
        if st.get("fail_next_ad_suitability") and "none-of-the-above" in js:
            st["fail_next_ad_suitability"] = False
            _save_state(st)
            raise ConnectionError("simulated browser disconnect during Ad Suitability step")
        proc = subprocess.run(
            ["node", ENGINE_PATH],
            input=json.dumps({
                "statePath": STATE_PATH,
                "tabId": self._target_id,
                "fn": js,
                "args": list(args),
            }),
            text=True,
            capture_output=True,
            check=True,
        )
        out = json.loads(proc.stdout)
        if out.get("disconnect"):
            raise ConnectionError(out["disconnect"])
        return out["result"]

class BrowserSession:
    def __init__(self, cdp_url=None, keep_alive=False, **kwargs):
        self.cdp_url = cdp_url
        self.keep_alive = keep_alive
        self._pages = []
        _log({"call": "BrowserSession.__init__", "cdp_url": cdp_url, "keep_alive": keep_alive})

    async def start(self):
        _log({"call": "BrowserSession.start", "cdp_url": self.cdp_url})
        st = _load_state()
        for tid, info in st.get("tabs", {}).items():
            self._pages.append(_NodePage(tid, info["url"]))

    async def new_page(self, url):
        st = _load_state()
        is_list = len(st.get("tabs", {})) > 0
        tid = f"tab_e2e_{len(st.get('tabs', {})) + 1}"
        nav_loading = (not is_list) and (st.get("nav_delay_ticks", 0) > 0)
        st.setdefault("tabs", {})[tid] = {
            "url": "about:blank" if nav_loading else url,
            "is_list_tab": is_list,
            "nav_loading": nav_loading,
        }
        _save_state(st)
        page = _NodePage(tid, "about:blank" if nav_loading else url)
        self._pages.append(page)
        _log({"call": "BrowserSession.new_page", "url": url, "target_id": tid})
        return page

    async def get_pages(self):
        st = _load_state()
        known = {p._target_id for p in self._pages}
        for tid, info in st.get("tabs", {}).items():
            if tid not in known:
                self._pages.append(_NodePage(tid, info["url"]))
        return list(self._pages)

    async def get_or_create_cdp_session(self, target_id=None, focus=True, **kwargs):
        _log({"call": "BrowserSession.get_or_create_cdp_session", "target_id": target_id, "focus": focus})
        for p in self._pages:
            if p._target_id == target_id:
                return _NodeCDPSession(p, f"cdp_sess_{target_id}")
        raise RuntimeError(f"unknown target_id: {target_id}")

    async def stop(self):
        _log({"call": "BrowserSession.stop", "keep_alive": self.keep_alive})

    async def kill(self):
        _log({"call": "BrowserSession.kill"})
        raise AssertionError("Bridge MUST NEVER call session.kill()")

    async def close_page(self, *args, **kwargs):
        _log({"call": "BrowserSession.close_page"})
        raise AssertionError("Bridge MUST NEVER call session.close_page()")
"##;

struct ProductionE2eHarness {
    dir: TempDir,
    state_file: PathBuf,
    engine_file: PathBuf,
    lifecycle_log: PathBuf,
    py_stubs_dir: PathBuf,
    bridge_script: PathBuf,
}

impl ProductionE2eHarness {
    fn new(initial_state: Value) -> Self {
        let dir = TempDir::new().expect("create temp dir");
        let state_file = dir.path().join("studio_dom_state.json");
        let engine_file = dir.path().join("node_dom_engine.js");
        let lifecycle_log = dir.path().join("lifecycle.jsonl");
        let py_stubs_dir = dir.path().join("py_stubs");
        let py_pkg = py_stubs_dir.join("browser_use");
        fs::create_dir_all(&py_pkg).unwrap();

        fs::write(
            &state_file,
            serde_json::to_string_pretty(&initial_state).unwrap(),
        )
        .unwrap();
        fs::write(&engine_file, NODE_STUDIO_DOM_ENGINE).unwrap();
        fs::write(py_pkg.join("__init__.py"), BROWSER_USE_NODE_SHIM_PY).unwrap();

        let bridge_script = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("bridge")
            .join("studio_bridge.py");
        assert!(
            bridge_script.exists(),
            "production bridge/studio_bridge.py must exist"
        );

        Self {
            dir,
            state_file,
            engine_file,
            lifecycle_log,
            py_stubs_dir,
            bridge_script,
        }
    }

    fn write_asset(&self, name: &str, bytes: &[u8]) -> PathBuf {
        let path = self.dir.path().join(name);
        fs::write(&path, bytes).unwrap();
        path
    }

    fn read_state(&self) -> Value {
        let raw = fs::read_to_string(&self.state_file).unwrap();
        serde_json::from_str(&raw).unwrap()
    }

    fn mutate_state(&self, mutator: impl FnOnce(&mut Value)) {
        let mut st = self.read_state();
        mutator(&mut st);
        fs::write(&self.state_file, serde_json::to_string_pretty(&st).unwrap()).unwrap();
    }

    fn lifecycle_events(&self) -> Vec<Value> {
        if !self.lifecycle_log.exists() {
            return Vec::new();
        }
        fs::read_to_string(&self.lifecycle_log)
            .unwrap()
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    fn run(&self, args: &[&str], extra_env: &[(&str, &str)]) -> Output {
        let bin = Path::new(env!("CARGO_BIN_EXE_spout"));
        let mut cmd = Command::new(bin);
        cmd.args(args)
            .env("SPOUT_HOME", self.dir.path().join("state"))
            .env("SPOUT_STUDIO_BRIDGE_PYTHON", "python3")
            .env("SPOUT_STUDIO_BRIDGE_SCRIPT", &self.bridge_script)
            .env("SPOUT_STUDIO_POLL_INTERVAL_MS", "5")
            .env("PYTHONDONTWRITEBYTECODE", "1")
            .env("PYTHONPATH", &self.py_stubs_dir)
            .env("SPOUT_E2E_STATE_FILE", &self.state_file)
            .env("SPOUT_E2E_NODE_ENGINE", &self.engine_file)
            .env("SPOUT_E2E_LIFECYCLE_LOG", &self.lifecycle_log);
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        cmd.output().expect("execute spout binary")
    }
}

fn base_state(channel_id: &str, draft_video_id: &str) -> Value {
    json!({
        "channel_id": channel_id,
        "draft_video_id": draft_video_id,
        "locale": "en",
        "monetized": false,
        "monetization_branches": false,
        "receipt_mode": "dialog",
        "disconnect_after_file": false,
        "disconnect_after_submit": false,
        "fail_next_ad_suitability": false,
        "wizard_open": false,
        "wizard_step": null,
        "create_menu_ticks": 0,
        "picker_ticks": 0,
        "details_ticks": 0,
        "pending_next_step": null,
        "step_transition_ticks": 0,
        "mon_dropdown_ticks": 0,
        "mon_done": false,
        "mon_configure_calls": 0,
        "branch_selected": null,
        "midroll_modal_ticks": 0,
        "midrolls_added": [],
        "midrolls_saved": false,
        "ad_none_checked": false,
        "ad_submit_ticks": 0,
        "ad_submitted": false,
        "sched_radio_ticks": 0,
        "sched_date": "",
        "sched_time": "",
        "sched_tz": "UTC+08:00",
        "visibility_selected": null,
        "reopen_ticks": 0,
        "reopen_initial_step": "visibility",
        "submit_ticks": 0,
        "submit_clicks": 0,
        "receipt_visible": false,
        "title": "",
        "description": "",
        "audience": null,
        "upload_percent": 0,
        "video_files": [],
        "thumbnail_files": [],
        "rows": [],
        "tabs": {}
    })
}

fn parse_json(bytes: &[u8]) -> Value {
    let text = String::from_utf8_lossy(bytes);
    serde_json::from_str(text.trim())
        .unwrap_or_else(|e| panic!("expected JSON stdout, got error {e}: {text}"))
}

#[test]
fn production_e2e_ordinary_private_save_async_wizard_and_status() {
    let cdp = LocalHttpServer::cdp_server("Chrome/158.0.0.0");
    let mut init = base_state("UC_PROD_PRIV_1", "vid_priv_async_1");
    init["locale"] = json!("zh");
    init["receipt_mode"] = json!("row_closed"); // Real Chrome 158 private-save closes dialog -> private row!

    let harness = ProductionE2eHarness::new(init);
    let video = harness.write_asset("ordinary_private.mp4", b"private-mp4-bytes");

    let out = harness.run(
        &[
            "upload",
            video.to_str().unwrap(),
            "--channel",
            "UC_PROD_PRIV_1",
            "--title",
            "Ordinary Private Async",
            "--description",
            "Real production bridge E2E",
            "--visibility",
            "private",
            "--cdp-url",
            &cdp.base_url,
            "--json",
        ],
        &[],
    );
    assert!(
        out.status.success(),
        "ordinary private save failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let view = parse_json(&out.stdout);
    assert_eq!(view["job"]["status"], "succeeded");
    assert_eq!(view["route"], "studio");
    assert_eq!(view["video_id"], "vid_priv_async_1");
    assert_eq!(view["receipt"]["channel_id"], "UC_PROD_PRIV_1");
    assert_eq!(view["receipt"]["visibility"], "private");
    assert_eq!(view["receipt"]["browser_kept_alive"], true);
    assert_eq!(view["receipt"]["tab_kept_alive"], true);

    // Verify real DOM mutations executed by production bridge JS.
    let st = harness.read_state();
    assert_eq!(st["title"], "Ordinary Private Async");
    assert_eq!(st["description"], "Real production bridge E2E");
    assert_eq!(st["audience"], "not_made_for_kids");
    assert_eq!(st["visibility_selected"], "private");
    assert_eq!(st["video_files"].as_array().unwrap().len(), 1);
    assert_eq!(st["submit_clicks"], 1);

    // Verify browser-use==0.13.14 lifecycle contract (keep_alive=True, focus=False, stop(), never kill/close).
    let events = harness.lifecycle_events();
    assert!(
        events
            .iter()
            .any(|e| e["call"] == "BrowserSession.__init__" && e["keep_alive"] == true)
    );
    assert!(
        events
            .iter()
            .any(|e| e["call"] == "BrowserSession.get_or_create_cdp_session" && e["focus"] == false)
    );
    assert!(events.iter().any(|e| e["call"] == "BrowserSession.stop"));
    assert!(!events.iter().any(|e| e["call"] == "BrowserSession.kill"));

    // Follow-up `jobs status` must verify the saved private video live from the channel row.
    let job_id = view["job_id"].as_str().unwrap();
    let status_out = harness.run(&["jobs", "status", job_id, "--json"], &[]);
    assert!(status_out.status.success());
    let status_json = parse_json(&status_out.stdout);
    assert_eq!(status_json["live_status"]["live_verified"], true);
    assert_eq!(status_json["live_status"]["video_id"], "vid_priv_async_1");
    assert_eq!(status_json["live_status"]["publish_state"], "saved");
    assert_eq!(status_json["live_status"]["visibility"], "private");
    assert_eq!(status_json["live_status"]["upload_percent"], 100);
}

#[test]
fn production_e2e_monetized_scheduled_upload_with_decision_model_and_midrolls() {
    let cdp = LocalHttpServer::cdp_server("Chrome/158.0.0.0");
    let decision_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let decision_calls_bg = Arc::clone(&decision_calls);
    let decision_srv = LocalHttpServer::start(Arc::new(move |_, _, body| {
        decision_calls_bg.fetch_add(1, Ordering::SeqCst);
        // Verify decision model received the real JS-detected monetization branches.
        assert!(body.contains("auto_midrolls"));
        assert!(body.contains("manual_midroll_editor"));
        (
            200,
            json!({
                "choices": [{
                    "message": {
                        "content": "{\"branch_id\":\"manual_midroll_editor\",\"reason\":\"manual ad slots requested\"}"
                    }
                }]
            })
            .to_string(),
        )
    }));

    let mut init = base_state("UC_PROD_MON_1", "vid_mon_sched_1");
    init["monetized"] = json!(true);
    init["monetization_branches"] = json!(true);
    init["receipt_mode"] = json!("dialog");

    let harness = ProductionE2eHarness::new(init);
    let video = harness.write_asset("monetized_sched.mp4", b"mon-sched-bytes");
    let thumb = harness.write_asset("cover.png", b"\x89PNG\r\n\x1a\nfake-thumb");

    let out = harness.run(
        &[
            "upload",
            video.to_str().unwrap(),
            "--channel",
            "UC_PROD_MON_1",
            "--title",
            "Monetized Scheduled Launch",
            "--description",
            "Full 6-step async Studio test",
            "--thumbnail",
            thumb.to_str().unwrap(),
            "--audience",
            "not-made-for-kids",
            "--ad-slot",
            "90",
            "--ad-slot",
            "305",
            "--publish-at",
            "2026-12-01T15:30:00+08:00",
            "--cdp-url",
            &cdp.base_url,
            "--json",
        ],
        &[("SPOUT_DECISION_MODEL_URL", &decision_srv.base_url)],
    );
    assert!(
        out.status.success(),
        "monetized scheduled upload failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    let view = parse_json(&out.stdout);
    assert_eq!(view["job"]["status"], "succeeded");
    assert_eq!(view["video_id"], "vid_mon_sched_1");
    assert_eq!(view["scheduled_publish_at"], "2026-12-01T07:30:00Z");
    assert_eq!(view["receipt"]["monetization_applied"], true);
    assert_eq!(view["receipt"]["ad_suitability_certified"], true);
    assert_eq!(
        view["receipt"]["scheduled_publish_at"],
        "2026-12-01T07:30:00Z"
    );
    assert_eq!(decision_calls.load(Ordering::SeqCst), 1);

    let st = harness.read_state();
    assert_eq!(st["video_files"].as_array().unwrap().len(), 1);
    assert_eq!(st["thumbnail_files"].as_array().unwrap().len(), 1);
    assert_eq!(st["mon_done"], true);
    assert_eq!(st["branch_selected"], "manual_midroll_editor");
    assert_eq!(st["midrolls_added"], json!(["1:30", "5:05"]));
    assert_eq!(st["midrolls_saved"], true);
    assert_eq!(st["ad_none_checked"], true);
    assert_eq!(st["ad_submitted"], true);
    assert_eq!(st["sched_date"], "2026-12-01");
    assert_eq!(st["sched_time"], "15:30");
    assert_eq!(st["sched_tz"], "UTC+08:00");
    assert_eq!(st["submit_clicks"], 1);
}

#[test]
fn production_e2e_interruption_at_file_selection_recovers_without_duplicate() {
    let cdp = LocalHttpServer::cdp_server("Chrome/158.0.0.0");
    let mut init = base_state("UC_PROD_FILE_INT", "vid_file_int_1");
    init["locale"] = json!("zh");
    init["receipt_mode"] = json!("row_closed");
    init["disconnect_after_file"] = json!(true);

    let harness = ProductionE2eHarness::new(init);
    let video = harness.write_asset("file_interrupt.mp4", b"file-int-bytes");

    // Attempt 1: disconnects immediately after DOM.setFileInputFiles -> durable Unconfirmed.
    let first = harness.run(
        &[
            "upload",
            video.to_str().unwrap(),
            "--channel",
            "UC_PROD_FILE_INT",
            "--title",
            "Recovered After File Interrupt",
            "--cdp-url",
            &cdp.base_url,
            "--json",
        ],
        &[],
    );
    assert!(!first.status.success());
    let first_view = parse_json(&first.stdout);
    let job_id = first_view["job_id"].as_str().unwrap().to_string();
    assert_eq!(first_view["job"]["status"], "paused");
    assert_eq!(first_view["job"]["creation"]["state"], "unconfirmed");
    assert!(first_view["video_id"].is_null());
    assert_eq!(
        harness.read_state()["video_files"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    // Blind retry with zero evidence on original tab or channel list MUST be refused (no duplicate!).
    let blind_retry = harness.run(&["jobs", "retry", &job_id, "--json"], &[]);
    assert!(!blind_retry.status.success());
    assert_eq!(
        harness.read_state()["video_files"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    // Studio now exposes the exact task-linked draft row (dialog closed, reopened on REVIEW step!).
    let task_token = first_view["job"]["payload"]["task_token"]
        .as_str()
        .unwrap()
        .to_string();
    harness.mutate_state(|st| {
        st["rows"] = json!([{
            "video_id": "vid_file_int_1",
            "title": "file_interrupt",
            "visibility_text": "草稿",
            "is_draft": true,
            "task_token": task_token
        }]);
        st["reopen_initial_step"] = json!("visibility");
    });

    // Retry discovers draft via task-linked evidence, reopens exact draft by ID (switches REVIEW->DETAILS),
    // completes Details -> Visibility -> Save WITHOUT ever reselecting the video file!
    let retry_out = harness.run(&["jobs", "retry", &job_id, "--json"], &[]);
    assert!(
        retry_out.status.success(),
        "retry enqueue failed: stderr={}",
        String::from_utf8_lossy(&retry_out.stderr)
    );
    let retry_job_id = parse_json(&retry_out.stdout)["job_id"]
        .as_str()
        .unwrap()
        .to_string();
    let done = parse_json(
        &harness
            .run(&["jobs", "wait", &retry_job_id, "--json"], &[])
            .stdout,
    );
    assert_eq!(done["job"]["status"], "succeeded");
    assert_eq!(done["video_id"], "vid_file_int_1");

    let st = harness.read_state();
    assert_eq!(
        st["video_files"].as_array().unwrap().len(),
        1,
        "MUST NEVER reselect video file on post-file recovery"
    );
    assert_eq!(st["title"], "Recovered After File Interrupt");
    assert_eq!(st["audience"], "not_made_for_kids");
    assert_eq!(st["submit_clicks"], 1);
}

#[test]
fn production_e2e_interruption_at_final_submit_rejects_title_only_and_resolves_task_linked() {
    let cdp = LocalHttpServer::cdp_server("Chrome/158.0.0.0");
    let mut init = base_state("UC_PROD_SUB_INT", "vid_sub_int_1");
    init["locale"] = json!("zh");
    init["receipt_mode"] = json!("row_closed");
    init["disconnect_after_submit"] = json!(true);

    let harness = ProductionE2eHarness::new(init);
    let video = harness.write_asset("submit_interrupt.mp4", b"submit-int-bytes");

    // Attempt 1: runs full wizard and disconnects right on final `#done-button` click!
    let first = harness.run(
        &[
            "upload",
            video.to_str().unwrap(),
            "--channel",
            "UC_PROD_SUB_INT",
            "--title",
            "Lost Submit Receipt Video",
            "--cdp-url",
            &cdp.base_url,
            "--json",
        ],
        &[],
    );
    assert!(!first.status.success());
    let first_view = parse_json(&first.stdout);
    let job_id = first_view["job_id"].as_str().unwrap().to_string();
    assert_eq!(first_view["job"]["status"], "pending_confirmation");
    assert_eq!(first_view["job"]["creation"]["state"], "unconfirmed");
    assert_eq!(harness.read_state()["submit_clicks"], 1);

    // Channel list has ONLY an unrelated video with the SAME title (`title_match_only`), while
    // the upload dialog closed -> retry MUST refuse (title match alone is insufficient!).
    harness.mutate_state(|st| {
        st["wizard_open"] = json!(false);
        st["picker_ticks"] = json!(0);
        st["disconnect_after_submit"] = json!(false);
        st["rows"] = json!([{
            "video_id": "vid_unrelated_same_title",
            "title": "Lost Submit Receipt Video",
            "visibility_text": "私享",
            "is_draft": false,
            "task_token": ""
        }]);
    });
    let rejected = harness.run(&["jobs", "retry", &job_id, "--json"], &[]);
    assert!(!rejected.status.success());
    assert_eq!(
        harness.read_state()["video_files"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(harness.read_state()["submit_clicks"], 1);

    // Now the exact bound video `vid_sub_int_1` appears as saved (`私享`) on the channel list!
    harness.mutate_state(|st| {
        st["rows"] = json!([
            {
                "video_id": "vid_unrelated_same_title",
                "title": "Lost Submit Receipt Video",
                "visibility_text": "私享",
                "is_draft": false,
                "task_token": ""
            },
            {
                "video_id": "vid_sub_int_1",
                "title": "Lost Submit Receipt Video",
                "visibility_text": "私享",
                "is_draft": false,
                "task_token": ""
            }
        ]);
    });
    let resolved_retry = harness.run(&["jobs", "retry", &job_id, "--json"], &[]);
    assert!(
        resolved_retry.status.success(),
        "task-linked post-submit retry failed: stderr={}",
        String::from_utf8_lossy(&resolved_retry.stderr)
    );
    let retry_id = parse_json(&resolved_retry.stdout)["job_id"]
        .as_str()
        .unwrap()
        .to_string();
    let done = parse_json(
        &harness
            .run(&["jobs", "wait", &retry_id, "--json"], &[])
            .stdout,
    );
    assert_eq!(done["job"]["status"], "succeeded", "done={done}");
    assert_eq!(done["video_id"], "vid_sub_int_1");

    // Zero duplicate upload and zero duplicate Save click!
    let st = harness.read_state();
    assert_eq!(st["video_files"].as_array().unwrap().len(), 1);
    assert_eq!(st["submit_clicks"], 1);
}

#[test]
fn production_e2e_resume_from_ad_suitability_does_not_rerun_monetization() {
    let cdp = LocalHttpServer::cdp_server("Chrome/158.0.0.0");
    let mut init = base_state("UC_PROD_AD_RES", "vid_ad_resume_1");
    init["monetized"] = json!(true);
    init["monetization_branches"] = json!(false);
    init["receipt_mode"] = json!("dialog");
    init["fail_next_ad_suitability"] = json!(true);

    let harness = ProductionE2eHarness::new(init);
    let video = harness.write_asset("ad_resume.mp4", b"ad-resume-bytes");

    // Attempt 1: completes Details + Monetization (mon_configure_calls == 1), then disconnects at Ad Suitability.
    let first = harness.run(
        &[
            "upload",
            video.to_str().unwrap(),
            "--channel",
            "UC_PROD_AD_RES",
            "--title",
            "Resume Ad Suitability",
            "--cdp-url",
            &cdp.base_url,
            "--json",
        ],
        &[],
    );
    assert!(!first.status.success());
    let first_view = parse_json(&first.stdout);
    let job_id = first_view["job_id"].as_str().unwrap().to_string();
    assert_eq!(first_view["job"]["status"], "paused");
    assert_eq!(harness.read_state()["mon_configure_calls"], 1);

    // Retry MUST resume directly at Ad Suitability without re-running Monetization or file selection!
    let retry_out = harness.run(&["jobs", "retry", &job_id, "--json"], &[]);
    assert!(
        retry_out.status.success(),
        "resume from ad_suitability failed: stderr={}",
        String::from_utf8_lossy(&retry_out.stderr)
    );
    let retry_id = parse_json(&retry_out.stdout)["job_id"]
        .as_str()
        .unwrap()
        .to_string();
    let done = parse_json(
        &harness
            .run(&["jobs", "wait", &retry_id, "--json"], &[])
            .stdout,
    );
    assert_eq!(done["job"]["status"], "succeeded");
    assert_eq!(done["video_id"], "vid_ad_resume_1");

    let st = harness.read_state();
    assert_eq!(
        st["mon_configure_calls"], 1,
        "monetization MUST NOT be re-executed when resuming from AdSuitability"
    );
    assert_eq!(st["video_files"].as_array().unwrap().len(), 1);
    assert_eq!(st["ad_submitted"], true);
}

#[test]
fn production_e2e_post_submit_click_still_draft_stays_pending_and_reconciles_same_draft() {
    let cdp = LocalHttpServer::cdp_server("Chrome/158.0.0.0");
    let mut init = base_state("UC_PROD_STILL_DRAFT", "vid_post_click_draft_1");
    init["locale"] = json!("zh");
    init["receipt_mode"] = json!("still_draft");

    let harness = ProductionE2eHarness::new(init);
    let video = harness.write_asset("still_draft.mp4", b"still-draft-bytes");

    // 1) Attempt 1 clicks final Save (#done-button), but Studio still reports draft at 100% private
    //    with no positive receipt and no explicit rejection -> MUST return pending_confirmation!
    let first = harness.run(
        &[
            "upload",
            video.to_str().unwrap(),
            "--channel",
            "UC_PROD_STILL_DRAFT",
            "--title",
            "Post Click Still Draft",
            "--visibility",
            "private",
            "--cdp-url",
            &cdp.base_url,
            "--json",
        ],
        &[],
    );
    assert!(!first.status.success());
    let first_view = parse_json(&first.stdout);
    let attempt_1_id = first_view["job_id"].as_str().unwrap().to_string();
    assert_eq!(first_view["job"]["status"], "pending_confirmation");
    assert_eq!(first_view["job"]["creation"]["state"], "unconfirmed");
    assert_eq!(
        first_view["job"]["checkpoint"]["draft_video_id"],
        "vid_post_click_draft_1"
    );
    assert!(
        first_view["job"]["error"]
            .as_str()
            .unwrap()
            .contains("vid_post_click_draft_1")
    );
    assert_eq!(harness.read_state()["submit_clicks"], 1);
    assert_eq!(
        harness.read_state()["video_files"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    // 2) `jobs status` on the latest pending attempt must honestly report live draft at 100% private.
    let status_1 = parse_json(
        &harness
            .run(&["jobs", "status", &attempt_1_id, "--json"], &[])
            .stdout,
    );
    assert_eq!(status_1["live_status"]["live_verified"], true);
    assert_eq!(
        status_1["live_status"]["video_id"],
        "vid_post_click_draft_1"
    );
    assert_eq!(status_1["live_status"]["publish_state"], "draft");
    assert_eq!(status_1["live_status"]["visibility"], "private");
    assert_eq!(status_1["live_status"]["upload_percent"], 100);

    // 3) Blind retry without verification MUST be refused (keeps pending_confirmation, no re-click!).
    let blind = harness.run(&["jobs", "retry", &attempt_1_id, "--json"], &[]);
    assert!(!blind.status.success());
    assert_eq!(harness.read_state()["submit_clicks"], 1);

    // 4) Checked retry with the exact verified draft ID transitions to attempt 2 bound to the same
    //    known draft; because Studio STILL reports publish_state="draft", reconciler refuses false
    //    completion and pauses with user_action_required (never duplicating file or re-clicking Save).
    let checked_retry = harness.run(
        &[
            "jobs",
            "retry",
            &attempt_1_id,
            "--verified-video-id",
            "vid_post_click_draft_1",
            "--json",
        ],
        &[],
    );
    assert!(
        checked_retry.status.success(),
        "checked retry enqueue failed: stderr={}",
        String::from_utf8_lossy(&checked_retry.stderr)
    );
    let attempt_2_id = parse_json(&checked_retry.stdout)["job_id"]
        .as_str()
        .unwrap()
        .to_string();
    let attempt_2 = parse_json(
        &harness
            .run(&["jobs", "wait", &attempt_2_id, "--json"], &[])
            .stdout,
    );
    assert_eq!(attempt_2["job"]["status"], "paused");
    assert_eq!(attempt_2["job"]["creation"]["state"], "known");
    assert_eq!(attempt_2["video_id"], "vid_post_click_draft_1");
    assert!(
        attempt_2["job"]["error"]
            .as_str()
            .unwrap()
            .contains("still an unsubmitted draft")
    );
    assert_eq!(harness.read_state()["submit_clicks"], 1);
    assert_eq!(
        harness.read_state()["video_files"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    // 5) Retrying the SUPERSEDED attempt 1 MUST be rejected by lineage enforcement!
    let stale_retry = harness.run(
        &[
            "jobs",
            "retry",
            &attempt_1_id,
            "--verified-video-id",
            "vid_post_click_draft_1",
            "--json",
        ],
        &[],
    );
    assert!(!stale_retry.status.success());

    // 6) Once Studio actually transitions the exact same video from draft -> saved (私享), retrying
    //    the LATEST attempt (attempt 2) reconciles cleanly to succeeded with zero duplicate actions.
    harness.mutate_state(|st| {
        st["wizard_open"] = json!(false);
        st["picker_ticks"] = json!(0);
        st["rows"] = json!([{
            "video_id": "vid_post_click_draft_1",
            "title": "Post Click Still Draft",
            "visibility_text": "私享",
            "is_draft": false,
            "task_token": ""
        }]);
    });
    let final_retry = harness.run(&["jobs", "retry", &attempt_2_id, "--json"], &[]);
    assert!(
        final_retry.status.success(),
        "final reconcile retry failed: stderr={}",
        String::from_utf8_lossy(&final_retry.stderr)
    );
    let attempt_3_id = parse_json(&final_retry.stdout)["job_id"]
        .as_str()
        .unwrap()
        .to_string();
    let done = parse_json(
        &harness
            .run(&["jobs", "wait", &attempt_3_id, "--json"], &[])
            .stdout,
    );
    assert_eq!(done["job"]["status"], "succeeded", "done={done}");
    assert_eq!(done["video_id"], "vid_post_click_draft_1");
    assert_eq!(harness.read_state()["submit_clicks"], 1);
    assert_eq!(
        harness.read_state()["video_files"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn production_e2e_new_tab_delayed_hydration_and_still_processing_receipt() {
    let cdp = LocalHttpServer::cdp_server("Chrome/158.0.0.0");

    // Part A: Fresh tab starts on about:blank for 3 polls before hydrating target channel,
    // then final Save opens real Chrome 158 `ytcp-uploads-still-processing-dialog` (no <a> links,
    // Polymer videoId + draftStatus=DRAFT_STATUS_NONE) with a 4px value="0" header loading bar.
    let mut init = base_state("UC_PROD_FIRST_RUN", "vid_still_proc_1");
    init["locale"] = json!("zh");
    init["nav_delay_ticks"] = json!(3);
    init["receipt_mode"] = json!("still_processing");

    let harness = ProductionE2eHarness::new(init);
    let video = harness.write_asset("first_run_private.mp4", b"first-run-bytes");

    let out = harness.run(
        &[
            "upload",
            video.to_str().unwrap(),
            "--channel",
            "UC_PROD_FIRST_RUN",
            "--title",
            "First Run Still Processing",
            "--description",
            "Hydrates new tab and confirms still-processing dialog",
            "--visibility",
            "private",
            "--cdp-url",
            &cdp.base_url,
            "--json",
        ],
        &[],
    );
    assert!(
        out.status.success(),
        "first-run delayed hydration + still-processing receipt failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let view = parse_json(&out.stdout);
    assert_eq!(view["job"]["status"], "succeeded");
    assert_eq!(view["video_id"], "vid_still_proc_1");
    assert_eq!(view["upload_percent"], 100);
    assert_eq!(view["receipt"]["channel_id"], "UC_PROD_FIRST_RUN");
    assert_eq!(view["receipt"]["visibility"], "private");
    assert_eq!(harness.read_state()["submit_clicks"], 1);
    assert_eq!(
        harness.read_state()["video_files"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    // Follow-up `jobs status` must verify saved private state (NOT draft, NOT 0%) from the dialog.
    let job_id = view["job_id"].as_str().unwrap();
    let status = parse_json(
        &harness
            .run(&["jobs", "status", job_id, "--json"], &[])
            .stdout,
    );
    assert_eq!(status["live_status"]["live_verified"], true);
    assert_eq!(status["live_status"]["video_id"], "vid_still_proc_1");
    assert_eq!(status["live_status"]["publish_state"], "saved");
    assert_eq!(status["live_status"]["visibility"], "private");
    assert_eq!(status["live_status"]["upload_percent"], 100);

    // Part B: Verify new-tab readiness NEVER weakens exact channel verification — hydrating onto
    // a different channel MUST pause immediately with wrong_channel and zero file selection!
    let mut wrong_init = base_state("UC_PROD_EXPECTED", "vid_wrong_ch_1");
    wrong_init["nav_delay_ticks"] = json!(2);
    wrong_init["hydrated_channel_id"] = json!("UC_PROD_WRONG_OTHER");
    let wrong_harness = ProductionE2eHarness::new(wrong_init);
    let wrong_video = wrong_harness.write_asset("wrong_ch.mp4", b"wrong-ch-bytes");
    let wrong_out = wrong_harness.run(
        &[
            "upload",
            wrong_video.to_str().unwrap(),
            "--channel",
            "UC_PROD_EXPECTED",
            "--cdp-url",
            &cdp.base_url,
            "--json",
        ],
        &[],
    );
    assert!(!wrong_out.status.success());
    let wrong_view = parse_json(&wrong_out.stdout);
    assert_eq!(wrong_view["job"]["status"], "paused");
    assert_eq!(
        wrong_view["job"]["checkpoint"]["pause_reason"]["kind"],
        "wrong_channel"
    );
    assert_eq!(
        wrong_view["job"]["checkpoint"]["pause_reason"]["actual"],
        "UC_PROD_WRONG_OTHER"
    );
    assert_eq!(
        wrong_harness.read_state()["video_files"]
            .as_array()
            .unwrap()
            .len(),
        0
    );
}

#[test]
fn production_e2e_async_dialog_close_delayed_channel_row_save_evidence() {
    let cdp = LocalHttpServer::cdp_server("Chrome/158.0.0.0");
    let mut init = base_state("UC_PROD_ROW_DELAY", "vid_row_async_1");
    init["locale"] = json!("zh");
    init["receipt_mode"] = json!("row_closed");
    init["row_save_delay_ticks"] = json!(3); // Content row flips 草稿 -> 私享 3 ticks after dialog closes!

    let harness = ProductionE2eHarness::new(init);
    let video = harness.write_asset("row_delay.mp4", b"row-delay-bytes");

    let out = harness.run(
        &[
            "upload",
            video.to_str().unwrap(),
            "--channel",
            "UC_PROD_ROW_DELAY",
            "--title",
            "Delayed Channel Row Save",
            "--visibility",
            "private",
            "--cdp-url",
            &cdp.base_url,
            "--json",
        ],
        &[],
    );
    assert!(
        out.status.success(),
        "delayed channel-row save evidence failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let view = parse_json(&out.stdout);
    assert_eq!(view["job"]["status"], "succeeded");
    assert_eq!(view["video_id"], "vid_row_async_1");
    assert_eq!(harness.read_state()["submit_clicks"], 1);
    assert_eq!(
        harness.read_state()["video_files"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn production_e2e_late_draft_id_after_visibility_waits_and_fails_closed_if_absent() {
    let cdp = LocalHttpServer::cdp_server("Chrome/158.0.0.0");

    // Part A: Draft video ID is NOT minted yet during transfer (100%), Details, Checks, or
    // Visibility selection; it materializes 4 pre-submit poll ticks AFTER Visibility is selected.
    // Bounded pre-submit polling binds the exact same-task draft ID, saves, and succeeds on Attempt 1.
    let mut init = base_state("UC_PROD_LATE_ID", "yEhZa6RYNIg");
    init["locale"] = json!("zh");
    init["receipt_mode"] = json!("still_processing");
    init["late_draft_id_ticks"] = json!(4);

    let harness = ProductionE2eHarness::new(init);
    let video = harness.write_asset("late_id.mp4", b"late-id-bytes");

    let out = harness.run(
        &[
            "upload",
            video.to_str().unwrap(),
            "--channel",
            "UC_PROD_LATE_ID",
            "--title",
            "Spout single-run test late ID",
            "--visibility",
            "private",
            "--cdp-url",
            &cdp.base_url,
            "--json",
        ],
        &[],
    );
    assert!(
        out.status.success(),
        "late draft ID upload failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let view = parse_json(&out.stdout);
    assert_eq!(view["job"]["status"], "succeeded");
    assert_eq!(view["video_id"], "yEhZa6RYNIg");
    assert_eq!(view["upload_percent"], 100);
    assert_eq!(harness.read_state()["submit_clicks"], 1);
    assert_eq!(
        harness.read_state()["video_files"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    // Part B: If Studio NEVER exposes a draft video ID on the active tab within the bounded wait,
    // Spout MUST fail closed and NEVER click Save (#done-button)!
    let mut missing_init = base_state("UC_PROD_NO_ID", "vid_never_minted");
    missing_init["locale"] = json!("zh");
    missing_init["receipt_mode"] = json!("still_processing");
    missing_init["late_draft_id_ticks"] = json!(999);

    let missing_harness = ProductionE2eHarness::new(missing_init);
    let missing_video = missing_harness.write_asset("no_id.mp4", b"no-id-bytes");

    let missing_out = missing_harness.run(
        &[
            "upload",
            missing_video.to_str().unwrap(),
            "--channel",
            "UC_PROD_NO_ID",
            "--title",
            "Draft ID Never Appears",
            "--visibility",
            "private",
            "--cdp-url",
            &cdp.base_url,
            "--json",
        ],
        &[],
    );
    assert!(!missing_out.status.success());
    let missing_view = parse_json(&missing_out.stdout);
    assert_eq!(missing_view["job"]["status"], "failed");
    assert_eq!(missing_view["job"]["creation"]["state"], "unconfirmed");
    assert!(
        missing_view["job"]["error"]
            .as_str()
            .unwrap()
            .contains("without a verified bound draft video ID")
    );
    assert_eq!(
        missing_harness.read_state()["submit_clicks"],
        0,
        "MUST NEVER click Save when draft_video_id is never verified"
    );
}
