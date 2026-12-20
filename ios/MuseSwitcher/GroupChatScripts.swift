import Foundation

/// JavaScript for Group Chats, extracted PROGRAMMATICALLY (not retyped) from
/// the desktop fork v1.7.3 — the same verbatim pattern Quota.swift used:
///
/// - `backgroundRafInitJs`  macos/Sources/MuseScripts.swift:30-81
/// - `netHookInitJs`        macos/Sources/MuseScripts.swift:118-161
/// - `wakeGroupWebViewJs`   macos/Sources/MuseScripts.swift:1049-1062
/// - `buildGroupSendJs`     macos/Sources/MuseScripts.swift:1064-1463
/// - `buildGroupPollJs`     macos/Sources/MuseScripts.swift:1465-2079
/// - `GroupSiteAdapter`     macos/Sources/Models.swift:287-303 (fields)
/// - `museAdapter`          macos/Sources/Models.swift:890-912 (values)
///
/// Adaptations, complete list: the adapter type is renamed
/// (`SiteAdapterConfig` -> `GroupSiteAdapter`, same Codable fields, so the
/// JSON the JS receives is identical) and the `jsonString` helper is copied
/// from MuseScripts.swift:4-7. The JS bodies are byte-verbatim, Mandarin
/// page-detection matchers included — muse.ai can render in either
/// language, so translating a matcher would break detection.
///
/// Native bridges the desktop scripts expect, and what iOS does about each
/// (checked by grep; there are no `window.webkit.messageHandlers` calls):
/// - `window.__museAuthCheck` — present: Quota.swift's document-start
///   runtime installs it in every account web view.
/// - `window.__museNet` (fetch hook) — desktop installs it at document
///   start; iOS cannot add a user script to an existing web view, so
///   GroupChatEngine evaluates `netHookInitJs` (and the rAF shim) into the
///   page right before sending. Both are install-guarded and idempotent.
///   Honest limit: a fetch reference the page captured before that moment
///   bypasses the hook, so network evidence may be missing on iOS. The
///   poll script already treats `__museNet` as optional everywhere
///   (entries default to [], generating falls back to DOM signals), so
///   missing network evidence degrades detection, it does not break it.
/// - `__museAutoApprove` / `__museScanAutoApprove` /
///   `__museHasPendingApproval` / `__museFindAuthPrompt` — installed by
///   the per-account auto-approve watcher (WebViewManager.swift,
///   AutoApproveScript) in every account web view. The flag is true only
///   for accounts the user explicitly marked; for every other account
///   the scan is a no-op and an approval card mid-answer stalls the
///   reply until the user opens that account and clicks Allow.
enum GroupChatScripts {
  static func jsonString<T: Encodable>(_ value: T) -> String {
    let data = (try? JSONEncoder().encode(value)) ?? Data("{}".utf8)
    return String(data: data, encoding: .utf8) ?? "{}"
  }

  /// The desktop's built-in muse.ai adapter, verbatim values. iOS only
  /// ever loads muse.ai, so the generic adapter and the user-override
  /// machinery are not ported.
  static let museAdapter = GroupSiteAdapter(
    id: "muse",
    name: "Muse · Meta",
    hostPatterns: ["muse.ai", "*.muse.ai"],
    composerSelectors: ["textarea[placeholder*=\"消息\"]", "textarea[placeholder*=\"Message\" i]", "textarea"],
    sendButtonSelectors: ["button[aria-label*=\"发送\"]", "button[title*=\"发送\"]", "button[aria-label*=\"Send\" i]", "button[type=\"submit\"]"],
    stopButtonSelectors: ["button[aria-label*=\"停止\"]", "button[aria-label*=\"Stop\" i]", "button[data-testid*=\"stop\" i]"],
    messageListSelectors: ["[data-testid=\"message-list\"]"],
    assistantMessageSelectors: ["[data-message-author-role=\"assistant\"]", "[data-testid*=\"assistant\" i]"],
    newChatSelectors: ["button[aria-label*=\"新对话\"]", "button[aria-label*=\"New chat\" i]", "a[aria-label*=\"New chat\" i]"],
    newChatUrl: "https://muse.ai/",
    threadUrlPatterns: ["/c/", "/chat/", "/thread/", "/s/"],
    transientStatusWords: [
      "正在预热", "预热中", "空闲中", "已连接", "连接中", "正在连接", "仍在发送中", "发送中",
      "努力工作中", "工作中", "努力思考中", "检索中", "正在检索", "正在回复", "回复中",
      "正在分析", "分析中", "正在查询", "查询中", "正在处理", "处理中", "正在生成", "生成中",
      "正在准备", "准备中", "搜索中", "正在搜索", "正在搜索网页", "正在联网搜索",
      "Researching channels", "Researching", "Searching", "加载中", "待命中",
    ],
    chatApiPatterns: ["/api/", "/events", "/chat", "/view"],
    preferEnterSubmit: false,
    asyncAgent: true
  )

