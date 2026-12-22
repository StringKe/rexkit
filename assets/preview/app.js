(() => {
  "use strict";

  const state = {
    tabs: [],
    activeTabId: null,
    themeMode: "system", // "system" | "light" | "dark"
    pinned: false,
    tocVisible: true,
    standalone: Boolean(window.__REXKIT_STANDALONE__),
    mermaidSeq: 0,
    hubTimers: new Map(),
    viewAbort: null,
  };

  const els = {
    tabbar: document.getElementById("tabbar"),
    tabList: document.getElementById("tab-list"),
    toolbarLeft: document.getElementById("toolbar-left"),
    toolbarCenter: document.getElementById("toolbar-center"),
    toolbarRight: document.getElementById("toolbar-right"),
    workspace: document.getElementById("workspace"),
    emptyState: document.getElementById("empty-state"),
    toastHost: document.getElementById("toast-host"),
  };

  // --- IPC Bridge ---
  function postIpc(msg) {
    if (window.ipc && typeof window.ipc.postMessage === "function") {
      try {
        window.ipc.postMessage(JSON.stringify(msg));
        return true;
      } catch (err) {
        console.error("IPC error:", err);
      }
    }
    return false;
  }

  // --- Theme ---
  const systemDarkQuery = window.matchMedia("(prefers-color-scheme: dark)");

  function effectiveTheme() {
    if (state.themeMode === "light" || state.themeMode === "dark") {
      return state.themeMode;
    }
    return systemDarkQuery.matches ? "dark" : "light";
  }

  function applyTheme(rerender = false) {
    const theme = effectiveTheme();
    document.documentElement.setAttribute("data-theme", theme);
    initMermaid(theme);
    if (rerender) {
      renderToolbar();
      const tab = getActiveTab();
      if (tab) {
        if (tab.mode === "mermaid") {
          renderMermaidCanvas(tab);
        } else if (tab.mode === "markdown_file" || tab.mode === "markdown_content") {
          rerenderEmbeddedMermaids(tab);
        }
      }
    }
  }

  function initMermaid(theme) {
    if (!window.mermaid) return;
    window.mermaid.initialize({
      startOnLoad: false,
      theme: theme === "dark" ? "dark" : "default",
      securityLevel: "strict",
      fontFamily: '-apple-system, BlinkMacSystemFont, "SF Pro Text", "PingFang SC", sans-serif',
      flowchart: { useMaxWidth: false, htmlLabels: true },
    });
  }

  function cycleTheme() {
    const cur = effectiveTheme();
    state.themeMode = cur === "dark" ? "light" : "dark";
    try {
      localStorage.setItem("rexkit.themeMode", state.themeMode);
    } catch (_) {}
    applyTheme(true);
  }

  try {
    const saved = localStorage.getItem("rexkit.themeMode");
    if (saved === "light" || saved === "dark" || saved === "system") {
      state.themeMode = saved;
    }
  } catch (_) {}

  systemDarkQuery.addEventListener("change", () => {
    if (state.themeMode === "system") applyTheme(true);
  });
  applyTheme(false);

  // --- Utilities ---
  function showToast(message, kind = "info") {
    const el = document.createElement("div");
    el.className = `toast ${kind === "error" ? "error" : ""}`;
    el.textContent = message;
    els.toastHost.appendChild(el);
    requestAnimationFrame(() => el.classList.add("show"));
    setTimeout(() => {
      el.classList.remove("show");
      setTimeout(() => el.remove(), 220);
    }, 2200);
  }

  async function copyText(text, okMsg = "已复制到剪贴板") {
    try {
      if (navigator.clipboard && navigator.clipboard.writeText) {
        await navigator.clipboard.writeText(text);
        showToast(okMsg);
        return;
      }
    } catch (_) {}
    const ta = document.createElement("textarea");
    ta.value = text;
    ta.style.position = "fixed";
    ta.style.opacity = "0";
    document.body.appendChild(ta);
    ta.select();
    try {
      document.execCommand("copy");
      showToast(okMsg);
    } catch (_) {
      showToast("复制失败", "error");
    }
    ta.remove();
  }

  function escapeHtml(str) {
    return String(str)
      .replace(/&/g, "&amp;")
      .replace(/</g, "&lt;")
      .replace(/>/g, "&gt;")
      .replace(/"/g, "&quot;");
  }

  function slugifyHeading(text) {
    return String(text)
      .trim()
      .toLowerCase()
      .replace(/[^\p{L}\p{N}\s_-]/gu, "")
      .replace(/\s+/g, "-");
  }

  function dirnameOf(filePath) {
    if (!filePath) return "";
    const idx = filePath.lastIndexOf("/");
    return idx > 0 ? filePath.slice(0, idx) : "/";
  }

  function resolveRelativePath(baseDir, rel) {
    if (!rel) return "";
    if (rel.startsWith("/")) return rel;
    const parts = (baseDir ? baseDir.split("/") : []).filter(Boolean);
    const segs = rel.split("/");
    for (const seg of segs) {
      if (!seg || seg === ".") continue;
      if (seg === "..") parts.pop();
      else parts.push(seg);
    }
    return "/" + parts.join("/");
  }

  function nowClock() {
    const d = new Date();
    return d.toTimeString().slice(0, 8);
  }

  function sanitizeFilename(name, ext) {
    const base = String(name || "diagram")
      .replace(/[^\p{L}\p{N}_-]+/gu, "-")
      .replace(/^-+|-+$/g, "")
      .slice(0, 48) || "diagram";
    return base.endsWith(`.${ext}`) ? base : `${base}.${ext}`;
  }

  function getActiveTab() {
    return state.tabs.find((t) => t.id === state.activeTabId) || null;
  }

  // --- Markdown Engine ---
  function createMarkdownIt() {
    if (!window.markdownit) return null;
    const md = window.markdownit({
      html: false,
      linkify: true,
      typographer: true,
      breaks: false,
      highlight(str, lang) {
        if (window.hljs) {
          if (lang && window.hljs.getLanguage(lang)) {
            try {
              return window.hljs.highlight(str, { language: lang, ignoreIllegals: true }).value;
            } catch (_) {}
          }
          try {
            return window.hljs.highlightAuto(str).value;
          } catch (_) {}
        }
        return escapeHtml(str);
      },
    });

    // Task list plugin
    md.core.ruler.after("inline", "rexkit_task_lists", (mdState) => {
      const tokens = mdState.tokens;
      for (let i = 2; i < tokens.length; i++) {
        if (
          tokens[i].type === "inline" &&
          tokens[i - 1].type === "paragraph_open" &&
          tokens[i - 2].type === "list_item_open"
        ) {
          const m = tokens[i].content.match(/^\[([ xX])\]\s+/);
          if (m) {
            const checked = m[1].toLowerCase() === "x";
            tokens[i - 2].attrJoin("class", "task-list-item");
            const firstChild = tokens[i].children && tokens[i].children[0];
            if (firstChild && firstChild.type === "text") {
              firstChild.content = firstChild.content.slice(m[0].length);
            }
            const cb = new mdState.Token("html_inline", "", 0);
            cb.content = `<input type="checkbox" disabled${checked ? " checked" : ""} />`;
            tokens[i].children.unshift(cb);
          }
        }
      }
    });

    return md;
  }

  const mdEngine = createMarkdownIt();

  function renderMathInMarkdown(src) {
    if (!window.katex) return { text: src, placeholders: [] };
    const placeholders = [];
    const codeTokens = [];

    // Protect fenced code blocks and inline code first
    let protectedText = src.replace(/```[\s\S]*?```|~~~[\s\S]*?~~~|`[^`\n]+`/g, (match) => {
      const idx = codeTokens.length;
      codeTokens.push(match);
      return `\u0000CODE${idx}\u0000`;
    });

    // Block math $$...$$
    protectedText = protectedText.replace(/\$\$([\s\S]+?)\$\$/g, (_, expr) => {
      const idx = placeholders.length;
      try {
        const html = window.katex.renderToString(expr.trim(), {
          displayMode: true,
          output: "mathml",
          throwOnError: false,
        });
        placeholders.push(`<div class="math-block">${html}</div>`);
      } catch (e) {
        placeholders.push(`<div class="math-block"><span class="math-error">${escapeHtml(expr.trim())}</span></div>`);
      }
      return `\n\nREXKITMATHBLOCK${idx}END\n\n`;
    });

    // Inline math $...$
    protectedText = protectedText.replace(/(^|[^\\$])\$([^\s$][^$\n]*?[^\s$\\]|[^\s$\\])\$/g, (full, prefix, expr) => {
      const idx = placeholders.length;
      try {
        const html = window.katex.renderToString(expr.trim(), {
          displayMode: false,
          output: "mathml",
          throwOnError: false,
        });
        placeholders.push(`<span class="math-inline">${html}</span>`);
      } catch (e) {
        placeholders.push(`<span class="math-error">${escapeHtml(expr.trim())}</span>`);
      }
      return `${prefix}REXKITMATHINLINE${idx}END`;
    });

    // Restore code tokens
    const restored = protectedText.replace(/\u0000CODE(\d+)\u0000/g, (_, idx) => codeTokens[Number(idx)]);
    return { text: restored, placeholders };
  }

  function restoreMathPlaceholders(html, placeholders) {
    if (!placeholders.length) return html;
    let out = html.replace(/<p>REXKITMATHBLOCK(\d+)END<\/p>/g, (_, idx) => placeholders[Number(idx)] || "");
    out = out.replace(/REXKITMATHBLOCK(\d+)END/g, (_, idx) => placeholders[Number(idx)] || "");
    out = out.replace(/REXKITMATHINLINE(\d+)END/g, (_, idx) => placeholders[Number(idx)] || "");
    return out;
  }

  // --- Tabs Management ---
  function upsertTab(payload) {
    const existing = state.tabs.find((t) => t.id === payload.id);
    if (existing) {
      Object.assign(existing, payload);
      state.activeTabId = existing.id;
      renderAll();
      if (existing.anchor) {
        setTimeout(() => scrollToAnchor(existing, existing.anchor), 60);
      }
      return;
    }

    const tab = {
      id: payload.id,
      mode: payload.mode, // "markdown_file" | "markdown_content" | "mermaid" | "hub_dashboard"
      title: payload.title || "Preview",
      path: payload.path || null,
      anchor: payload.anchor || null,
      watch: Boolean(payload.watch),
      content: payload.content || "",
      updatedAt: nowClock(),
      // Mermaid state
      scale: 1,
      tx: 0,
      ty: 0,
      showSource: false,
      lastSvg: "",
      lastError: null,
      // Hub state
      hubSnapshot: payload.snapshot || null,
      hubError: null,
      hubFilter: "all",
      hubQuery: "",
      // Scroll state
      scrollTop: 0,
    };

    state.tabs.push(tab);
    state.activeTabId = tab.id;
    renderAll();

    if (tab.mode === "hub_dashboard") {
      requestHubRefresh(tab.id);
      ensureHubAutoRefresh(tab.id);
    } else if (tab.anchor) {
      setTimeout(() => scrollToAnchor(tab, tab.anchor), 80);
    }
  }

  function closeTab(tabId) {
    const idx = state.tabs.findIndex((t) => t.id === tabId);
    if (idx === -1) return;
    const [removed] = state.tabs.splice(idx, 1);
    clearHubAutoRefresh(tabId);
    postIpc({ type: "tab_closed", tab_id: removed.id, path: removed.path });

    if (state.activeTabId === tabId) {
      const next = state.tabs[idx] || state.tabs[idx - 1] || null;
      state.activeTabId = next ? next.id : null;
    }
    renderAll();
  }

  function activateTab(tabId) {
    const prev = getActiveTab();
    if (prev && (prev.mode === "markdown_file" || prev.mode === "markdown_content")) {
      const scroller = els.workspace.querySelector(".md-scroller");
      if (scroller) prev.scrollTop = scroller.scrollTop;
    }
    state.activeTabId = tabId;
    renderAll();
  }

  function ensureHubAutoRefresh(tabId) {
    clearHubAutoRefresh(tabId);
    if (state.standalone) return;
    const timer = setInterval(() => {
      if (state.activeTabId === tabId && !document.hidden) {
        requestHubRefresh(tabId);
      }
    }, 15000);
    state.hubTimers.set(tabId, timer);
  }

  function clearHubAutoRefresh(tabId) {
    const t = state.hubTimers.get(tabId);
    if (t) {
      clearInterval(t);
      state.hubTimers.delete(tabId);
    }
  }

  function requestHubRefresh(tabId) {
    postIpc({ type: "hub_refresh", tab_id: tabId });
  }

  // --- Rendering Shell ---
  function renderAll() {
    renderTabbar();
    renderToolbar();
    renderWorkspace();
    const active = getActiveTab();
    const title = active ? `${active.title} — RexKit Preview` : "RexKit Preview";
    document.title = title;
    postIpc({ type: "set_title", title });
  }

  function renderTabbar() {
    if (state.standalone && state.tabs.length <= 1) {
      els.tabbar.classList.add("hidden");
      return;
    }
    els.tabbar.classList.remove("hidden");
    els.tabList.innerHTML = "";
    for (const tab of state.tabs) {
      const item = document.createElement("div");
      item.className = `tab-item${tab.id === state.activeTabId ? " active" : ""}`;
      item.setAttribute("role", "tab");
      item.setAttribute("aria-selected", String(tab.id === state.activeTabId));
      item.title = tab.path || tab.title;

      const badge = document.createElement("span");
      if (tab.mode === "mermaid") {
        badge.className = "tab-badge mermaid";
        badge.textContent = "◇";
      } else if (tab.mode === "hub_dashboard") {
        badge.className = "tab-badge hub";
        badge.textContent = "◎";
      } else {
        badge.className = "tab-badge md";
        badge.textContent = "M";
      }
      item.appendChild(badge);

      const label = document.createElement("span");
      label.className = "tab-title";
      label.textContent = tab.title;
      item.appendChild(label);

      if (tab.watch && tab.mode === "markdown_file") {
        const dot = document.createElement("span");
        dot.className = "tab-watch-dot";
        dot.title = "文件热重载已开启";
        item.appendChild(dot);
      }

      if (!state.standalone) {
        const closeBtn = document.createElement("button");
        closeBtn.className = "tab-close";
        closeBtn.textContent = "×";
        closeBtn.title = "关闭标签 (⌘W)";
        closeBtn.addEventListener("click", (e) => {
          e.stopPropagation();
          closeTab(tab.id);
        });
        item.appendChild(closeBtn);
      }

      item.addEventListener("click", () => activateTab(tab.id));
      item.addEventListener("auxclick", (e) => {
        if (e.button === 1 && !state.standalone) closeTab(tab.id);
      });
      els.tabList.appendChild(item);
    }
  }

  function makeBtn(label, onClick, opts = {}) {
    const btn = document.createElement("button");
    btn.className = `tb-btn${opts.active ? " active" : ""}${opts.iconOnly ? " icon-only" : ""}`;
    btn.textContent = label;
    if (opts.title) btn.title = opts.title;
    btn.addEventListener("click", onClick);
    return btn;
  }

  function renderToolbar() {
    els.toolbarLeft.innerHTML = "";
    els.toolbarCenter.innerHTML = "";
    els.toolbarRight.innerHTML = "";

    const tab = getActiveTab();
    if (!tab) return;

    if (tab.mode === "markdown_file" || tab.mode === "markdown_content") {
      els.toolbarLeft.appendChild(
        makeBtn("大纲", () => {
          state.tocVisible = !state.tocVisible;
          const toc = els.workspace.querySelector(".md-toc");
          if (toc) toc.classList.toggle("collapsed", !state.tocVisible);
          renderToolbar();
        }, { active: state.tocVisible, title: "切换大纲 (⌘\\)" })
      );

      if (tab.path) {
        const meta = document.createElement("span");
        meta.className = "tb-meta";
        meta.textContent = tab.path;
        meta.title = tab.path;
        els.toolbarCenter.appendChild(meta);
      }

      if (tab.watch && tab.updatedAt) {
        const pill = document.createElement("span");
        pill.className = "tb-status-pill";
        pill.id = "watch-status-pill";
        pill.textContent = `已同步 ${tab.updatedAt}`;
        els.toolbarCenter.appendChild(pill);
      }

      if (tab.path && !state.standalone) {
        els.toolbarRight.appendChild(
          makeBtn("在编辑器打开", () => postIpc({ type: "open_in_editor", path: tab.path }))
        );
        els.toolbarRight.appendChild(
          makeBtn("在 Finder 显示", () => postIpc({ type: "reveal_in_finder", path: tab.path }))
        );
      }
    } else if (tab.mode === "mermaid") {
      els.toolbarLeft.appendChild(makeBtn("−", () => zoomMermaidBy(tab, 1 / 1.2), { iconOnly: true, title: "缩小 (⌘-)" }));
      const pctBtn = makeBtn(`${Math.round(tab.scale * 100)}%`, () => resetMermaidZoom(tab), { title: "重置为 100% (⌘1)" });
      pctBtn.id = "mermaid-zoom-readout";
      els.toolbarLeft.appendChild(pctBtn);
      els.toolbarLeft.appendChild(makeBtn("+", () => zoomMermaidBy(tab, 1.2), { iconOnly: true, title: "放大 (⌘+)" }));
      els.toolbarLeft.appendChild(makeBtn("适应屏幕", () => fitMermaidToStage(tab), { title: "适应屏幕 (⌘0)" }));
      els.toolbarLeft.appendChild(
        makeBtn("源码", () => {
          tab.showSource = !tab.showSource;
          const pane = els.workspace.querySelector(".mermaid-source-pane");
          if (pane) pane.classList.toggle("hidden", !tab.showSource);
          renderToolbar();
        }, { active: tab.showSource, title: "切换源码面板" })
      );

      els.toolbarRight.appendChild(makeBtn("复制源码", () => copyText(tab.content, "已复制 Mermaid 源码")));
      els.toolbarRight.appendChild(makeBtn("导出 SVG", () => exportMermaidSvg(tab)));
      els.toolbarRight.appendChild(makeBtn("导出 PNG", () => exportMermaidPng(tab)));
    } else if (tab.mode === "hub_dashboard") {
      els.toolbarLeft.appendChild(
        makeBtn("刷新", () => {
          requestHubRefresh(tab.id);
          showToast("正在刷新对话态势...");
        }, { title: "手动刷新 (⌘R)" })
      );
      const pill = document.createElement("span");
      pill.className = "tb-status-pill";
      pill.textContent = tab.updatedAt ? `更新于 ${tab.updatedAt} · 每 15s 自动刷新` : "加载中...";
      els.toolbarCenter.appendChild(pill);
    }

    const div = document.createElement("div");
    div.className = "tb-divider";
    els.toolbarRight.appendChild(div);

    els.toolbarRight.appendChild(
      makeBtn(effectiveTheme() === "dark" ? "浅色" : "深色", cycleTheme, { title: "切换亮暗主题" })
    );

    if (!state.standalone) {
      els.toolbarRight.appendChild(
        makeBtn(state.pinned ? "已置顶" : "置顶", () => {
          state.pinned = !state.pinned;
          postIpc({ type: "set_pin", pin: state.pinned });
          renderToolbar();
        }, { active: state.pinned, title: "窗口置顶 (Always on Top)" })
      );
    }
  }

  function renderWorkspace() {
    if (state.viewAbort) {
      state.viewAbort.abort();
      state.viewAbort = null;
    }
    const tab = getActiveTab();
    if (!tab) {
      els.workspace.innerHTML = "";
      els.workspace.appendChild(els.emptyState);
      return;
    }

    if (tab.mode === "markdown_file" || tab.mode === "markdown_content") {
      renderMarkdownView(tab);
    } else if (tab.mode === "mermaid") {
      renderMermaidView(tab);
    } else if (tab.mode === "hub_dashboard") {
      renderHubView(tab);
    }
  }

  // --- Markdown View ---
  function renderMarkdownView(tab, preserveScroll = false) {
    let savedScroll = tab.scrollTop || 0;
    const prevScroller = els.workspace.querySelector(".md-scroller");
    if (preserveScroll && prevScroller) {
      savedScroll = prevScroller.scrollTop;
    }

    els.workspace.innerHTML = "";
    const layout = document.createElement("div");
    layout.className = "md-layout";

    const tocAside = document.createElement("aside");
    tocAside.className = `md-toc${state.tocVisible ? "" : " collapsed"}`;

    const scroller = document.createElement("div");
    scroller.className = "md-scroller";

    const article = document.createElement("article");
    article.className = "md-article";

    // Math preprocessing + markdown-it render
    const { text: mathPrepared, placeholders } = renderMathInMarkdown(tab.content || "");
    const rawHtml = mdEngine ? mdEngine.render(mathPrepared) : `<pre>${escapeHtml(tab.content || "")}</pre>`;
    article.innerHTML = restoreMathPlaceholders(rawHtml, placeholders);

    // Post-process headings for TOC & stable anchor IDs
    const slugCounts = new Map();
    const tocItems = [];
    article.querySelectorAll("h1, h2, h3, h4, h5, h6").forEach((h) => {
      const level = Number(h.tagName.slice(1));
      const text = h.textContent.trim();
      let slug = slugifyHeading(text) || `heading-${tocItems.length + 1}`;
      const count = slugCounts.get(slug) || 0;
      slugCounts.set(slug, count + 1);
      if (count > 0) slug = `${slug}-${count}`;
      h.id = slug;
      h.dataset.rawHeading = text;
      tocItems.push({ id: slug, level, text });
    });

    // Render TOC
    const tocTitle = document.createElement("div");
    tocTitle.className = "md-toc-title";
    tocTitle.textContent = "目录大纲";
    tocAside.appendChild(tocTitle);

    if (tocItems.length === 0) {
      const empty = document.createElement("div");
      empty.className = "md-toc-empty";
      empty.textContent = "当前文档无标题";
      tocAside.appendChild(empty);
    } else {
      const ul = document.createElement("ul");
      ul.className = "md-toc-list";
      for (const item of tocItems) {
        const li = document.createElement("li");
        li.className = `md-toc-item lvl-${item.level}`;
        const a = document.createElement("a");
        a.href = `#${item.id}`;
        a.textContent = item.text;
        a.title = item.text;
        a.addEventListener("click", (e) => {
          e.preventDefault();
          scrollToAnchor(tab, item.id);
        });
        li.appendChild(a);
        ul.appendChild(li);
      }
      tocAside.appendChild(ul);
    }

    // Wrap tables for clean horizontal scroll
    article.querySelectorAll("table").forEach((tbl) => {
      const wrap = document.createElement("div");
      wrap.className = "table-wrap";
      tbl.parentNode.insertBefore(wrap, tbl);
      wrap.appendChild(tbl);
    });

    // Rewrite relative image paths for local files
    const baseDir = tab.path ? dirnameOf(tab.path) : "";
    if (baseDir && !state.standalone) {
      article.querySelectorAll("img").forEach((img) => {
        const src = img.getAttribute("src") || "";
        if (!src || /^(https?:|data:|rexkit:)/i.test(src)) return;
        const abs = resolveRelativePath(baseDir, decodeURIComponent(src));
        img.src = `/local-file?path=${encodeURIComponent(abs)}`;
      });
    }

    // Enhance code blocks & convert mermaid fenced blocks
    const mermaidNodes = [];
    article.querySelectorAll("pre > code").forEach((codeEl) => {
      const pre = codeEl.parentElement;
      const cls = codeEl.className || "";
      const langMatch = cls.match(/language-([^\s]+)/);
      const lang = langMatch ? langMatch[1].toLowerCase() : "";
      const rawCode = codeEl.textContent || "";

      if (lang === "mermaid") {
        const container = document.createElement("div");
        container.className = "md-mermaid-block";
        container.dataset.mermaidCode = rawCode;

        const bar = document.createElement("div");
        bar.className = "md-mermaid-bar";
        bar.innerHTML = `<span>Mermaid 图表</span>`;

        const acts = document.createElement("div");
        acts.className = "md-mermaid-actions";

        const expandBtn = document.createElement("button");
        expandBtn.className = "code-copy-btn";
        expandBtn.textContent = "独立大图";
        expandBtn.addEventListener("click", () => {
          if (!state.standalone) {
            postIpc({ type: "open_mermaid_tab", code: rawCode, title: `${tab.title} · Mermaid` });
          } else {
            upsertTab({ id: `mermaid-${Date.now()}`, mode: "mermaid", title: `${tab.title} · Mermaid`, content: rawCode });
          }
        });
        acts.appendChild(expandBtn);

        const copyBtn = document.createElement("button");
        copyBtn.className = "code-copy-btn";
        copyBtn.textContent = "复制源码";
        copyBtn.addEventListener("click", () => copyText(rawCode, "已复制 Mermaid 源码"));
        acts.appendChild(copyBtn);

        const svgBtn = document.createElement("button");
        svgBtn.className = "code-copy-btn";
        svgBtn.textContent = "导出 SVG";
        svgBtn.addEventListener("click", () => {
          const svg = container.querySelector(".md-mermaid-body svg");
          if (svg) exportSvgElement(svg, `${tab.title}-diagram`);
        });
        acts.appendChild(svgBtn);

        bar.appendChild(acts);
        container.appendChild(bar);

        const body = document.createElement("div");
        body.className = "md-mermaid-body";
        body.textContent = "正在渲染 Mermaid...";
        container.appendChild(body);

        pre.replaceWith(container);
        mermaidNodes.push({ container, body, code: rawCode });
        return;
      }

      const wrap = document.createElement("div");
      wrap.className = "code-block-wrap";
      const header = document.createElement("div");
      header.className = "code-block-header";
      const langSpan = document.createElement("span");
      langSpan.textContent = lang || "code";
      const copyBtn = document.createElement("button");
      copyBtn.className = "code-copy-btn";
      copyBtn.textContent = "复制";
      copyBtn.addEventListener("click", () => copyText(rawCode, "已复制代码"));
      header.appendChild(langSpan);
      header.appendChild(copyBtn);

      pre.parentNode.insertBefore(wrap, pre);
      wrap.appendChild(header);
      wrap.appendChild(pre);
    });

    // Intercept links
    article.addEventListener("click", (e) => {
      const a = e.target.closest("a");
      if (!a) return;
      const href = a.getAttribute("href");
      if (!href) return;
      e.preventDefault();

      if (href.startsWith("#")) {
        scrollToAnchor(tab, decodeURIComponent(href.slice(1)));
        return;
      }

      if (state.standalone && /^https?:/i.test(href)) {
        window.open(href, "_blank", "noopener");
        return;
      }

      postIpc({
        type: "open_link",
        href,
        base_dir: baseDir || null,
        alt: e.altKey,
      });
    });

    scroller.appendChild(article);
    layout.appendChild(tocAside);
    layout.appendChild(scroller);
    els.workspace.appendChild(layout);

    // Sync active TOC item on scroll
    scroller.addEventListener("scroll", () => {
      tab.scrollTop = scroller.scrollTop;
      updateActiveTocItem(scroller, tocAside);
    }, { passive: true });

    // Render embedded Mermaid blocks asynchronously
    renderEmbeddedMermaidList(mermaidNodes).then(() => {
      if (savedScroll > 0) {
        scroller.scrollTop = savedScroll;
      }
      if (tab.anchor && !preserveScroll) {
        scrollToAnchor(tab, tab.anchor);
      }
      updateActiveTocItem(scroller, tocAside);
    });

    if (savedScroll > 0) {
      scroller.scrollTop = savedScroll;
    }
  }

  async function renderEmbeddedMermaidList(nodes) {
    if (!window.mermaid || !nodes.length) return;
    for (const item of nodes) {
      await renderSingleMermaidInto(item.body, item.code);
    }
  }

  async function rerenderEmbeddedMermaids(tab) {
    const blocks = els.workspace.querySelectorAll(".md-mermaid-block");
    for (const block of blocks) {
      const code = block.dataset.mermaidCode || "";
      const body = block.querySelector(".md-mermaid-body");
      if (body && code) {
        await renderSingleMermaidInto(body, code);
      }
    }
  }

  async function renderSingleMermaidInto(targetEl, code) {
    if (!window.mermaid) {
      targetEl.innerHTML = `<pre class="mermaid-error-msg">Mermaid 引擎未加载</pre>`;
      return { ok: false, error: "Mermaid 引擎未加载" };
    }
    const id = `rexkit-mmd-${++state.mermaidSeq}`;
    try {
      const { svg } = await window.mermaid.render(id, code);
      targetEl.innerHTML = svg;
      return { ok: true, svg };
    } catch (err) {
      // Clean up temporary mermaid error container if left in body
      const orphan = document.getElementById(`d${id}`);
      if (orphan) orphan.remove();
      const msg = (err && (err.str || err.message)) ? String(err.str || err.message) : String(err);
      targetEl.innerHTML = `<div style="width:100%"><div class="mermaid-error-title">Mermaid 语法错误</div><pre class="mermaid-error-msg">${escapeHtml(msg)}</pre></div>`;
      return { ok: false, error: msg };
    }
  }

  function updateActiveTocItem(scroller, tocAside) {
    const headings = Array.from(scroller.querySelectorAll("h1, h2, h3, h4, h5, h6"));
    if (!headings.length) return;
    const top = scroller.scrollTop + 40;
    let current = headings[0].id;
    for (const h of headings) {
      if (h.offsetTop <= top) current = h.id;
      else break;
    }
    tocAside.querySelectorAll(".md-toc-item a").forEach((a) => {
      a.classList.toggle("active", a.getAttribute("href") === `#${current}`);
    });
  }

  function scrollToAnchor(tab, anchor) {
    if (!anchor) return;
    const clean = anchor.replace(/^#/, "");
    const scroller = els.workspace.querySelector(".md-scroller");
    if (!scroller) return;

    let target = document.getElementById(clean) || document.getElementById(slugifyHeading(clean));
    if (!target) {
      const headings = scroller.querySelectorAll("h1, h2, h3, h4, h5, h6");
      for (const h of headings) {
        if ((h.dataset.rawHeading || "").trim().toLowerCase() === clean.trim().toLowerCase()) {
          target = h;
          break;
        }
      }
    }
    if (target) {
      target.scrollIntoView({ behavior: "smooth", block: "start" });
      target.classList.remove("anchor-flash");
      void target.offsetWidth;
      target.classList.add("anchor-flash");
    }
  }

  // --- Mermaid Standalone View ---
  function renderMermaidView(tab) {
    els.workspace.innerHTML = "";
    const layout = document.createElement("div");
    layout.className = "mermaid-layout";

    const stage = document.createElement("div");
    stage.className = "mermaid-stage";

    const viewport = document.createElement("div");
    viewport.className = "mermaid-viewport";
    stage.appendChild(viewport);

    const errHost = document.createElement("div");
    stage.appendChild(errHost);

    // Pan & Zoom interactions (cleaned up automatically on view switch)
    const ac = new AbortController();
    state.viewAbort = ac;
    let dragging = false;
    let startX = 0;
    let startY = 0;
    let startTx = 0;
    let startTy = 0;

    stage.addEventListener("mousedown", (e) => {
      if (e.button !== 0) return;
      dragging = true;
      stage.classList.add("dragging");
      startX = e.clientX;
      startY = e.clientY;
      startTx = tab.tx;
      startTy = tab.ty;
    });

    window.addEventListener("mousemove", (e) => {
      if (!dragging) return;
      tab.tx = startTx + (e.clientX - startX);
      tab.ty = startTy + (e.clientY - startY);
      applyMermaidTransform(tab);
    }, { signal: ac.signal });

    window.addEventListener("mouseup", () => {
      if (!dragging) return;
      dragging = false;
      stage.classList.remove("dragging");
    }, { signal: ac.signal });

    stage.addEventListener("wheel", (e) => {
      e.preventDefault();
      const rect = stage.getBoundingClientRect();
      const cx = e.clientX - rect.left;
      const cy = e.clientY - rect.top;
      const factor = e.deltaY < 0 ? 1.12 : 1 / 1.12;
      zoomMermaidAt(tab, factor, cx, cy);
    }, { passive: false });

    // Source Drawer
    const sourcePane = document.createElement("div");
    sourcePane.className = `mermaid-source-pane${tab.showSource ? "" : " hidden"}`;

    const head = document.createElement("div");
    head.className = "mermaid-source-head";
    head.innerHTML = `<span>Mermaid 源码（支持实时编辑）</span>`;
    sourcePane.appendChild(head);

    const wrap = document.createElement("div");
    wrap.className = "mermaid-source-editor-wrap";

    const lineNums = document.createElement("div");
    lineNums.className = "mermaid-line-nums";

    const textarea = document.createElement("textarea");
    textarea.className = "mermaid-textarea";
    textarea.spellcheck = false;
    textarea.value = tab.content || "";

    let editTimer = null;
    textarea.addEventListener("input", () => {
      tab.content = textarea.value;
      updateMermaidLineNumbers(lineNums, tab.content, null);
      clearTimeout(editTimer);
      editTimer = setTimeout(() => renderMermaidCanvas(tab, false), 220);
    });

    wrap.appendChild(lineNums);
    wrap.appendChild(textarea);
    sourcePane.appendChild(wrap);

    layout.appendChild(stage);
    layout.appendChild(sourcePane);
    els.workspace.appendChild(layout);

    updateMermaidLineNumbers(lineNums, tab.content, null);
    renderMermaidCanvas(tab, true);
  }

  function extractMermaidErrorLine(msg) {
    if (!msg) return null;
    const m = String(msg).match(/line\s+(\d+)/i);
    return m ? Number(m[1]) : null;
  }

  function updateMermaidLineNumbers(el, code, errorLine) {
    const count = Math.max(1, String(code || "").split("\n").length);
    el.innerHTML = "";
    for (let i = 1; i <= count; i++) {
      const span = document.createElement("span");
      span.className = `mermaid-line-num${errorLine === i ? " error-line" : ""}`;
      span.textContent = String(i);
      el.appendChild(span);
    }
  }

  async function renderMermaidCanvas(tab, autoFit = false) {
    const stage = els.workspace.querySelector(".mermaid-stage");
    const viewport = els.workspace.querySelector(".mermaid-viewport");
    const lineNums = els.workspace.querySelector(".mermaid-line-nums");
    if (!stage || !viewport) return;

    const prevBanner = stage.querySelector(".mermaid-error-banner");
    if (prevBanner) prevBanner.remove();

    const id = `rexkit-solo-mmd-${++state.mermaidSeq}`;
    try {
      const { svg } = await window.mermaid.render(id, tab.content || "");
      tab.lastSvg = svg;
      tab.lastError = null;
      viewport.innerHTML = svg;
      if (lineNums) updateMermaidLineNumbers(lineNums, tab.content, null);
      if (autoFit) {
        requestAnimationFrame(() => fitMermaidToStage(tab));
      } else {
        applyMermaidTransform(tab);
      }
    } catch (err) {
      const orphan = document.getElementById(`d${id}`);
      if (orphan) orphan.remove();
      const msg = (err && (err.str || err.message)) ? String(err.str || err.message) : String(err);
      const errLine = extractMermaidErrorLine(msg);
      tab.lastError = msg;
      if (lineNums) updateMermaidLineNumbers(lineNums, tab.content, errLine);

      const banner = document.createElement("div");
      banner.className = "mermaid-error-banner";
      banner.innerHTML = `<div class="mermaid-error-title">Mermaid 渲染失败${errLine ? `（第 ${errLine} 行）` : ""}</div><pre class="mermaid-error-msg">${escapeHtml(msg)}</pre>`;
      stage.appendChild(banner);
    }
  }

  function applyMermaidTransform(tab) {
    const viewport = els.workspace.querySelector(".mermaid-viewport");
    if (viewport) {
      viewport.style.transform = `translate(${tab.tx}px, ${tab.ty}px) scale(${tab.scale})`;
    }
    const readout = document.getElementById("mermaid-zoom-readout");
    if (readout) readout.textContent = `${Math.round(tab.scale * 100)}%`;
  }

  function zoomMermaidAt(tab, factor, cx, cy) {
    const next = Math.min(8, Math.max(0.15, tab.scale * factor));
    const ratio = next / tab.scale;
    tab.tx = cx - (cx - tab.tx) * ratio;
    tab.ty = cy - (cy - tab.ty) * ratio;
    tab.scale = next;
    applyMermaidTransform(tab);
  }

  function zoomMermaidBy(tab, factor) {
    const stage = els.workspace.querySelector(".mermaid-stage");
    if (!stage) return;
    zoomMermaidAt(tab, factor, stage.clientWidth / 2, stage.clientHeight / 2);
  }

  function getSvgIntrinsicSize(svg) {
    const vb = svg.viewBox && svg.viewBox.baseVal;
    if (vb && vb.width > 0 && vb.height > 0) {
      return { w: vb.width, h: vb.height };
    }
    const rect = svg.getBoundingClientRect();
    return { w: Math.max(rect.width, 200), h: Math.max(rect.height, 120) };
  }

  function fitMermaidToStage(tab) {
    const stage = els.workspace.querySelector(".mermaid-stage");
    const svg = els.workspace.querySelector(".mermaid-viewport svg");
    if (!stage || !svg) return;
    const { w, h } = getSvgIntrinsicSize(svg);
    const pad = 48;
    const availW = Math.max(stage.clientWidth - pad * 2, 100);
    const availH = Math.max(stage.clientHeight - pad * 2, 100);
    const scale = Math.min(2, Math.max(0.2, Math.min(availW / w, availH / h)));
    tab.scale = scale;
    tab.tx = (stage.clientWidth - w * scale) / 2;
    tab.ty = (stage.clientHeight - h * scale) / 2;
    applyMermaidTransform(tab);
  }

  function resetMermaidZoom(tab) {
    const stage = els.workspace.querySelector(".mermaid-stage");
    const svg = els.workspace.querySelector(".mermaid-viewport svg");
    if (!stage || !svg) return;
    const { w, h } = getSvgIntrinsicSize(svg);
    tab.scale = 1;
    tab.tx = (stage.clientWidth - w) / 2;
    tab.ty = (stage.clientHeight - h) / 2;
    applyMermaidTransform(tab);
  }

  function prepareStandaloneSvgString(svgEl) {
    const clone = svgEl.cloneNode(true);
    if (!clone.getAttribute("xmlns")) {
      clone.setAttribute("xmlns", "http://www.w3.org/2000/svg");
    }
    const { w, h } = getSvgIntrinsicSize(svgEl);
    if (!clone.getAttribute("width")) clone.setAttribute("width", String(Math.ceil(w)));
    if (!clone.getAttribute("height")) clone.setAttribute("height", String(Math.ceil(h)));
    const bg = effectiveTheme() === "dark" ? "#161618" : "#ffffff";
    clone.style.backgroundColor = bg;
    return new XMLSerializer().serializeToString(clone);
  }

  function exportSvgElement(svgEl, baseName) {
    const svgText = prepareStandaloneSvgString(svgEl);
    const filename = sanitizeFilename(baseName, "svg");
    if (state.standalone) {
      triggerBrowserDownload(filename, new Blob([svgText], { type: "image/svg+xml;charset=utf-8" }));
      return;
    }
    postIpc({ type: "export_file", filename, content_type: "svg", data: svgText });
  }

  function exportMermaidSvg(tab) {
    const svg = els.workspace.querySelector(".mermaid-viewport svg");
    if (!svg) {
      showToast("当前没有可导出的图表", "error");
      return;
    }
    exportSvgElement(svg, tab.title);
  }

  async function exportMermaidPng(tab) {
    if (!window.mermaid || !tab.content) {
      showToast("当前没有可导出的图表", "error");
      return;
    }
    try {
      // Re-render with htmlLabels: false so WKWebView canvas is never tainted by foreignObject
      const theme = effectiveTheme();
      window.mermaid.initialize({
        startOnLoad: false,
        theme: theme === "dark" ? "dark" : "default",
        securityLevel: "strict",
        htmlLabels: false,
        flowchart: { useMaxWidth: false, htmlLabels: false },
      });
      const id = `rexkit-png-mmd-${++state.mermaidSeq}`;
      const { svg } = await window.mermaid.render(id, tab.content);
      initMermaid(theme);

      const parser = new DOMParser();
      const doc = parser.parseFromString(svg, "image/svg+xml");
      const svgEl = doc.documentElement;
      if (!svgEl.getAttribute("xmlns")) {
        svgEl.setAttribute("xmlns", "http://www.w3.org/2000/svg");
      }
      const vbAttr = svgEl.getAttribute("viewBox");
      let w = 800;
      let h = 600;
      if (vbAttr) {
        const parts = vbAttr.trim().split(/[\s,]+/).map(Number);
        if (parts.length === 4 && parts[2] > 0 && parts[3] > 0) {
          w = Math.ceil(parts[2]);
          h = Math.ceil(parts[3]);
        }
      }
      svgEl.setAttribute("width", String(w));
      svgEl.setAttribute("height", String(h));
      const serialized = new XMLSerializer().serializeToString(svgEl);
      const dataUrl = "data:image/svg+xml;charset=utf-8," + encodeURIComponent(serialized);

      const img = new Image();
      await new Promise((resolve, reject) => {
        img.onload = resolve;
        img.onerror = reject;
        img.src = dataUrl;
      });

      const scale = 2;
      const pad = 24;
      const canvas = document.createElement("canvas");
      canvas.width = (w + pad * 2) * scale;
      canvas.height = (h + pad * 2) * scale;
      const ctx = canvas.getContext("2d");
      ctx.fillStyle = theme === "dark" ? "#161618" : "#ffffff";
      ctx.fillRect(0, 0, canvas.width, canvas.height);
      ctx.scale(scale, scale);
      ctx.drawImage(img, pad, pad, w, h);

      const pngDataUrl = canvas.toDataURL("image/png");
      const filename = sanitizeFilename(tab.title, "png");
      if (state.standalone) {
        const a = document.createElement("a");
        a.href = pngDataUrl;
        a.download = filename;
        a.click();
        return;
      }
      postIpc({ type: "export_file", filename, content_type: "png", data: pngDataUrl });
    } catch (err) {
      initMermaid(effectiveTheme());
      showToast(`导出 PNG 失败: ${err && err.message ? err.message : err}`, "error");
    }
  }

  function triggerBrowserDownload(filename, blob) {
    const url = URL.createObjectURL(blob);
    const a = document.createElement("a");
    a.href = url;
    a.download = filename;
    document.body.appendChild(a);
    a.click();
    a.remove();
    setTimeout(() => URL.revokeObjectURL(url), 1000);
  }

  // --- Hub Dashboard View ---
  function normalizeHubItems(snapshot) {
    if (!snapshot) return [];
    const list =
      snapshot.conversations ||
      snapshot.items ||
      snapshot.blocks ||
      snapshot.sessions ||
      (Array.isArray(snapshot) ? snapshot : []);
    return list.map((raw) => {
      const stateVal = String(raw.state || raw.status || "idle").toLowerCase();
      const engine = String(raw.engine || raw.app || raw.program || "shell").toLowerCase();
      const title =
        raw.label ||
        raw.block_label ||
        raw.window_label ||
        raw.title ||
        raw.block_id ||
        "未命名对话";
      const session = raw.session_label || raw.session_id || "";
      const windowLabel = raw.window_label || "";
      const branch = raw.git_branch || (raw.git && raw.git.branch) || "";
      const dirty = raw.git_dirty ?? (raw.git && raw.git.dirty_count) ?? 0;
      const cwd = raw.cwd || "";
      const osc = raw.osc_status || raw.program_status || null;
      const statusMsg =
        raw.status_msg ||
        raw.program_status_msg ||
        (osc && (osc.msg || osc.title)) ||
        "";
      const blocker =
        raw.blocker ||
        raw.error ||
        raw.error_summary ||
        ((stateVal === "awaiting_approval" || stateVal === "error")
          ? (raw.screen_tail_hint || statusMsg || raw.state_reason || "")
          : "");
      const lastUser =
        raw.last_user_message ||
        raw.latest_user_input ||
        (Array.isArray(raw.recent_user_turns) && raw.recent_user_turns.length
          ? (typeof raw.recent_user_turns[raw.recent_user_turns.length - 1] === "string"
              ? raw.recent_user_turns[raw.recent_user_turns.length - 1]
              : raw.recent_user_turns[raw.recent_user_turns.length - 1].text || "")
          : "");
      const lastAssistant = raw.last_assistant_summary || raw.summary || "";
      const model = raw.model || "";
      return {
        raw,
        session_id: raw.session_id || "",
        block_id: raw.block_id || "",
        title,
        session,
        windowLabel,
        engine,
        state: stateVal,
        branch,
        dirty,
        cwd,
        statusMsg,
        blocker,
        lastUser,
        lastAssistant,
        model,
        updatedAt: raw.last_activity_at || raw.updated_at || (osc && osc.updated_at) || "",
      };
    });
  }

  function hubStateOrder(s) {
    if (s === "awaiting_approval") return 0;
    if (s === "error") return 1;
    if (s === "working") return 2;
    return 3;
  }

  function hubStateLabel(s) {
    if (s === "awaiting_approval") return "等待确认";
    if (s === "error") return "报错/拦截";
    if (s === "working") return "运行中";
    return "空闲";
  }

  function shortenCwd(cwd) {
    if (!cwd) return "";
    return cwd.replace(/^\/Users\/[^/]+/, "~");
  }

  function renderHubView(tab) {
    els.workspace.innerHTML = "";
    const container = document.createElement("div");
    container.className = "hub-layout";

    if (tab.hubError) {
      container.innerHTML = `
        <div class="empty-state">
          <div class="empty-title">无法获取 Rex Hub 对话态势</div>
          <div class="empty-sub">${escapeHtml(tab.hubError)}</div>
        </div>
      `;
      els.workspace.appendChild(container);
      return;
    }

    const items = normalizeHubItems(tab.hubSnapshot);
    items.sort((a, b) => hubStateOrder(a.state) - hubStateOrder(b.state) || a.title.localeCompare(b.title));

    const counts = {
      all: items.length,
      attention: items.filter((i) => i.state === "awaiting_approval" || i.state === "error").length,
      working: items.filter((i) => i.state === "working").length,
      idle: items.filter((i) => i.state !== "awaiting_approval" && i.state !== "error" && i.state !== "working").length,
    };

    const headerBar = document.createElement("div");
    headerBar.className = "hub-header-bar";

    const stats = document.createElement("div");
    stats.className = "hub-stats";

    const filters = [
      { key: "all", label: `全部 ${counts.all}` },
      { key: "attention", label: `需关注 ${counts.attention}` },
      { key: "working", label: `运行中 ${counts.working}` },
      { key: "idle", label: `空闲 ${counts.idle}` },
    ];

    for (const f of filters) {
      const chip = document.createElement("button");
      chip.className = `hub-stat-chip${tab.hubFilter === f.key ? " active" : ""}`;
      chip.textContent = f.label;
      chip.addEventListener("click", () => {
        tab.hubFilter = f.key;
        renderHubView(tab);
      });
      stats.appendChild(chip);
    }

    const search = document.createElement("input");
    search.className = "hub-search";
    search.type = "search";
    search.placeholder = "筛选标签 / 分支 / 引擎...";
    search.value = tab.hubQuery || "";
    search.addEventListener("input", () => {
      tab.hubQuery = search.value;
      renderHubGrid(grid, items, tab);
    });

    headerBar.appendChild(stats);
    headerBar.appendChild(search);
    container.appendChild(headerBar);

    const grid = document.createElement("div");
    grid.className = "hub-grid";
    renderHubGrid(grid, items, tab);
    container.appendChild(grid);

    els.workspace.appendChild(container);
  }

  function renderHubGrid(grid, items, tab) {
    grid.innerHTML = "";
    const q = (tab.hubQuery || "").trim().toLowerCase();
    const filtered = items.filter((item) => {
      if (tab.hubFilter === "attention" && item.state !== "awaiting_approval" && item.state !== "error") return false;
      if (tab.hubFilter === "working" && item.state !== "working") return false;
      if (tab.hubFilter === "idle" && (item.state === "awaiting_approval" || item.state === "error" || item.state === "working")) return false;
      if (q) {
        const hay = `${item.title} ${item.session} ${item.engine} ${item.branch} ${item.cwd} ${item.lastUser} ${item.blocker}`.toLowerCase();
        if (!hay.includes(q)) return false;
      }
      return true;
    });

    if (!filtered.length) {
      grid.innerHTML = `<div class="empty-state" style="grid-column:1/-1"><div class="empty-sub">${tab.hubSnapshot ? "没有匹配的活跃对话" : "正在拉取 Rex 对话态势..."}</div></div>`;
      return;
    }

    for (const item of filtered) {
      const card = document.createElement("div");
      card.className = `hub-card state-${item.state}`;
      card.title = "点击跳转到对应 Rex 标签";

      card.addEventListener("click", () => {
        if (item.session_id && item.block_id) {
          postIpc({ type: "hub_focus", session_id: item.session_id, block_id: item.block_id });
          showToast(`已跳转到 ${item.title}`);
        }
      });

      const top = document.createElement("div");
      top.className = "hub-card-top";
      top.innerHTML = `
        <div>
          <div class="hub-card-title">${escapeHtml(item.title)}</div>
          <div class="hub-card-session">${escapeHtml([item.session, item.windowLabel !== item.title ? item.windowLabel : ""].filter(Boolean).join(" / "))}</div>
        </div>
        <div class="hub-badges">
          <span class="engine-pill ${escapeHtml(item.engine)}">${escapeHtml(item.engine)}</span>
          <span class="status-pill ${escapeHtml(item.state)}"><span class="status-dot"></span>${hubStateLabel(item.state)}</span>
        </div>
      `;
      card.appendChild(top);

      if (item.branch || item.cwd) {
        const meta = document.createElement("div");
        meta.className = "hub-card-meta";
        const parts = [];
        if (item.branch) {
          parts.push(`<span>⎇ ${escapeHtml(item.branch)}${item.dirty > 0 ? ` *${item.dirty}` : ""}</span>`);
        }
        if (item.cwd) {
          parts.push(`<span>${escapeHtml(shortenCwd(item.cwd))}</span>`);
        }
        meta.innerHTML = parts.join("");
        card.appendChild(meta);
      }

      if (item.blocker || item.state === "awaiting_approval" || item.state === "error") {
        const text = item.blocker || item.statusMsg || (item.state === "awaiting_approval" ? "检测到确认框，等待人工确认" : "检测到异常或拦截");
        const box = document.createElement("div");
        box.className = `hub-blocker${item.state === "error" ? " is-error" : ""}`;
        box.textContent = text;
        card.appendChild(box);
      } else if (item.statusMsg) {
        const box = document.createElement("div");
        box.className = "hub-snippet";
        box.innerHTML = `<div class="hub-snippet-label">当前状态</div>${escapeHtml(item.statusMsg)}`;
        card.appendChild(box);
      }

      if (item.lastUser) {
        const box = document.createElement("div");
        box.className = "hub-snippet";
        box.innerHTML = `<div class="hub-snippet-label">最近用户插话</div>${escapeHtml(item.lastUser.slice(0, 180))}`;
        card.appendChild(box);
      }

      if (item.lastAssistant) {
        const box = document.createElement("div");
        box.className = "hub-snippet";
        box.innerHTML = `<div class="hub-snippet-label">最新结论</div>${escapeHtml(item.lastAssistant.slice(0, 180))}`;
        card.appendChild(box);
      }

      const foot = document.createElement("div");
      foot.className = "hub-card-foot";
      const shortBlockId = item.block_id.replace(/^block:/, "").slice(-8);
      const footLeft = [item.model, shortBlockId].filter(Boolean).join(" · ");
      foot.innerHTML = `<span>${escapeHtml(footLeft)}</span><span>点击跳转 Rex →</span>`;
      card.appendChild(foot);

      grid.appendChild(card);
    }
  }

  // --- Receive from Rust ---
  window.__rexkitReceive = (msg) => {
    if (!msg || typeof msg !== "object") return;
    switch (msg.type) {
      case "init_state": {
        if (typeof msg.pin === "boolean") {
          state.pinned = msg.pin;
          renderToolbar();
        }
        break;
      }
      case "open_tab": {
        if (typeof msg.pin === "boolean") state.pinned = msg.pin;
        upsertTab(msg.tab);
        break;
      }
      case "update_markdown": {
        const tab = state.tabs.find((t) => t.id === msg.tab_id);
        if (!tab) return;
        tab.content = msg.content;
        tab.updatedAt = nowClock();
        if (state.activeTabId === tab.id) {
          renderMarkdownView(tab, true);
          const pill = document.getElementById("watch-status-pill");
          if (pill) {
            pill.textContent = `已同步 ${tab.updatedAt}`;
            pill.classList.add("flash");
            setTimeout(() => pill.classList.remove("flash"), 900);
          }
        }
        break;
      }
      case "hub_snapshot": {
        const tab = state.tabs.find((t) => t.id === msg.tab_id);
        if (!tab) return;
        tab.hubSnapshot = msg.snapshot;
        tab.hubError = null;
        tab.updatedAt = nowClock();
        if (state.activeTabId === tab.id) {
          renderToolbar();
          renderHubView(tab);
        }
        break;
      }
      case "hub_error": {
        const tab = state.tabs.find((t) => t.id === msg.tab_id);
        if (!tab) return;
        tab.hubError = msg.error || "未知错误";
        if (state.activeTabId === tab.id) {
          renderHubView(tab);
        }
        break;
      }
      case "toast": {
        showToast(msg.message || "", msg.kind || "info");
        break;
      }
    }
  };

  // --- Keyboard Shortcuts ---
  window.addEventListener("keydown", (e) => {
    const mod = e.metaKey || e.ctrlKey;
    if (!mod) return;
    const tab = getActiveTab();
    if (e.key === "w" && tab && !state.standalone) {
      e.preventDefault();
      closeTab(tab.id);
    } else if (e.key === "\\" && tab && (tab.mode === "markdown_file" || tab.mode === "markdown_content")) {
      e.preventDefault();
      state.tocVisible = !state.tocVisible;
      const toc = els.workspace.querySelector(".md-toc");
      if (toc) toc.classList.toggle("collapsed", !state.tocVisible);
      renderToolbar();
    } else if (e.key >= "1" && e.key <= "9") {
      const idx = Number(e.key) - 1;
      if (state.tabs[idx]) {
        e.preventDefault();
        activateTab(state.tabs[idx].id);
      }
    } else if (tab && tab.mode === "mermaid") {
      if (e.key === "=" || e.key === "+") {
        e.preventDefault();
        zoomMermaidBy(tab, 1.2);
      } else if (e.key === "-") {
        e.preventDefault();
        zoomMermaidBy(tab, 1 / 1.2);
      } else if (e.key === "0") {
        e.preventDefault();
        fitMermaidToStage(tab);
      }
    } else if (tab && tab.mode === "hub_dashboard" && e.key === "r") {
      e.preventDefault();
      requestHubRefresh(tab.id);
    }
  });

  // --- Boot ---
  if (window.__REXKIT_STANDALONE__) {
    upsertTab(window.__REXKIT_STANDALONE__);
  } else {
    postIpc({ type: "ready" });
  }
})();