  static let backgroundRafInitJs: String = #"""
  (() => {
    try {
      if (window.__museRafInstalled) return;
      window.__museRafInstalled = true;
      const origRaf = window.requestAnimationFrame ? window.requestAnimationFrame.bind(window) : null;
      const origCancel = window.cancelAnimationFrame ? window.cancelAnimationFrame.bind(window) : null;
      if (!origRaf) return;
      let nextId = 1;
      const timers = new Map();
      const natives = new Map();
      window.requestAnimationFrame = (cb) => {
        if (typeof cb !== 'function') return 0;
        const id = nextId++;
        if (document.visibilityState === 'hidden') {
          const tid = setTimeout(() => { timers.delete(id); cb(performance.now()); }, 32);
          timers.set(id, tid);
          return id;
        }
        // Race native rAF with a 64ms watchdog timer so occluded WKWebViews / child iframes never stall!
        let fired = false;
        const run = (ts) => {
          if (fired) return;
          fired = true;
          const t = timers.get(id);
          if (t !== undefined) { clearTimeout(t); timers.delete(id); }
          const n = natives.get(id);
          if (n !== undefined) { natives.delete(id); if (origCancel) origCancel(n); }
          cb(ts);
        };
        const tid = setTimeout(() => run(performance.now()), 64);
        timers.set(id, tid);
        const nid = origRaf((ts) => run(ts));
        natives.set(id, nid);
        return id;
      };
      window.cancelAnimationFrame = (id) => {
        if (timers.has(id)) {
          clearTimeout(timers.get(id));
          timers.delete(id);
        }
        if (natives.has(id)) {
          const nid = natives.get(id);
          natives.delete(id);
          if (origCancel) origCancel(nid);
        } else if (origCancel) {
          origCancel(id);
        }
      };
    } catch (_) {}
  })();
  """#

  static let netHookInitJs: String = #"""
  (() => {
    try {
      if (window.__museNet && window.__museNet.installed) return;
      const state = { installed: true, seq: 0, entries: [], wsLastAt: 0, wsText: '', esLastAt: 0, esText: '' };
      window.__museNet = state;
      const TELEMETRY_RE = /google-analytics|googletagmanager|\/_mp\/|\/cdn-cgi\/rum|\/otlp\/|\/pixel\/|\/unread-count|\/consent\/status|\/client-ip|\.(?:js|css|png|jpg|jpeg|svg|woff2?|ico)(?:\?|$)/i;
      const pushEntry = (e) => { state.entries.push(e); if (state.entries.length > 40) state.entries.splice(0, state.entries.length - 40); };
      if (typeof window.fetch === 'function') {
        const origFetch = window.fetch.bind(window);
        window.fetch = function(input, init) {
          let url = '', method = 'GET';
          try {
            url = typeof input === 'string' ? input : (input && input.url ? String(input.url) : '');
            method = ((init && init.method) || (input && input.method) || 'GET').toUpperCase();
          } catch (_) {}
          const p = origFetch(input, init);
          try {
            if (!url || TELEMETRY_RE.test(url)) return p;
            const startedAt = Date.now();
            const entry = { id: ++state.seq, url: url.slice(0, 220), method, startedAt, updatedAt: startedAt, status: 0, contentType: '', isStream: false, done: false, text: '', errorSnippet: '' };
            pushEntry(entry);
            p.then((resp) => {
              try {
                if (!resp) { entry.done = true; return; }
                entry.status = resp.status || 0;
                entry.updatedAt = Date.now();
                const ct = (resp.headers && resp.headers.get ? (resp.headers.get('content-type') || '') : '').toLowerCase();
                entry.contentType = ct;
                if (entry.status >= 400 && resp.clone) {
                  resp.clone().text().then((t) => { entry.errorSnippet = (t || '').replace(/\s+/g, ' ').trim().slice(0, 220); entry.done = true; }).catch(() => { entry.done = true; });
                  return;
                }
                entry.isStream = ct.includes('event-stream') || ct.includes('ndjson') || ct.includes('stream');
                entry.done = !entry.isStream;
              } catch (_) { entry.done = true; }
            }).catch((err) => { entry.done = true; entry.errorSnippet = String(err || '').slice(0, 200); });
          } catch (_) {}
          return p;
        };
      }
    } catch (_) {}
  })();
  """#

  static let wakeGroupWebViewJs: String = #"""
  (() => {
    try {
      window.dispatchEvent(new Event('focus'));
      document.dispatchEvent(new Event('visibilitychange'));
      window.dispatchEvent(new PageTransitionEvent('pageshow', { persisted: true }));
      const txt = (document.body && document.body.innerText) || '';
      const connecting = /(?:正在连接|连接中|Connecting|Reconnecting|离线|重连中)/i.test(txt.slice(0, 600));
      return JSON.stringify({ connecting });
    } catch (_) {
      return JSON.stringify({ connecting: false });
    }
  })();
  """#

  static func buildGroupSendJs(adapter: GroupSiteAdapter, jobId: String, promptText: String) -> String {
    let aJson = jsonString(adapter)
    let jJson = jsonString(jobId)
    let pJson = jsonString(promptText)
    return """
    (() => {
      try {
        const adapter = \(aJson);
        const jobId = \(jJson);
        const promptText = \(pJson);
        const host = (location.hostname || '').toLowerCase();
        const path = (location.pathname || '').toLowerCase();
        const isVis = (el, minW = 16, minH = 12) => {
          if (!el || !el.isConnected) return false;
          const r = el.getBoundingClientRect();
          if (r.width < minW || r.height < minH) return false;
          let cur = el;
          for (let d = 0; cur && cur.nodeType === 1 && d < 8; d++) {
            try {
              const st = getComputedStyle(cur);
              if (st.display === 'none' || st.visibility === 'hidden') return false;
              const op = parseFloat(st.opacity);
              if (!Number.isNaN(op) && op < 0.05) return false;
            } catch (_) {}
            cur = cur.parentElement;
          }
          return true;
        };

        if (window.__museAutoApprove === true && typeof window.__museScanAutoApprove === 'function') {
          if (window.__museScanAutoApprove()) return JSON.stringify({ ok: false, status: 'retry_soon', error: '' });
        }
        if ((typeof window.__museHasPendingApproval === 'function' && window.__museHasPendingApproval())
            || (typeof window.__museFindAuthPrompt === 'function' && window.__museFindAuthPrompt())) {
          return JSON.stringify({ ok: false, status: 'needs_auth', error: 'Detected an authorization confirmation on the page. Please go to that account\\'s page and click Allow.' });
        }

        const loginInputs = document.querySelectorAll('input[type="password"], input[type="email"]');
        let hasLoginForm = false;
        for (const inp of loginInputs) { if (isVis(inp, 40, 18)) { hasLoginForm = true; break; } }

        const isUsableComposer = (el) => {
          if (!el || el.disabled || el.readOnly) return false;
          if (el.getAttribute('aria-disabled') === 'true') return false;
          if (el.getAttribute('contenteditable') === 'false') return false;
          const type = (el.getAttribute('type') || '').toLowerCase();
          if (type === 'hidden' || type === 'password' || type === 'email' || type === 'search') return false;
          const ph = ((el.getAttribute('placeholder') || el.getAttribute('aria-label') || '') + '').toLowerCase();
          if (/\\b(search|filter)\\b|搜索|筛选/.test(ph)) return false;
          return isVis(el, 80, 16);
        };

        let composer = null;
        for (const sel of (adapter.composerSelectors || [])) {
          if (!sel) continue;
          try {
            const matched = Array.from(document.querySelectorAll(sel)).filter(isUsableComposer);
            if (matched.length > 0) {
              matched.sort((a, b) => b.getBoundingClientRect().bottom - a.getBoundingClientRect().bottom);
              composer = matched[0];
              break;
            }
          } catch (_) {}
        }
        if (!composer) {
          const candidates = Array.from(document.querySelectorAll('textarea, [contenteditable="true"], [role="textbox"]'))
            .filter((el) => isUsableComposer(el) && isVis(el, 100, 16));
          candidates.sort((a, b) => {
            const score = (el) => {
              let s = el.getBoundingClientRect().bottom;
              if (el.closest('form')) s += 400;
              if (el.tagName === 'TEXTAREA' || el.id === 'prompt-textarea') s += 120;
              return s;
            };
            return score(b) - score(a);
          });
          composer = candidates[0] || null;
        }

        if (!composer) {
          if ((window.__museAuthCheck && window.__museAuthCheck.status === 'invalid') || hasLoginForm || /^\\/(login|signin|signup|auth)\\b/.test(path)) {
            return JSON.stringify({ ok: false, status: 'logged_out', error: 'This account\\'s sign-in has expired. Please go and sign in again.' });
          }
          const bodyTxt = (document.body && document.body.innerText) || '';
          const hasRetryBtn = Array.from(document.querySelectorAll('button, a, [role="button"]')).some((el) => {
            if (!isVis(el, 16, 12)) return false;
            const label = ((el.innerText || el.getAttribute('aria-label') || '') + '').trim();
            return /^(?:重试|Try again|退出|Log out)$/i.test(label);
          });
          if (/^\\/blocked\\b/.test(path) || (/(?:^|\\n)\\s*(?:出错了|Something went wrong|Application Error|应用出错)\\s*(?:\\n|$)/.test(bodyTxt) && hasRetryBtn)) {
            return JSON.stringify({ ok: false, status: 'page_error', error: 'This account\\'s page has an error. Please check the proxy, or clear and sign in again.' });
          }
          return JSON.stringify({ ok: false, status: 'no_composer', error: 'No chat input found on the current page. Please switch to that account\\'s page to check its sign-in status.' });
        }

        const resolveChatColumn = (comp) => {
          const winH = window.innerHeight || document.documentElement.clientHeight || 800;
          if (comp && comp.isConnected) {
            let cur = comp.parentElement;
            while (cur && cur !== document.body && cur !== document.documentElement) {
              const r = cur.getBoundingClientRect();
              if (r.height >= winH * 0.5 && r.width >= 220) return cur;
              cur = cur.parentElement;
            }
          }
          return document.querySelector('main, [role="main"]') || document.body;
        };
        const resolveComposerBar = (comp, col) => {
          const winH = window.innerHeight || document.documentElement.clientHeight || 800;
          if (!comp || !comp.isConnected) return null;
          let bar = comp;
          let cur = comp.parentElement;
          while (cur && cur !== col && cur !== document.body) {
            const r = cur.getBoundingClientRect();
            if (r.height >= winH * 0.36) break;
            bar = cur;
            cur = cur.parentElement;
          }
          return bar;
        };

        const chatCol = resolveChatColumn(composer);
        const composerBar = resolveComposerBar(composer, chatCol);
        const colRect = chatCol.getBoundingClientRect();

        const adapterAsst = Array.isArray(adapter.assistantMessageSelectors) ? adapter.assistantMessageSelectors.filter(Boolean) : [];
        const baseMsgSelector = '[data-message-author-role], [data-role], [data-testid="message-bubble"], [data-testid="message-text"], [data-testid*="assistant" i], [data-testid*="response" i], [data-testid*="turn" i], article, [class*="markdown" i], [class*="prose" i]';
        const msgSelector = adapterAsst.length ? adapterAsst.join(', ') + ', ' + baseMsgSelector : baseMsgSelector;
        const isExcludedContainer = (el) => Boolean((composerBar && composerBar.contains(el)) || (el.closest && el.closest('nav, aside, header, footer, form')));
        const isMessageWrapper = (el) => {
          const tid = (el.getAttribute('data-testid') || '').toLowerCase();
          if (/list|container|scroll|wrapper|feed|history|timestamp|time|date|header|footer|avatar/.test(tid)) return true;
          const nested = el.querySelectorAll('[data-message-author-role], [data-role], [data-testid="message-bubble"], [data-testid="message-text"], article').length;
          return nested > 1;
        };
        const extractCleanText = (rootNode, skipChrome) => {
          if (!rootNode) return '';
          const skipSel = skipChrome
            ? 'nav, aside, header, footer, form, button, script, style, time, svg, noscript, template, [hidden], [aria-hidden="true"]'
            : 'script, style, time, svg, noscript, template, [hidden], [aria-hidden="true"]';
          const blockSel = 'p, div, li, tr, h1, h2, h3, h4, h5, h6, pre, blockquote, article, section';
          const parts = [];
          let lastBlk = null;
          try {
            const walker = document.createTreeWalker(rootNode, 4);
            let n;
            while ((n = walker.nextNode())) {
              const v = n.nodeValue;
              if (!v || !v.trim()) continue;
              const p = n.parentElement;
              if (!p || (skipChrome && composerBar && composerBar.contains(p)) || (p.closest && p.closest(skipSel))) continue;
              const blk = (p.closest && p.closest(blockSel)) || p;
              if (parts.length > 0 && blk !== lastBlk) parts.push('\\n');
              parts.push(v.trim());
              lastBlk = blk;
            }
          } catch (_) {}
          return parts.join('').replace(/\\n{3,}/g, '\\n\\n').trim();
        };
        const getNodeText = (el) => {
          if (!el) return '';
          const t = (el.innerText || '').trim();
          return t || extractCleanText(el, false);
        };
        const getSearchRoot = () => {
          for (const sel of (adapter.messageListSelectors || [])) {
            if (!sel || sel === 'main') continue;
            try {
              const el = chatCol.querySelector(sel);
              if (el && el.getBoundingClientRect().height > 10) return el;
            } catch (_) {}
          }
          return chatCol.querySelector('[data-testid="message-list"], [data-testid*="chat-messages" i], [data-testid*="message-feed" i]') || chatCol;
        };
        const collectBaseline = () => {
          const sRoot = getSearchRoot();
          const texts = [];
          const els = [];
          let list = [];
          try { list = sRoot.querySelectorAll(msgSelector); } catch (_) { list = sRoot.querySelectorAll(baseMsgSelector); }
          for (const el of list) {
            if (isExcludedContainer(el) || isMessageWrapper(el)) continue;
            if (!isVis(el, 20, 12)) continue;
            els.push(el);
            const txt = getNodeText(el);
            if (txt) texts.push(txt);
          }
          return { texts, els };
        };

        const baselineInfo = collectBaseline();
        const baselineBlocks = baselineInfo.texts;
        const baselineMainText = extractCleanText(getSearchRoot(), true);
        const normWs = (s) => (s || '').replace(/\\s+/g, ' ').trim();
        const stripBaselineTail = (raw) => {
          let s = (raw || '').trim();
          for (let k = 0; k < 6; k++) {
            const next = s.replace(/(?:\\r?\\n|\\s|^)(?:\\d{1,2}:\\d{2}|Muse|已阅读|已发送|已连接|空闲中|复制|Copy|消息|检查下载)$/i, '').trim();
            if (next === s) break;
            s = next;
          }
          return s;
        };
        const baselineCleanSet = new Set();
        for (const bt of baselineBlocks) { const c = stripBaselineTail(bt); if (c) baselineCleanSet.add(c); }
        for (const ln of baselineMainText.split(/\\r?\\n/)) { const c = stripBaselineTail(ln); if (c) baselineCleanSet.add(c); }
        const sRoot = getSearchRoot();
        const baselineDomEls = new WeakSet();
        try { for (const el of sRoot.querySelectorAll('*')) baselineDomEls.add(el); } catch (_) {}
        let lastBaselineEl = baselineInfo.els.length > 0 ? baselineInfo.els[baselineInfo.els.length - 1] : null;
        if (!lastBaselineEl && sRoot) {
          try {
            const allRootEls = Array.from(sRoot.querySelectorAll('*'));
            for (let i = allRootEls.length - 1; i >= 0; i--) {
              const el = allRootEls[i];
              if (!el || isExcludedContainer(el) || el.children.length > 0) continue;
              if (!isVis(el, 8, 8)) continue;
              if ((el.textContent || '').trim()) { lastBaselineEl = el; break; }
            }
          } catch (_) {}
        }
        const baselineMainNorm = normWs(baselineMainText);
        const baselineBlockNorms = baselineBlocks.map((bt) => normWs(stripBaselineTail(bt))).filter((s) => s.length >= 8);
        const lines = promptText.split('\\n').map((l) => l.trim()).filter(Boolean);
        const isFooterLine = (l) => l.includes('do not repeat the bracketed headings above') || l.includes('不要复述上方方括号标题') || l.includes('不要重复上方协议标签') || l.includes('不要重复以上协议标签');
        const promptNeedle = (lines.length >= 2 && isFooterLine(lines[lines.length - 1]))
          ? lines[lines.length - 2]
          : (lines.length > 0 ? lines[lines.length - 1] : promptText.trim());
        const headCandidates = lines.filter((l) => !/^\\[[^\\]]{1,24}\\]$/.test(l) && !isFooterLine(l));
        const headPick = headCandidates.find((l) => {
          const n40 = normWs(l).slice(0, 40);
          return n40 && (!baselineMainNorm || !baselineMainNorm.includes(n40));
        }) || headCandidates[0] || '';
        const promptHead = headPick.slice(0, 48);
        const endMarker = '(Please answer the "Current question" directly; do not repeat the bracketed headings above.)';
        const baselineMarkerCount = baselineMainText ? (baselineMainText.split(endMarker).length - 1) : 0;
        const baselineNeedleCount = (baselineMainText && promptNeedle) ? (baselineMainText.split(promptNeedle).length - 1) : 0;
        const baselineHeadCount = (baselineMainText && promptHead) ? (baselineMainText.split(promptHead).length - 1) : 0;
        const busyRe = /Researching\\s+\\w+|Searching\\s+for\\b|正在搜索|正在联网搜索|正在检索|正在读取|正在解析|正在加载|正在生成|正在处理|努力思考中|努力工作中/gi;
        const baselineBodyBusyCount = ((document.body && document.body.innerText) ? (document.body.innerText.match(busyRe) || []).length : 0);

        if (window.__museNet) { window.__museNet.esText = ''; window.__museNet.wsText = ''; }
        window.__museGroupJobs = window.__museGroupJobs || {};
        if (window.__museGroupJobs[jobId] && window.__museGroupJobs[jobId].observer) {
          try { window.__museGroupJobs[jobId].observer.disconnect(); } catch (_) {}
        }
        const jobRec = {
          jobId, host, composerEl: composer,
          chatColRect: { left: colRect.left, right: colRect.right, width: colRect.width },
          promptText, promptNeedle, promptHead,
          baselineCount: baselineBlocks.length,
          baselineSet: new Set(baselineBlocks.map((t) => t.slice(0, 220))),
          baselineExact: new Set(baselineBlocks),
          baselineCleanSet,
          baselineEls: new Set(baselineInfo.els),
          baselineDomEls,
          lastBaselineEl,
          baselineMainText, baselineMainNorm, baselineBlockNorms,
          baselineLines: new Set(baselineMainText.split(/\\r?\\n/).map((l) => l.trim()).filter(Boolean)),
          baselineMarkerCount, baselineNeedleCount, baselineHeadCount, baselineBodyBusyCount,
          netStartSeq: (window.__museNet && window.__museNet.seq) || 0,
          netStartAt: Date.now(), startedAt: Date.now(), lastDomMutAt: Date.now(),
          observer: null, lastText: '', lastChangedAt: Date.now()
        };
        try {
          if (typeof MutationObserver === 'function') {
            const obs = new MutationObserver(() => { jobRec.lastDomMutAt = Date.now(); });
            obs.observe(getSearchRoot(), { childList: true, subtree: true, characterData: true });
            jobRec.observer = obs;
          }
        } catch (_) {}
        window.__museGroupJobs[jobId] = jobRec;

        composer.focus();
        if (composer.tagName === 'TEXTAREA' || composer.tagName === 'INPUT') {
          const tracker = composer._valueTracker;
          if (tracker && typeof tracker.setValue === 'function') { try { tracker.setValue(''); } catch (_) {} }
          const proto = composer.tagName === 'TEXTAREA' ? HTMLTextAreaElement.prototype : HTMLInputElement.prototype;
          const desc = Object.getOwnPropertyDescriptor(proto, 'value');
          if (desc && typeof desc.set === 'function') desc.set.call(composer, promptText);
          else composer.value = promptText;
          try { composer.dispatchEvent(new InputEvent('input', { bubbles: true, cancelable: true, inputType: 'insertText', data: promptText })); } catch (_) {}
          composer.dispatchEvent(new Event('input', { bubbles: true }));
          composer.dispatchEvent(new Event('change', { bubbles: true }));
        } else {
          try {
            const sel = window.getSelection();
            if (sel) {
              sel.removeAllRanges();
              const range = document.createRange();
              range.selectNodeContents(composer);
              sel.addRange(range);
            }
            document.execCommand('insertText', false, promptText);
          } catch (_) {}
          if ((composer.innerText || '').trim() !== promptText.trim()) {
            composer.textContent = promptText;
            try { composer.dispatchEvent(new InputEvent('beforeinput', { bubbles: true, cancelable: true, inputType: 'insertText', data: promptText })); } catch (_) {}
            try { composer.dispatchEvent(new InputEvent('input', { bubbles: true, cancelable: true, inputType: 'insertText', data: promptText })); } catch (_) { composer.dispatchEvent(new Event('input', { bubbles: true })); }
          }
        }

        const isUsableSendBtn = (b) => {
          if (!b || b.disabled || b.getAttribute('aria-disabled') === 'true') return false;
          if (!isVis(b, 16, 16)) return false;
          const label = ((b.getAttribute('aria-label') || '') + ' ' + (b.getAttribute('title') || '') + ' ' + (b.getAttribute('data-testid') || '') + ' ' + (b.innerText || '')).trim().toLowerCase();
          if (/stop|停止|attach|upload|voice|mic|record|menu|上传|附件|附加|语音|录音|听写|dictat|模型/.test(label)) return false;
          return true;
        };
        const findSendBtn = (allowSvgFallback) => {
          const scopes = [];
          const form = composer.closest('form');
          if (form) scopes.push(form);
          let cur = composer.parentElement;
          for (let d = 0; cur && d < 6; d++) { if (!scopes.includes(cur)) scopes.push(cur); cur = cur.parentElement; }
          for (const sel of (adapter.sendButtonSelectors || [])) {
            if (!sel) continue;
            for (const scope of scopes) {
              try { for (const b of scope.querySelectorAll(sel)) { if (isUsableSendBtn(b)) return b; } } catch (_) {}
            }
            try { for (const b of document.querySelectorAll(sel)) { if (isUsableSendBtn(b)) return b; } } catch (_) {}
          }
          for (const scope of scopes) {
            for (const b of scope.querySelectorAll('button, [role="button"]')) {
              if (!isUsableSendBtn(b)) continue;
              const label = ((b.getAttribute('aria-label') || '') + ' ' + (b.getAttribute('title') || '') + ' ' + (b.getAttribute('data-testid') || '') + ' ' + (b.innerText || '')).trim().toLowerCase();
              if (b.getAttribute('type') === 'submit' || /send|submit|发送|提交|提问/.test(label)) return b;
            }
          }
          if (allowSvgFallback) {
            const near = composer.closest('form') || composer.parentElement?.parentElement || composer.parentElement;
            if (near) {
              const btns = Array.from(near.querySelectorAll('button, [role="button"]')).filter((b) => {
                if (!isUsableSendBtn(b)) return false;
                const label = ((b.getAttribute('aria-label') || '') + ' ' + (b.getAttribute('title') || '') + ' ' + (b.getAttribute('data-testid') || '') + ' ' + (b.innerText || '')).trim().toLowerCase();
                if (/plus|add|新建|历史/.test(label)) return false;
                return Boolean(b.querySelector('svg'));
              });
              if (btns.length > 0) return btns[btns.length - 1];
            }
          }
          return null;
        };
        const dispatchEnter = () => {
          try {
            composer.focus();
            ['keydown', 'keypress', 'keyup'].forEach((evType) => {
              composer.dispatchEvent(new KeyboardEvent(evType, { key: 'Enter', code: 'Enter', keyCode: 13, which: 13, bubbles: true, cancelable: true }));
            });
          } catch (_) {}
        };

        let submitClicked = false;
        const trySubmit = (attempt) => {
          try {
            if (submitClicked) return;
            if (adapter.preferEnterSubmit && attempt === 0) {
              submitClicked = true;
              dispatchEnter();
              setTimeout(() => {
                try {
                  const curBlocks = collectBaseline().texts;
                  const rem = (composer.value || composer.innerText || '').trim();
                  if (curBlocks.length <= baselineBlocks.length && rem.length >= Math.min(20, promptText.trim().length)) {
                    const sb = findSendBtn(true);
                    if (sb) sb.click();
                  }
                } catch (_) {}
              }, 450);
              return;
            }
            const sendBtn = findSendBtn(attempt >= 4);
            if (sendBtn && !sendBtn.disabled && sendBtn.getAttribute('aria-disabled') !== 'true') {
              submitClicked = true;
              composer.focus();
              sendBtn.click();
              setTimeout(() => {
                try {
                  const curBlocks = collectBaseline().texts;
                  const rem = (composer.value || composer.innerText || '').trim();
                  if (curBlocks.length <= baselineBlocks.length && rem.length >= Math.min(20, promptText.trim().length)) {
                    dispatchEnter();
                  }
                } catch (_) {}
              }, 450);
              return;
            }
            if (attempt < 20) { setTimeout(() => trySubmit(attempt + 1), 80); return; }
            submitClicked = true;
            dispatchEnter();
          } catch (_) {}
        };
        Promise.resolve().then(() => { setTimeout(() => trySubmit(0), 60); });
        return JSON.stringify({ ok: true, status: 'sent', error: '' });
      } catch (err) {
        return JSON.stringify({ ok: false, status: 'error', error: String(err && (err.message || err)) });
      }
    })();
    """
  }

  static func buildGroupPollJs(adapter: GroupSiteAdapter, jobId: String, memberAlias: String = "") -> String {
    let aJson = jsonString(adapter)
    let jJson = jsonString(jobId)
    let aliasJson = jsonString(memberAlias)
    return """
    (() => {
      try {
        const adapter = \(aJson);
        const jobId = \(jJson);
        const memberAlias = (\(aliasJson) || '').trim();
        const job = window.__museGroupJobs && window.__museGroupJobs[jobId];
        if (!job) return JSON.stringify({ state: 'error', text: '', error: 'The page was refreshed or the task context was lost.' });

        const isVis = (el, minW = 16, minH = 12) => {
          if (!el || !el.isConnected) return false;
          const r = el.getBoundingClientRect();
          if (r.width < minW || r.height < minH) return false;
          let cur = el;
          for (let d = 0; cur && cur.nodeType === 1 && d < 8; d++) {
            try {
              const st = getComputedStyle(cur);
              if (st.display === 'none' || st.visibility === 'hidden') return false;
              const op = parseFloat(st.opacity);
              if (!Number.isNaN(op) && op < 0.05) return false;
            } catch (_) {}
            cur = cur.parentElement;
          }
          return true;
        };

        if (window.__museAutoApprove === true && typeof window.__museScanAutoApprove === 'function') {
          if (window.__museScanAutoApprove()) return JSON.stringify({ state: 'streaming', text: job.lastText || '' });
        }
        if ((typeof window.__museHasPendingApproval === 'function' && window.__museHasPendingApproval())
            || (typeof window.__museFindAuthPrompt === 'function' && window.__museFindAuthPrompt())) {
          return JSON.stringify({ state: 'needs_auth', text: job.lastText || '', error: 'This account triggered an authorization confirmation. Please click Allow on the native page, then retry.' });
        }

        const isInteractiveBtn = (b) => {
          if (!isVis(b, 12, 12) || b.disabled || b.getAttribute('aria-disabled') === 'true' || b.getAttribute('aria-hidden') === 'true') return false;
          try { if (getComputedStyle(b).pointerEvents === 'none') return false; } catch (_) {}
          return true;
        };
        const sendBtns = Array.from(document.querySelectorAll('button, [role="button"]')).filter((b) => {
          if (!isInteractiveBtn(b)) return false;
          const t = (b.innerText || b.getAttribute('aria-label') || b.getAttribute('title') || b.getAttribute('data-testid') || '').trim();
          return /^(发送|发送消息|Send|Send message)$/i.test(t);
        });
        const overlapsSendBtn = (el) => {
          if (!el || !sendBtns.length) return false;
          const r1 = el.getBoundingClientRect();
          return sendBtns.some((sb) => {
            if (sb === el) return false;
            const r2 = sb.getBoundingClientRect();
            return Math.abs(r1.top - r2.top) < 12 && Math.abs(r1.left - r2.left) < 12;
          });
        };

        const adapterStops = Array.isArray(adapter.stopButtonSelectors) ? adapter.stopButtonSelectors.filter(Boolean) : [];
        const baseStopSelector = 'button[aria-label*="Stop" i], button[aria-label*="停止"], button[data-testid*="stop" i]';
        const stopSelector = adapterStops.length ? adapterStops.join(', ') + ', ' + baseStopSelector : baseStopSelector;
        let domGenerating = false;
        let stopEls = [];
        try { stopEls = document.querySelectorAll(stopSelector); } catch (_) { stopEls = document.querySelectorAll(baseStopSelector); }
        for (const sEl of stopEls) {
          if (sEl.closest && sEl.closest('nav, aside, header')) continue;
          if (!isInteractiveBtn(sEl) || overlapsSendBtn(sEl)) continue;
          domGenerating = true;
          break;
        }
        if (!domGenerating) {
          for (const b of document.querySelectorAll('button, [role="button"]')) {
            if (!isInteractiveBtn(b) || overlapsSendBtn(b)) continue;
            const txt = (b.innerText || b.getAttribute('aria-label') || b.getAttribute('title') || '').trim();
            if (/^(停止|停止生成|Stop|Stop generating)$/i.test(txt)) { domGenerating = true; break; }
          }
        }

        const resolveActiveComposer = () => {
          if (job.composerEl && job.composerEl.isConnected) return job.composerEl;
          for (const sel of (adapter.composerSelectors || [])) {
            if (!sel) continue;
            try {
              const list = Array.from(document.querySelectorAll(sel)).filter((el) => isVis(el, 80, 16));
              if (list.length > 0) { list.sort((a, b) => b.getBoundingClientRect().bottom - a.getBoundingClientRect().bottom); return list[0]; }
            } catch (_) {}
          }
          const fb = Array.from(document.querySelectorAll('textarea, [contenteditable="true"], [role="textbox"]')).filter((el) => isVis(el, 100, 16));
          fb.sort((a, b) => b.getBoundingClientRect().bottom - a.getBoundingClientRect().bottom);
          return fb[0] || null;
        };
        const resolveChatColumn = (comp) => {
          const winH = window.innerHeight || document.documentElement.clientHeight || 800;
          if (comp && comp.isConnected) {
            let cur = comp.parentElement;
            while (cur && cur !== document.body && cur !== document.documentElement) {
              const r = cur.getBoundingClientRect();
              if (r.height >= winH * 0.5 && r.width >= 220) return cur;
              cur = cur.parentElement;
            }
          }
          return document.querySelector('main, [role="main"]') || document.body;
        };
        const resolveComposerBar = (comp, col) => {
          const winH = window.innerHeight || document.documentElement.clientHeight || 800;
          if (!comp || !comp.isConnected) return null;
          let bar = comp;
          let cur = comp.parentElement;
          while (cur && cur !== col && cur !== document.body) {
            const r = cur.getBoundingClientRect();
            if (r.height >= winH * 0.36) break;
            bar = cur;
            cur = cur.parentElement;
          }
          return bar;
        };

        const activeComposer = resolveActiveComposer();
        if (activeComposer) job.composerEl = activeComposer;
        const composerVal = activeComposer ? (activeComposer.value || activeComposer.innerText || '').trim() : '';
        const chatCol = resolveChatColumn(activeComposer);
        const composerBar = resolveComposerBar(activeComposer, chatCol);
        const colRect = (chatCol && chatCol !== document.body) ? chatCol.getBoundingClientRect() : (job.chatColRect || null);

        if (!domGenerating && composerBar && composerVal === '') {
          for (const b of composerBar.querySelectorAll('button, [role="button"]')) {
            if (!isInteractiveBtn(b) || overlapsSendBtn(b)) continue;
            const rectSvg = b.querySelector('svg rect');
            if (rectSvg && !b.querySelector('svg path, svg circle, svg line, svg polyline, svg polygon')) {
              const rRect = rectSvg.getBoundingClientRect();
              const rw = parseFloat(rectSvg.getAttribute('width') || '0') || rRect.width;
              const rh = parseFloat(rectSvg.getAttribute('height') || '0') || rRect.height;
              if (rw >= 6 && rw <= 20 && rh >= 6 && Math.abs(rw - rh) <= 2) { domGenerating = true; break; }
            }
          }
        }

        const busyRe = /Researching\\s+\\w+|Searching\\s+for\\b|正在搜索|正在联网搜索|正在检索|正在读取|正在解析|正在加载|正在生成|正在处理|努力思考中|努力工作中/gi;
        const curBodyBusyCount = ((document.body && document.body.innerText) ? (document.body.innerText.match(busyRe) || []).length : 0);
        if (curBodyBusyCount > (job.baselineBodyBusyCount || 0)) domGenerating = true;

        const extraWords = Array.isArray(adapter.transientStatusWords) ? adapter.transientStatusWords.map((w) => String(w || '').trim()).filter(Boolean) : [];
        const extraIdleRe = /^(?:空闲中|已连接|已阅读|消息|检查下载|Idle|Connected|Muse)$/i;
        let statusBusy = false;
        let progressText = '';
        const isIdleOnlyStatus = (s) => /^(?:(?:Muse|空闲中|已连接|已阅读|消息|检查下载|Idle|Connected)[….\\s]*)+$/i.test((s || '').trim());
        const isTransientStatusText = (s) => {
          const t = (s || '').trim();
          if (!t) return false;
          if (memberAlias && t.toLowerCase() === memberAlias.toLowerCase()) return true;
          if (extraWords.some((w) => t === w || t === ('Muse\\n' + w))) return true;
          return /^(?:(?:Muse)[ \\t\\r\\n]+(?:正在[\\u4e00-\\u9fa5]{1,10}|[\\u4e00-\\u9fa5]{1,8}中|已连接|已阅读|消息|Thinking|Warming\\s*up|Still\\s+sending|Sending|Working|Searching|Researching|Replying|Retrieving|Loading|Idle|Connected)[….\\s]*|(?:Muse)[ \\t\\r\\n]*|(?:正在预热|预热中|空闲中|已连接|连接中|正在连接|仍在发送中|发送中|努力工作中|工作中|努力思考中|正在思考|思考中|正在搜索|正在搜索网页|正在联网搜索|搜索中|正在检索|检索中|正在回复|回复中|正在分析|分析中|正在查询|查询中|正在处理|处理中|正在生成|生成中|正在准备|准备中|加载中|待命中|已阅读|消息|检查下载|Thinking|Warming\\s*up|Still\\s+sending|Sending|Working|Searching|Researching|Replying|Retrieving|Loading|Idle|Connected)[….\\s]*)+$/i.test(t);
        };
        const isTransientProgressOnly = (txt) => {
          const s = (txt || '').trim();
          if (!s) return false;
          if (isTransientStatusText(s)) return !isIdleOnlyStatus(s) && (!memberAlias || s.toLowerCase() !== memberAlias.toLowerCase());
          const lines = s.split(/\\r?\\n/).map((l) => l.trim().replace(/[。….\\s]+$/g, '')).filter(Boolean);
          if (lines.length === 0 || lines.length > 3 || s.length > 100) return false;
          return lines.every((l) =>
            /^(?:Muse)$/i.test(l)
            || (memberAlias && l.toLowerCase() === memberAlias.toLowerCase())
            || /^(?:正在|努力|准备|开始)[^\\n。！？!?]{1,32}$/.test(l)
            || /^[\\u4e00-\\u9fa5A-Za-z0-9 _\\-]{1,18}中$/.test(l)
            || /^(?:正在|努力|开始)?(?:搜索|联网搜索|检索|查询|思考|深度思考|分析|阅读|读取|读入|解析|打开|下载|提取|整合|合并|修订|完善|优化|确认|等待|接收|获取|拉取|同步|写入|保存|浏览|整理|生成|处理|准备|加载|连接|预热|调用|执行|工作|研究|检查|审阅|评审|核对|评估|起草|撰写|编写|规划|制定|综合|汇总|梳理|对比|查看|构思|草拟|校验|复核|总结)[^\\n。！？!?]{0,30}$/.test(l)
            || /^(?:已(?:搜索|阅读|读取|检索|解析|接收|获取|加载|打开|提取|合并|整合|浏览|思考|检查|审阅|核对)[^\\n。！？!?]{0,24})$/.test(l)
            || /^(?:Searching|Researching|Thinking|Analyzing|Reading|Browsing|Generating|Loading|Fetching|Parsing|Opening|Merging|Synthesizing|Processing|Preparing|Running|Calling|Executing|Working|Warming\\s*up|Still\\s+sending|Sending|Retrieving|Checking|Reviewing|Drafting|Writing|Planning|Summarizing|Verifying|Evaluating)\\b[^\\n.!?]{0,70}$/i.test(l)
          );
        };
        const escRe = (v) => v.replace(/[.*+?^${}()|[\\]\\\\]/g, '\\\\$&');
        const cleanChrome = (txt) => {
          let s = (txt || '')
            .replace(/(\\r?\\n\\s*(复制|Copy|Copy code|Regenerate|重新生成|重试|Retry|Share|分享|Edit|编辑|Like|Dislike)\\s*)+$/gi, '')
            .trim();
          if (isTransientProgressOnly(s)) { statusBusy = true; if (!progressText) progressText = s; return ''; }
          if (isTransientStatusText(s)) { if (!isIdleOnlyStatus(s) && !extraIdleRe.test(s)) statusBusy = true; return ''; }
          const leadStatusRe = /^(?:(?:Muse)\\s*\\r?\\n+|(?:正在预热|预热中|空闲中|仍在发送中|发送中|正在搜索网页|正在联网搜索|正在搜索|搜索中|正在思考|思考中|读取中|解析中|处理中|生成中|正在[^\\r\\n。！？!?]{1,28}[。….]?|已(?:搜索|阅读|读取|检索|解析)[^\\r\\n]{0,20}[。….]?|Thinking[.\\s]*|Searching[.\\s]*|Reading[.\\s]*|Thought for \\d+s?)\\s*\\r?\\n+)+/i;
          s = s.replace(leadStatusRe, '').trim();
          const tailRe = /(?:(?:Muse)[ \\t\\r\\n]+(?:正在[\\u4e00-\\u9fa5]{1,10}|[\\u4e00-\\u9fa5]{1,8}中|已连接|已阅读|消息|Thinking|Warming\\s*up|Still\\s+sending|Sending|Working|Searching|Researching|Replying|Retrieving|Loading|Idle|Connected)(?:[ \\t\\r\\n]+消息)?)+$|(?:\\r?\\n|\\s|^)(?:Muse|已连接|连接中|正在连接|正在预热|预热中|空闲中|仍在发送中|发送中|努力工作中|工作中|努力思考中|正在思考|思考中|正在搜索|正在搜索网页|搜索中|正在检索|检索中|正在回复|回复中|正在分析|分析中|正在查询|查询中|正在处理|处理中|正在生成|生成中|正在准备|准备中|加载中|待命中|消息|检查下载|停止|发送|Still\\s+sending|Sending|已阅读|附加文件|开始听写|添加附件|发送消息|留下心情|共享页面|更多选项|\\d{1,2}:\\d{2})$/i;
          for (let k = 0; k < 10; k++) {
            let next = s.replace(tailRe, '').trim();
            if (memberAlias) {
              const aliasRe = new RegExp('(?:\\\\r?\\\\n|^)\\\\s*' + escRe(memberAlias) + '\\\\s*$', 'i');
              next = next.replace(aliasRe, '').trim();
            }
            for (const ew of extraWords) {
              const ewRe = new RegExp('(?:\\\\r?\\\\n|\\\\s|^)(?:Muse\\\\s+)?' + escRe(ew) + '$', 'i');
              next = next.replace(ewRe, '').trim();
            }
            if (next === s) break;
            s = next;
          }
          if (isTransientProgressOnly(s)) { statusBusy = true; if (!progressText) progressText = s; return ''; }
          if (isTransientStatusText(s)) { if (!isIdleOnlyStatus(s) && !extraIdleRe.test(s)) statusBusy = true; return ''; }
          return s;
        };

        const normWs = (s) => (s || '').replace(/\\s+/g, ' ').trim();
        const promptNorm = (job.promptText || '').trim();
        const promptNormWs = normWs(promptNorm);
        const isSameAsPrompt = (t) => {
          const s = (t || '').trim();
          if (!s || s === promptNorm) return true;
          const nt = normWs(s);
          if (nt.length >= 12 && promptNormWs.includes(nt)) return true;
          if (job.promptHead && s.includes(job.promptHead) && s.length <= promptNorm.length + 120) return true;
          if ((promptNorm.startsWith('[Stage requirements]') || promptNorm.startsWith('[阶段要求]')) && (s.startsWith('[Stage requirements]') || s.startsWith('[阶段要求]')) && s.length <= promptNorm.length + 120) return true;
          if (job.promptNeedle && s === job.promptNeedle && s.length <= promptNorm.length + 12) return true;
          if ((s.includes('do not repeat the bracketed headings above') || s.includes('不要复述上方方括号标题') || s.includes('不要重复上方协议标签') || s.includes('不要重复以上协议标签')) && (s.includes('[Current question]') || s.includes('[当前问题]') || s.includes('[用户问题]') || s.includes('[当前群聊发言]'))) return true;
          return false;
        };

        let scopedList = null;
        for (const sel of (adapter.messageListSelectors || [])) {
          if (!sel || sel === 'main') continue;
          try {
            const el = chatCol.querySelector(sel);
            if (el && el.getBoundingClientRect().height > 10) { scopedList = el; break; }
          } catch (_) {}
        }
        if (!scopedList) scopedList = chatCol.querySelector('[data-testid="message-list"], [data-testid*="chat-messages" i], [data-testid*="message-feed" i]');
        const searchRoot = scopedList || chatCol;
        const isOutOfColBounds = (el) => {
          if (!colRect || colRect.width < 120 || !el || !el.getBoundingClientRect) return false;
          const r = el.getBoundingClientRect();
          if (r.width === 0 && r.height === 0) return false;
          return r.right < colRect.left - 16 || r.left > colRect.right + 16;
        };
        const isExcluded = (el) => Boolean((composerBar && composerBar.contains(el)) || (el.closest && el.closest('nav, aside, header, footer, form')) || isOutOfColBounds(el));
        const isMessageWrapper = (el) => {
          const tid = (el.getAttribute('data-testid') || '').toLowerCase();
          if (/list|container|scroll|wrapper|feed|history|timestamp|time|date|header|footer|avatar/.test(tid)) return true;
          const nested = el.querySelectorAll('[data-message-author-role], [data-role], [data-testid="message-bubble"], [data-testid="message-text"], article').length;
          return nested > 1;
        };
        const extractCleanText = (rootNode, skipChrome) => {
          if (!rootNode) return '';
          const skipSel = skipChrome
            ? 'nav, aside, header, footer, form, button, script, style, time, svg, noscript, template, [hidden], [aria-hidden="true"]'
            : 'script, style, time, svg, noscript, template, [hidden], [aria-hidden="true"]';
          const blockSel = 'p, div, li, tr, h1, h2, h3, h4, h5, h6, pre, blockquote, article, section';
          const parts = [];
          let lastBlk = null, lastRow = null, lastCell = null;
          try {
            const walker = document.createTreeWalker(rootNode, 4);
            let n;
            while ((n = walker.nextNode())) {
              const v = n.nodeValue;
              if (!v || !v.trim()) continue;
              const p = n.parentElement;
              if (!p || (skipChrome && composerBar && composerBar.contains(p)) || (p.closest && p.closest(skipSel))) continue;
              if (skipChrome && isOutOfColBounds(p)) continue;
              const row = p.closest ? p.closest('tr') : null;
              const cell = p.closest ? p.closest('td, th') : null;
              const blk = (p.closest && p.closest(blockSel)) || p;
              if (parts.length > 0) {
                if (row && row === lastRow && cell && cell !== lastCell) parts.push(' | ');
                else if (blk !== lastBlk) parts.push('\\n');
              }
              parts.push(v.trim());
              lastBlk = blk; lastRow = row; lastCell = cell;
            }
          } catch (_) {}
          return parts.join('').replace(/\\n{3,}/g, '\\n\\n').trim();
        };
        const getNodeText = (el) => {
          if (!el) return '';
          if (el.querySelector && el.querySelector('table, tr')) return extractCleanText(el, false);
          const t = (el.innerText || '').trim();
          return t || extractCleanText(el, false);
        };
        // Serialize a reply's DOM back to markdown (desktop domToMarkdown).
        // Plain text extraction loses headings, emphasis, lists, and code,
        // so the bubble would have nothing to render. acceptEl, when given,
        // limits the walk to elements after the user's turn; unaccepted
        // wrappers are still descended into. Matching/baseline checks keep
        // using the plain text paths.
        const domToMarkdown = (rootNode, acceptEl) => {
          if (!rootNode) return '';
          const skipTags = new Set(['SCRIPT', 'STYLE', 'BUTTON', 'SVG', 'TIME', 'NAV', 'ASIDE', 'HEADER', 'FOOTER', 'FORM', 'NOSCRIPT', 'TEMPLATE', 'IMG', 'INPUT', 'TEXTAREA', 'SELECT']);
          const wrapInline = (inner, marker) => {
            const core = inner.trim();
            if (!core || core.includes(marker)) return inner;
            const lead = /^\\s/.test(inner) ? ' ' : '';
            const trail = /\\s$/.test(inner) ? ' ' : '';
            return lead + marker + core + marker + trail;
          };
          const serialize = (node, listDepth, parentAccepted = true) => {
            if (node.nodeType === 3) return parentAccepted ? (node.nodeValue || '').replace(/\\s+/g, ' ') : '';
            if (node.nodeType !== 1) return '';
            const el = node;
            const tag = el.tagName;
            if (skipTags.has(tag) || el.hasAttribute('hidden') || el.getAttribute('aria-hidden') === 'true') return '';
            if (composerBar && composerBar.contains(el)) return '';
            try {
              const st = getComputedStyle(el);
              if (st.display === 'none' || st.visibility === 'hidden') return '';
            } catch (_) {}
            const accepted = !acceptEl || acceptEl(el);
            const children = () => Array.from(el.childNodes).map((c) => serialize(c, listDepth, accepted)).join('');
            if (!accepted) return children();
            if (tag === 'BR') return '\\n';
            if (tag === 'HR') return '\\n\\n---\\n\\n';
            if (tag === 'PRE') {
              const codeEl = el.querySelector('code');
              const cls = (codeEl && codeEl.className) || el.className || '';
              const langMatch = String(cls).match(/language-([\\w+-]+)/);
              const code = (el.textContent || '').replace(/\\n+$/, '');
              if (!code.trim()) return '';
              return '\\n\\n```' + (langMatch ? langMatch[1] : '') + '\\n' + code + '\\n```\\n\\n';
            }
            if (tag === 'TABLE') {
              const rows = Array.from(el.querySelectorAll('tr')).map((tr) =>
                Array.from(tr.querySelectorAll('th, td')).map((cell) =>
                  Array.from(cell.childNodes).map((c) => serialize(c, listDepth, true)).join('').replace(/\\s+/g, ' ').replace(/\\|/g, '/').trim()
                )
              ).filter((cells) => cells.length);
              if (!rows.length) return '';
              const width = Math.max(...rows.map((r) => r.length));
              const line = (cells) => '| ' + Array.from({ length: width }, (_, i) => cells[i] || '').join(' | ') + ' |';
              const out = [line(rows[0]), '| ' + Array.from({ length: width }, () => '---').join(' | ') + ' |'];
              for (const cells of rows.slice(1)) out.push(line(cells));
              return '\\n\\n' + out.join('\\n') + '\\n\\n';
            }
            if (/^H[1-6]$/.test(tag)) {
              const text = children().replace(/\\s+/g, ' ').trim();
              return text ? '\\n\\n' + '#'.repeat(Number(tag[1])) + ' ' + text + '\\n\\n' : '';
            }
            if (tag === 'UL' || tag === 'OL') {
              const items = Array.from(el.children).filter((c) => c.tagName === 'LI');
              const body = items.map((li, i) => {
                const inner = Array.from(li.childNodes).map((c) => serialize(c, listDepth + 1, true)).join('').trim();
                const prefix = '  '.repeat(listDepth) + (tag === 'OL' ? (i + 1) + '. ' : '- ');
                return prefix + inner.replace(/\\n{2,}/g, '\\n');
              }).filter((line) => line.trim().length > 2);
              return body.length ? '\\n' + body.join('\\n') + '\\n' : '';
            }
            if (tag === 'LI') return children();
            if (tag === 'BLOCKQUOTE') {
              const text = children().trim();
              if (!text) return '';
              return '\\n\\n' + text.split('\\n').map((l) => '> ' + l).join('\\n') + '\\n\\n';
            }
            if (tag === 'STRONG' || tag === 'B') return wrapInline(children(), '**');
            if (tag === 'EM' || tag === 'I') return wrapInline(children(), '*');
            if (tag === 'DEL' || tag === 'S' || tag === 'STRIKE') return wrapInline(children(), '~~');
            if (tag === 'CODE') {
              const code = (el.textContent || '').replace(/\\s+/g, ' ').trim();
              if (!code) return '';
              return code.includes('`') ? '``' + code + '``' : '`' + code + '`';
            }
            if (tag === 'A') {
              const text = children().replace(/\\s+/g, ' ').trim();
              const href = el.href || '';
              if (!text) return '';
              if (/^https?:\\/\\//i.test(href) && href !== text) {
                return '[' + text + '](' + href.replace(/\\)/g, '%29') + ')';
              }
              return text;
            }
            if (['P', 'DIV', 'SECTION', 'ARTICLE', 'MAIN', 'FIGURE', 'FIGCAPTION', 'DETAILS', 'SUMMARY'].includes(tag)) {
              const body = children();
              return body.trim() ? '\\n\\n' + body.trim() + '\\n\\n' : '';
            }
            return children();
          };
          let out = '';
          try { out = serialize(rootNode, 0); } catch (_) { return ''; }
          return out.split(/(```[\\s\\S]*?```)/g).map((chunk) =>
            chunk.startsWith('```') ? chunk : chunk
              .replace(/[ \\t]+/g, ' ')
              .replace(/ +\\n/g, '\\n')
              .replace(/\\n +(?![-*] |\\d+\\. |> )/g, '\\n')
              .replace(/\\n{3,}/g, '\\n\\n')
          ).join('').trim();
        };
        const stripTailLite = (raw) => {
          let s = (raw || '').trim();
          for (let k = 0; k < 6; k++) {
            const next = s.replace(/(?:\\r?\\n|\\s|^)(?:\\d{1,2}:\\d{2}|Muse|已阅读|已发送|已连接|空闲中|复制|Copy|消息|检查下载)$/i, '').trim();
            if (next === s) break;
            s = next;
          }
          return s;
        };
        const isOldBaselineText = (t) => {
          const raw = (t || '').trim();
          if (!raw) return true;
          const stripped = stripTailLite(raw);
          const nt = normWs(stripped);
          if (!nt) return true;
          if (job.baselineExact && (job.baselineExact.has(raw) || job.baselineExact.has(stripped))) return true;
          if (job.baselineCleanSet && (job.baselineCleanSet.has(raw) || job.baselineCleanSet.has(stripped))) return true;
          if (job.baselineLines && (job.baselineLines.has(raw) || job.baselineLines.has(stripped))) return true;
          if (nt.length >= 4 && job.baselineMainNorm && job.baselineMainNorm.includes(nt)) return true;
          if (nt.length >= 60 && job.baselineMainNorm) {
            const head48 = nt.slice(0, 48), tail48 = nt.slice(-48);
            if (job.baselineMainNorm.includes(head48) && job.baselineMainNorm.includes(tail48)) return true;
            const tLines = stripped.split(/\\r?\\n/).map((l) => normWs(l)).filter((l) => l.length >= 12);
            if (tLines.length >= 3) {
              let hits = 0;
              for (const ln of tLines) { if (job.baselineMainNorm.includes(ln)) hits++; }
              if (hits / tLines.length >= 0.7) return true;
            }
          }
          if (nt.length >= 24 && Array.isArray(job.baselineBlockNorms)) {
            for (const b of job.baselineBlockNorms) {
              if (b.includes(nt) || (nt.includes(b) && b.length >= nt.length * 0.75)) return true;
            }
          }
          return false;
        };
        const isBaselineNode = (el) => Boolean(el && job.baselineDomEls && job.baselineDomEls.has(el));
        const isAfterLastBaseline = (el) => Boolean(
          el && job.lastBaselineEl && job.lastBaselineEl.isConnected
          && el !== job.lastBaselineEl && !el.contains(job.lastBaselineEl) && !job.lastBaselineEl.contains(el)
          && (job.lastBaselineEl.compareDocumentPosition(el) & 4)
        );

        const adapterAsst = Array.isArray(adapter.assistantMessageSelectors) ? adapter.assistantMessageSelectors.filter(Boolean) : [];
        const baseMsgSelector = '[data-message-author-role], [data-role], [data-testid="message-bubble"], [data-testid="message-text"], [data-testid*="assistant" i], [data-testid*="response" i], [data-testid*="turn" i], article, [class*="markdown" i], [class*="prose" i]';
        const allNodesSelector = adapterAsst.length ? adapterAsst.join(', ') + ', ' + baseMsgSelector : baseMsgSelector;
        let rawNodeList = [];
        try { rawNodeList = Array.from(searchRoot.querySelectorAll(allNodesSelector)); } catch (_) { rawNodeList = Array.from(searchRoot.querySelectorAll(baseMsgSelector)); }
        const allNodes = rawNodeList.filter((el) => !isExcluded(el) && !isMessageWrapper(el) && isVis(el, 20, 12));

        const fullMain = extractCleanText(searchRoot, true);
        const endMarker = '(Please answer the "Current question" directly; do not repeat the bracketed headings above.)';
        const markerIdx = fullMain.lastIndexOf(endMarker);
        const needleIdx = job.promptNeedle ? fullMain.lastIndexOf(job.promptNeedle) : -1;
        const curMarkerCount = fullMain ? (fullMain.split(endMarker).length - 1) : 0;
        const curNeedleCount = (fullMain && job.promptNeedle) ? (fullMain.split(job.promptNeedle).length - 1) : 0;
        const curHeadCount = (fullMain && job.promptHead) ? (fullMain.split(job.promptHead).length - 1) : 0;
        const hasNewMarker = curMarkerCount > (job.baselineMarkerCount || 0);
        const hasNewNeedle = curNeedleCount > (job.baselineNeedleCount || 0);
        const hasNewHead = curHeadCount > (job.baselineHeadCount || 0);
        const hasNewUserTurn = hasNewMarker || hasNewNeedle || hasNewHead;

        let userIdx = -1;
        const needleFull = job.promptNeedle || '';
        const needlePrefix = needleFull.length > 24 ? needleFull.slice(0, 24) : needleFull;
        const headFull = job.promptHead || '';
        const headPrefix = headFull.length > 24 ? headFull.slice(0, 24) : headFull;
        const matchesPromptSig = (txt) => Boolean(
          txt && (
            (needleFull && txt.includes(needleFull))
            || (needlePrefix.length >= 6 && txt.includes(needlePrefix))
            || (headFull && txt.includes(headFull))
            || (headPrefix.length >= 8 && txt.includes(headPrefix))
          )
        );
        if (needlePrefix || headPrefix || hasNewMarker) {
          for (let i = allNodes.length - 1; i >= 0; i--) {
            const el = allNodes[i];
            const rawT = getNodeText(el);
            if (!rawT) continue;
            if (isBaselineNode(el) && (!hasNewUserTurn || isOldBaselineText(rawT))) continue;
            if (matchesPromptSig(rawT) || (hasNewMarker && !isBaselineNode(el) && rawT.includes(endMarker))) { userIdx = i; break; }
          }
        }
        let userAnchorEl = userIdx >= 0 ? allNodes[userIdx] : null;
        if (!userAnchorEl && (needlePrefix || headPrefix || hasNewMarker)) {
          try {
            const walker = document.createTreeWalker(searchRoot, 4);
            let tNode;
            while ((tNode = walker.nextNode())) {
              const p = tNode.parentElement;
              if (!p || isExcluded(p)) continue;
              const v = (tNode.nodeValue || '').trim();
              if (!v) continue;
              if (isBaselineNode(p) && (!hasNewUserTurn || isOldBaselineText(v))) continue;
              if (matchesPromptSig(v) || (hasNewMarker && !isBaselineNode(p) && v.includes(endMarker))) userAnchorEl = p;
            }
          } catch (_) {}
        }

        let userTurnBox = userAnchorEl;
        if (userTurnBox) {
          const trivialSiblingRe = /^(?:\\d{1,2}:\\d{2}|👍|❤️|😂|🎉|复制|编辑|重试|Copy|Edit|Retry|已发送|已读)$/i;
          let cur = userTurnBox.parentElement;
          while (cur && cur !== searchRoot && cur !== chatCol && cur !== document.body) {
            if (composerBar && cur.contains(composerBar)) break;
            if (job.lastBaselineEl && job.lastBaselineEl.isConnected && cur.contains(job.lastBaselineEl)) break;
            const ct = (cur.innerText || '').trim();
            if (ct.length > promptNorm.length + 120) break;
            let hasAssistantSibling = false, seenBranch = false;
            for (const ch of cur.children) {
              if (ch === userTurnBox || ch.contains(userTurnBox)) { seenBranch = true; continue; }
              if (seenBranch) {
                const st = (ch.innerText || '').trim();
                if (st && !trivialSiblingRe.test(st)) { hasAssistantSibling = true; break; }
              }
            }
            if (hasAssistantSibling) break;
            userTurnBox = cur;
            cur = cur.parentElement;
          }
        }

        const extractAfterUserTurn = (rootNode, turnBox) => {
          if (!rootNode || !turnBox) return { text: '', hasFreshDom: false };
          const skipSel = 'nav, aside, header, footer, form, button, script, style, time, svg, noscript, template, [hidden], [aria-hidden="true"]';
          const blockSel = 'p, div, li, tr, h1, h2, h3, h4, h5, h6, pre, blockquote, article, section';
          const parts = [];
          let hasFreshDom = false, lastBlk = null, lastRow = null, lastCell = null;
          try {
            const walker = document.createTreeWalker(rootNode, 4);
            let n;
            while ((n = walker.nextNode())) {
              const v = n.nodeValue;
              if (!v || !v.trim()) continue;
              const p = n.parentElement;
              if (!p || (composerBar && composerBar.contains(p)) || (p.closest && p.closest(skipSel))) continue;
              if (turnBox === p || turnBox.contains(p) || (turnBox.compareDocumentPosition(p) & 4) === 0) continue;
              if (isBaselineNode(p) && job.lastBaselineEl && job.lastBaselineEl.isConnected && (job.lastBaselineEl.compareDocumentPosition(p) & 4) === 0) continue;
              if (isOutOfColBounds(p) || !isVis(p, 1, 1)) continue;
              if (!isBaselineNode(p)) hasFreshDom = true;
              const row = p.closest ? p.closest('tr') : null;
              const cell = p.closest ? p.closest('td, th') : null;
              const blk = (p.closest && p.closest(blockSel)) || p;
              if (parts.length > 0) {
                if (row && row === lastRow && cell && cell !== lastCell) parts.push(' | ');
                else if (blk !== lastBlk) parts.push('\\n');
              }
              parts.push(v.trim());
              lastBlk = blk; lastRow = row; lastCell = cell;
            }
          } catch (_) {}
          return { text: parts.join('').replace(/\\n{3,}/g, '\\n\\n').trim(), hasFreshDom };
        };

        const isBeforeUserAnchor = (el) => {
          const ref = userTurnBox || userAnchorEl;
          if (!ref || !el) return false;
          if (el === ref || el.contains(ref) || ref.contains(el)) return true;
          return (ref.compareDocumentPosition(el) & 4) === 0;
        };

        const sentIntoDom = Boolean(userTurnBox) || userIdx >= 0 || hasNewUserTurn || allNodes.length > (job.baselineCount || 0);
        const stillUnsent = !sentIntoDom && composerVal.length >= Math.min(20, promptNorm.length) && composerVal === promptNorm;

        const now = Date.now();
        const isAsyncAgent = Boolean(adapter.asyncAgent);
        const netState = window.__museNet;
        const apiPats = Array.isArray(adapter.chatApiPatterns) ? adapter.chatApiPatterns.map((p) => String(p || '').toLowerCase()).filter(Boolean) : [];
        const netEntries = (netState && Array.isArray(netState.entries)) ? netState.entries.filter((e) => e && e.id > (job.netStartSeq || 0)) : [];
        const relevantNet = netEntries.filter((e) => {
          const u = (e.url || '').toLowerCase();
          const patMatch = apiPats.length ? apiPats.some((p) => u.includes(p)) : false;
          return e.method === 'POST' || e.isStream || patMatch;
        });
        const poolNet = relevantNet.filter((e) => e.method === 'POST' || e.isStream);
        const activePostStream = poolNet.some((e) => (e.method === 'POST' || (e.isStream && !isAsyncAgent)) && !e.done && (now - (e.updatedAt || e.startedAt || 0)) < 12000);
        const activePushStream = !isAsyncAgent && Boolean(netState && ((netState.wsLastAt > (job.netStartAt || 0) && now - netState.wsLastAt < 4000) || (netState.esLastAt > (job.netStartAt || 0) && now - netState.esLastAt < 4000)));
        const netGenerating = activePostStream || activePushStream;

        let candidateText = '';
        let candidateMarkdown = '';
        if (!stillUnsent) {
          const confirmedNewTurn = Boolean(userTurnBox) && (!isBaselineNode(userTurnBox) || hasNewUserTurn);
          if (confirmedNewTurn) {
            const afterRes = extractAfterUserTurn(searchRoot, userTurnBox);
            const afterDom = cleanChrome(afterRes.text);
            if (afterDom && !isSameAsPrompt(afterDom)) {
              if (!isOldBaselineText(afterDom) || (afterRes.hasFreshDom && afterDom.length <= 80)) {
                candidateText = afterDom;
                candidateMarkdown = domToMarkdown(searchRoot, (el) =>
                  el !== userTurnBox && !userTurnBox.contains(el) &&
                  (userTurnBox.compareDocumentPosition(el) & 4) !== 0 &&
                  !isExcluded(el));
              }
            }
          }

          if (!candidateText && (confirmedNewTurn || hasNewUserTurn || allNodes.length > (job.baselineCount || 0))) {
            const baseAsstSelector = '[data-message-author-role="assistant"], [data-role="assistant"], [data-testid*="assistant" i]';
            const assistantSelector = adapterAsst.length ? adapterAsst.join(', ') + ', ' + baseAsstSelector : baseAsstSelector;
            let rawAsstNodes = [];
            try { rawAsstNodes = Array.from(searchRoot.querySelectorAll(assistantSelector)); } catch (_) { rawAsstNodes = Array.from(searchRoot.querySelectorAll(baseAsstSelector)); }
            const assistantNodes = rawAsstNodes.filter((el) => !isExcluded(el) && !isMessageWrapper(el) && isVis(el, 20, 12));
            const collectedAsst = [];
            for (const node of assistantNodes) {
              if (isBeforeUserAnchor(node)) continue;
              if (job.baselineEls && job.baselineEls.has(node)) continue;
              if (isBaselineNode(node) && isOldBaselineText(cleanChrome(getNodeText(node)))) continue;
              if (!userTurnBox && job.lastBaselineEl && job.lastBaselineEl.isConnected && !isAfterLastBaseline(node)) continue;
              if (assistantNodes.some((other) => other !== node && other.contains(node))) continue;
              const t = cleanChrome(getNodeText(node));
              if (!t || isSameAsPrompt(t)) continue;
              const allowShortRepeat = confirmedNewTurn && !isBaselineNode(node) && t.length <= 80;
              if (!allowShortRepeat && isOldBaselineText(t)) continue;
              collectedAsst.push({ text: t, node });
            }
            if (collectedAsst.length > 0) {
              const picked = userTurnBox ? collectedAsst : [collectedAsst[collectedAsst.length - 1]];
              candidateText = picked.map((x) => x.text).join('\\n\\n');
              candidateMarkdown = picked.map((x) => domToMarkdown(x.node)).filter(Boolean).join('\\n\\n');
            }
          }

          if (!candidateText && !userTurnBox && (hasNewUserTurn || allNodes.length > (job.baselineCount || 0))) {
            for (let i = allNodes.length - 1; i >= 0; i--) {
              if (i < (job.baselineCount || 0)) continue;
              const el = allNodes[i];
              if (job.baselineEls && job.baselineEls.has(el)) continue;
              if (isBaselineNode(el)) continue;
              if (job.lastBaselineEl && job.lastBaselineEl.isConnected && !isAfterLastBaseline(el)) continue;
              if (el.getAttribute('data-message-author-role') === 'user' || el.getAttribute('data-role') === 'user') continue;
              const rawElText = getNodeText(el);
              if (!rawElText || matchesPromptSig(rawElText)) continue;
              if (job.baselineSet && job.baselineSet.has(rawElText.slice(0, 220))) continue;
              let t = rawElText;
              if (t.startsWith(promptNorm)) t = t.slice(promptNorm.length).trim();
              t = cleanChrome(t);
              if (!t || isSameAsPrompt(t) || isOldBaselineText(t)) continue;
              candidateText = t;
              break;
            }
          }

          if (!candidateText) {
            let sliceStart = -1;
            if (hasNewMarker && markerIdx >= 0) sliceStart = markerIdx + endMarker.length;
            else if (hasNewNeedle && needleIdx >= 0) sliceStart = needleIdx + job.promptNeedle.length;
            if (sliceStart >= 0) {
              const after = cleanChrome(fullMain.slice(sliceStart));
              if (after && !isSameAsPrompt(after) && !isOldBaselineText(after)) candidateText = after;
            }
          }

          if (!candidateText) {
            for (let i = poolNet.length - 1; i >= 0; i--) {
              const nt = cleanChrome((poolNet[i].text || '').trim());
              if (nt && !isSameAsPrompt(nt) && !isOldBaselineText(nt)) { candidateText = nt; break; }
            }
            if (!candidateText && netState && netState.esLastAt > (job.netStartAt || 0) && netState.esText) {
              const est = cleanChrome(netState.esText);
              if (est && !isSameAsPrompt(est) && !isOldBaselineText(est)) candidateText = est;
            }
          }
        }

        const cleanupJob = () => {
          if (job && job.observer) { try { job.observer.disconnect(); } catch (_) {} }
          delete window.__museGroupJobs[jobId];
        };

        if (statusBusy) domGenerating = true;
        const isGenerating = domGenerating || netGenerating;

        if (candidateText && candidateText !== job.lastText) {
          job.lastText = candidateText;
          job.lastChangedAt = now;
        }
        if (candidateMarkdown) job.lastMarkdown = candidateMarkdown;

        const stableMs = now - (job.lastChangedAt || job.startedAt);
        const elapsedMs = now - job.startedAt;
        const recentDomMut = Boolean(job.lastDomMutAt && (now - job.lastDomMutAt) < (isAsyncAgent ? 2500 : 1200));
        const effectiveGenerating = isGenerating || recentDomMut;

        if (job.lastText) {
          const trimmedLines = job.lastText.trim().split(/\\r?\\n/).map((l) => l.trim()).filter(Boolean);
          const lastLine = trimmedLines.length ? trimmedLines[trimmedLines.length - 1] : '';
          const looksIncomplete =
            (job.lastText.length < 24 && !/[。！？.!?]$/.test(job.lastText))
            || /(?:[:：\\-—*•]|^(?:#{1,6}\\s+|\\d+[.、]\\s*)[^\\n。！？.!?]{1,28})$/.test(lastLine);
          const neededStableMs = isAsyncAgent
            ? (looksIncomplete ? 9000 : (job.lastText.length < 40 ? 6000 : 4500))
            : (looksIncomplete ? 3600 : (job.lastText.length < 24 ? 1800 : 1400));
          const quietFallbackMs = Math.max(neededStableMs + 1500, isAsyncAgent ? 7500 : 4200);
          const noDomFallbackMs = Math.max(neededStableMs + 2000, isAsyncAgent ? 9000 : 4800);
          const hardStableCapMs = isAsyncAgent ? 30000 : 22000;
          if (
            (!effectiveGenerating && stableMs >= neededStableMs)
            || (!isGenerating && stableMs >= quietFallbackMs)
            || (!domGenerating && !recentDomMut && stableMs >= noDomFallbackMs)
            || stableMs >= hardStableCapMs
          ) {
            cleanupJob();
            return JSON.stringify({ state: 'done', text: job.lastText, markdown: job.lastMarkdown || '', error: '' });
          }
          return JSON.stringify({ state: 'streaming', text: job.lastText, markdown: job.lastMarkdown || '', transient: false, error: '' });
        }

        const okPost = [...relevantNet].reverse().find((e) => e.method === 'POST' && e.status >= 200 && e.status < 300);
        const fatalChatNet = [...relevantNet].reverse().find((e) => e.status === 401 || e.status === 403 || e.status === 429 || (e.method === 'POST' && e.status >= 400));
        if (!isGenerating && fatalChatNet && (now - (fatalChatNet.updatedAt || fatalChatNet.startedAt)) >= 2500) {
          cleanupJob();
          const msg = (fatalChatNet.status === 401 || fatalChatNet.status === 403)
            ? ('Account sign-in has expired (HTTP ' + fatalChatNet.status + '). Please go to that account\\'s page and sign in again.')
            : fatalChatNet.status === 429
              ? 'Site rate limit triggered (HTTP 429). Please retry later.'
              : ('API returned an error (HTTP ' + fatalChatNet.status + (fatalChatNet.errorSnippet ? ': ' + fatalChatNet.errorSnippet : '') + ')');
          return JSON.stringify({ state: 'error', text: '', error: msg });
        }

        const stuckStillSending = Boolean(progressText && (progressText.includes('仍在发送中') || /still\\s+sending/i.test(progressText)) && elapsedMs >= 15000);
        if (stuckStillSending) {
          cleanupJob();
          return JSON.stringify({ state: 'stalled_retry', text: '', error: '' });
        }

        if (isAsyncAgent && !job.lastText && !progressText && sentIntoDom && elapsedMs >= 7000) {
          progressText = okPost ? ('Delivered (HTTP ' + okPost.status + '), waiting for a reply…') : 'Message sent, waiting for a reply…';
        }

        const timedOut = stillUnsent
          ? (elapsedMs >= 20000)
          : isAsyncAgent
            ? (elapsedMs >= 95000)
            : (!isGenerating && elapsedMs >= 65000);
        if (timedOut) {
          cleanupJob();
          const waitedSec = Math.round(elapsedMs / 1000);
          const msg = stillUnsent
            ? 'Message was entered but sending was not triggered automatically. Please go to that account\\'s page and check the input box.'
            : okPost
              ? ('Message delivered (waited ' + waitedSec + 's), but no new reply was received. You can check the account page or click Retry.')
              : (!sentIntoDom && !relevantNet.some((e) => e.method === 'POST'))
                ? 'No send request detected. Please check the account\\'s sign-in or network status and retry.'
                : ('No new reply detected after sending (waited ' + waitedSec + 's). You can check the page or click Retry.');
          return JSON.stringify({ state: 'error', text: '', error: msg });
        }

        return JSON.stringify({ state: 'streaming', text: progressText, transient: Boolean(progressText), error: '' });
      } catch (err) {
        return JSON.stringify({ state: 'error', text: '', error: String(err && (err.message || err)) });
      }
    })();
    """
  }

  /// Desktop build_attach_files_js (Android attach-files.js verbatim):
  /// file input first, then a paste event, then drop. `filesJson` is a
  /// JSON array of {name, mimeType, dataBase64}.
  static func buildAttachFilesJs(filesJson: String) -> String {
    return """
    (() => {
      try {
        const files = \(filesJson);
        if (!Array.isArray(files) || files.length === 0) {
          return JSON.stringify({ ok: true, method: 'none', count: 0 });
        }
        const made = files.map((item) => {
          const binary = atob(item.dataBase64 || '');
          const bytes = new Uint8Array(binary.length);
          for (let i = 0; i < binary.length; i += 1) bytes[i] = binary.charCodeAt(i);
          return new File([bytes], item.name || 'attachment', {
            type: item.mimeType || 'application/octet-stream',
            lastModified: Date.now(),
          });
        });
        const transfer = new DataTransfer();
        for (const file of made) transfer.items.add(file);

        const inputs = Array.from(document.querySelectorAll('input[type="file"]'))
          .filter((input) => !input.disabled);
        for (const input of inputs) {
          try {
            input.files = transfer.files;
            input.dispatchEvent(new Event('input', { bubbles: true }));
            input.dispatchEvent(new Event('change', { bubbles: true }));
            if (input.files && input.files.length === made.length) {
              return JSON.stringify({ ok: true, method: 'file-input', count: made.length });
            }
          } catch (_) {}
        }

        const composers = Array.from(document.querySelectorAll(
          'textarea, [contenteditable="true"], [role="textbox"]'
        )).filter((el) => {
          const r = el.getBoundingClientRect();
          return r.width >= 80 && r.height >= 16 && !el.disabled && !el.readOnly;
        });
        composers.sort((a, b) => b.getBoundingClientRect().bottom - a.getBoundingClientRect().bottom);
        const composer = composers[0];
        if (!composer) {
          return JSON.stringify({ ok: false, error: 'No composer found for attachments' });
        }
        composer.focus();
        let paste;
        try {
          paste = new ClipboardEvent('paste', { bubbles: true, cancelable: true });
          Object.defineProperty(paste, 'clipboardData', { value: transfer });
        } catch (_) {
          paste = new Event('paste', { bubbles: true, cancelable: true });
          Object.defineProperty(paste, 'clipboardData', { value: transfer });
        }
        const pasteHandled = !composer.dispatchEvent(paste);
        if (pasteHandled) {
          return JSON.stringify({ ok: true, method: 'paste', count: made.length });
        }
        let drop;
        try {
          drop = new DragEvent('drop', { bubbles: true, cancelable: true, dataTransfer: transfer });
        } catch (_) {
          drop = new Event('drop', { bubbles: true, cancelable: true });
          Object.defineProperty(drop, 'dataTransfer', { value: transfer });
        }
        const dropHandled = !composer.dispatchEvent(drop);
        return JSON.stringify({
          ok: dropHandled,
          method: dropHandled ? 'drop' : 'none',
          count: made.length,
          error: dropHandled ? '' : 'The Muse composer did not accept the attachments',
        });
      } catch (error) {
        return JSON.stringify({ ok: false, error: String(error && error.message || error) });
      }
    })();
    """
  }

}

/// Desktop `SiteAdapterConfig` (Models.swift:287-303), renamed only.
struct GroupSiteAdapter: Codable, Equatable {
  var id: String
  var name: String
  var hostPatterns: [String]
  var composerSelectors: [String]
  var sendButtonSelectors: [String]
  var stopButtonSelectors: [String]
  var messageListSelectors: [String]
  var assistantMessageSelectors: [String]
  var newChatSelectors: [String]
  var newChatUrl: String?
  var threadUrlPatterns: [String]
  var transientStatusWords: [String]
  var chatApiPatterns: [String]
  var preferEnterSubmit: Bool
  var asyncAgent: Bool
}
