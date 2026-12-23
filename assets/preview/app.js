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
      mode: payload.mode, // "markdown_file" | "markdown_content" | "mermaid" | "hub_dashboard" | "diff_review"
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
      // Hub state (Orca 4-state triage + FTS5 History)
      hubSnapshot: payload.snapshot || null,
      hubError: null,
      hubSubView: "triage", // "triage" | "history"
      hubShowIdle: false,
      hubQuery: "",
      hubHistory: null,
      hubHistoryQuery: "",
      hubHistoryAgent: "all",
      // Diff Review state
      baseRef: payload.base_ref || null,
      diffTargetAgent: payload.target_agent || "",
      diffSnapshot: payload.diff_snapshot || null,
      diffError: null,
      diffSelectedFile: 0,
      diffComposer: null, // { filePath, startLine, endLine, comment }
      // Scroll state
      scrollTop: 0,
    };

    state.tabs.push(tab);
    state.activeTabId = tab.id;
    renderAll();

    if (tab.mode === "hub_dashboard") {
      requestHubRefresh(tab.id);
      ensureHubAutoRefresh(tab.id);
    } else if (tab.mode === "diff_review" && !tab.diffSnapshot && tab.path) {
      requestDiffRefresh(tab);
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

  function requestDiffRefresh(tab) {
    if (!tab || !tab.path) return;
    postIpc({
      type: "diff_refresh",
      tab_id: tab.id,
      path: tab.path,
      base_ref: tab.baseRef || null,
    });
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
      } else if (tab.mode === "diff_review") {
        badge.className = "tab-badge diff";
        badge.textContent = "±";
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
    btn.className = `tb-btn${opts.active ? " active" : ""}${opts.primary ? " primary" : ""}${opts.iconOnly ? " icon-only" : ""}`;
    btn.textContent = label;
    if (opts.title) btn.title = opts.title;
    if (opts.disabled) btn.disabled = true;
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
      const subtabs = document.createElement("div");
      subtabs.className = "hub-subtabs";
      const triageBtn = document.createElement("button");
      triageBtn.className = `hub-subtab${tab.hubSubView === "triage" ? " active" : ""}`;
      triageBtn.textContent = "四态分诊";
      triageBtn.addEventListener("click", () => {
        tab.hubSubView = "triage";
        renderToolbar();
        renderHubView(tab);
      });
      const histBtn = document.createElement("button");
      histBtn.className = `hub-subtab${tab.hubSubView === "history" ? " active" : ""}`;
      histBtn.textContent = "历史会话检索";
      histBtn.addEventListener("click", () => {
        tab.hubSubView = "history";
        renderToolbar();
        renderHubView(tab);
        if (!tab.hubHistory) {
          postIpc({
            type: "hub_search_history",
            tab_id: tab.id,
            query: tab.hubHistoryQuery || "",
            agent: tab.hubHistoryAgent === "all" ? null : tab.hubHistoryAgent,
            refresh: true,
          });
        }
      });
      subtabs.appendChild(triageBtn);
      subtabs.appendChild(histBtn);
      els.toolbarLeft.appendChild(subtabs);

      els.toolbarLeft.appendChild(
        makeBtn("刷新", () => {
          if (tab.hubSubView === "history") {
            postIpc({
              type: "hub_search_history",
              tab_id: tab.id,
              query: tab.hubHistoryQuery || "",
              agent: tab.hubHistoryAgent === "all" ? null : tab.hubHistoryAgent,
              refresh: true,
            });
            showToast("正在重建全引擎历史索引...");
          } else {
            requestHubRefresh(tab.id);
            showToast("正在刷新对话态势...");
          }
        }, { title: "手动刷新 (⌘R)" })
      );

      if (tab.hubSubView === "triage") {
        els.toolbarLeft.appendChild(
          makeBtn(tab.hubShowIdle ? "隐藏空闲" : "显示空闲", () => {
            tab.hubShowIdle = !tab.hubShowIdle;
            renderToolbar();
            renderHubView(tab);
          }, { active: tab.hubShowIdle, title: "折叠/展开 Idle 空闲对话" })
        );
      }

      const pill = document.createElement("span");
      pill.className = "tb-status-pill";
      pill.textContent = tab.updatedAt ? `更新于 ${tab.updatedAt} · 每 15s 自动刷新` : "加载中...";
      els.toolbarCenter.appendChild(pill);
    } else if (tab.mode === "diff_review") {
      els.toolbarLeft.appendChild(
        makeBtn("刷新 Diff", () => {
          requestDiffRefresh(tab);
          showToast("正在刷新 Git Diff...");
        }, { title: "重新扫描 Git 差异与批注" })
      );

      const snap = tab.diffSnapshot;
      if (snap) {
        const pill = document.createElement("span");
        pill.className = "tb-status-pill";
        pill.textContent = `${snap.branch || "HEAD"} vs ${snap.base_ref} · +${snap.total_additions} -${snap.total_deletions}`;
        els.toolbarCenter.appendChild(pill);

        const openAnns = (snap.annotations || []).filter((a) => !a.resolved);
        const agents = snap.active_agents || [];

        if (!state.standalone) {
          const sel = document.createElement("select");
          sel.className = "history-select";
          sel.style.height = "26px";
          sel.title = "选择接收批量批注的目标 Agent";

          const optsList = [];
          for (const ag of agents) {
            optsList.push({ value: ag.block_id || ag.label, label: `${ag.label} (${ag.engine})` });
          }
          if (tab.diffTargetAgent && !optsList.some((o) => o.value === tab.diffTargetAgent)) {
            optsList.unshift({ value: tab.diffTargetAgent, label: tab.diffTargetAgent });
          }
          if (!optsList.length) {
            optsList.push({ value: "", label: "无同目录活跃 Agent" });
          }
          if (!tab.diffTargetAgent && optsList[0].value) {
            tab.diffTargetAgent = optsList[0].value;
          }
          for (const opt of optsList) {
            const el = document.createElement("option");
            el.value = opt.value;
            el.textContent = opt.label;
            if (opt.value === tab.diffTargetAgent) el.selected = true;
            sel.appendChild(el);
          }
          sel.addEventListener("change", () => {
            tab.diffTargetAgent = sel.value;
          });
          els.toolbarRight.appendChild(sel);

          els.toolbarRight.appendChild(
            makeBtn(
              `批量发给 Agent (${openAnns.length})`,
              () => {
                if (!openAnns.length) {
                  showToast("当前没有未解决的批注", "error");
                  return;
                }
                const target = tab.diffTargetAgent || (agents[0] && (agents[0].block_id || agents[0].label)) || "";
                if (!target) {
                  showToast("请先指定同目录运行中的目标 Agent", "error");
                  return;
                }
                postIpc({
                  type: "diff_send_batch",
                  tab_id: tab.id,
                  repo_root: snap.repo_root,
                  target_agent: target,
                  resolve_after_send: true,
                  base_ref: tab.baseRef || null,
                });
              },
              { primary: true, disabled: openAnns.length === 0 }
            )
          );

          if ((snap.annotations || []).some((a) => a.resolved)) {
            els.toolbarRight.appendChild(
              makeBtn("清理已解决", () => {
                postIpc({
                  type: "diff_annotate_clear",
                  tab_id: tab.id,
                  repo_root: snap.repo_root,
                  resolved_only: true,
                  base_ref: tab.baseRef || null,
                });
              })
            );
          }
        }
      }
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
    } else if (tab.mode === "diff_review") {
      renderDiffView(tab);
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

  // --- Hub Dashboard View (Orca 4-State Triage + FTS5 History) ---
  function inferTriage(raw, stateVal) {
    if (raw.triage) return String(raw.triage).toLowerCase();
    if (stateVal === "awaiting_approval" || stateVal === "error" || (raw.open_gates_count || 0) > 0) {
      return "needs_you";
    }
    if (stateVal === "working") return "working";
    if (raw.has_new_intervention) return "done";
    return "idle";
  }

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
      const triage = inferTriage(raw, stateVal);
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
      const lastUser = raw.last_user_message || raw.latest_user_input || "";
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
        triage,
        branch,
        dirty,
        cwd,
        statusMsg,
        blocker,
        lastUser,
        lastAssistant,
        model,
        checkpoint: raw.checkpoint || null,
        activeTaskId: raw.active_task_id || null,
        activeTaskTitle: raw.active_task_title || null,
        taskNote: raw.task_note || null,
        openGatesCount: raw.open_gates_count || 0,
        unreadMailCount: raw.unread_mail_count || 0,
        hasNewIntervention: Boolean(raw.has_new_intervention),
        approvalPrompt: raw.approval_prompt || null,
        updatedAt: raw.last_activity_at || raw.updated_at || (osc && osc.updated_at) || "",
      };
    });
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

    if (tab.hubSubView === "history") {
      renderHubHistorySubView(container, tab);
      els.workspace.appendChild(container);
      return;
    }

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
    const openGates = (tab.hubSnapshot && tab.hubSnapshot.open_gates) || [];
    const runs = (tab.hubSnapshot && tab.hubSnapshot.runs_summary) || [];

    const buckets = {
      needs_you: items.filter((i) => i.triage === "needs_you"),
      working: items.filter((i) => i.triage === "working"),
      done: items.filter((i) => i.triage === "done"),
      idle: items.filter((i) => i.triage === "idle"),
    };

    const headerBar = document.createElement("div");
    headerBar.className = "hub-header-bar";

    const stats = document.createElement("div");
    stats.className = "hub-stats";
    const summaryChips = [
      { label: `需我处理 ${buckets.needs_you.length}`, cls: buckets.needs_you.length ? "active" : "" },
      { label: `运行中 ${buckets.working.length}`, cls: "" },
      { label: `已完成 ${buckets.done.length}`, cls: "" },
      { label: `空闲 ${buckets.idle.length} (${tab.hubShowIdle ? "已展开" : "已折叠"})`, cls: "", toggleIdle: true },
    ];
    if (runs.length) {
      summaryChips.push({ label: `Runs ${runs.length}`, cls: "" });
    }
    for (const c of summaryChips) {
      const chip = document.createElement("button");
      chip.className = `hub-stat-chip${c.cls ? " " + c.cls : ""}`;
      chip.textContent = c.label;
      if (c.toggleIdle) {
        chip.addEventListener("click", () => {
          tab.hubShowIdle = !tab.hubShowIdle;
          renderToolbar();
          renderHubView(tab);
        });
      }
      stats.appendChild(chip);
    }

    const search = document.createElement("input");
    search.className = "hub-search";
    search.type = "search";
    search.placeholder = "筛选标签 / 分支 / 引擎 / 任务...";
    search.value = tab.hubQuery || "";
    search.addEventListener("input", () => {
      tab.hubQuery = search.value;
      renderTriageSections(sectionsHost, items, tab);
    });

    headerBar.appendChild(stats);
    headerBar.appendChild(search);
    container.appendChild(headerBar);

    // Open Gates action banner
    if (openGates.length > 0 && !state.standalone) {
      const banner = document.createElement("div");
      banner.className = "hub-gate-banner";
      const title = document.createElement("div");
      title.style.fontWeight = "650";
      title.style.color = "var(--amber)";
      title.textContent = `待决议决策门 (${openGates.length})`;
      banner.appendChild(title);

      for (const gate of openGates) {
        const row = document.createElement("div");
        row.className = "hub-gate-item";
        const q = document.createElement("div");
        q.innerHTML = `<strong>${escapeHtml(gate.id)}</strong> · ${escapeHtml(gate.question)}`;
        row.appendChild(q);

        const acts = document.createElement("div");
        acts.className = "hub-gate-actions";
        const opts = Array.isArray(gate.options) && gate.options.length ? gate.options : ["approve", "reject"];
        for (const opt of opts.slice(0, 4)) {
          const btn = document.createElement("button");
          btn.className = "hub-link-btn";
          btn.textContent = opt;
          btn.addEventListener("click", () => {
            postIpc({
              type: "hub_resolve_gate",
              tab_id: tab.id,
              gate_id: gate.id,
              resolution: opt,
            });
          });
          acts.appendChild(btn);
        }
        row.appendChild(acts);
        banner.appendChild(row);
      }
      container.appendChild(banner);
    }

    const sectionsHost = document.createElement("div");
    renderTriageSections(sectionsHost, items, tab);
    container.appendChild(sectionsHost);

    els.workspace.appendChild(container);
  }

  function renderTriageSections(host, items, tab) {
    host.innerHTML = "";
    const q = (tab.hubQuery || "").trim().toLowerCase();
    const filtered = items.filter((item) => {
      if (!q) return true;
      const hay = `${item.title} ${item.session} ${item.engine} ${item.branch} ${item.cwd} ${item.lastUser} ${item.blocker} ${item.taskNote || ""} ${(item.checkpoint && item.checkpoint.comment) || ""}`.toLowerCase();
      return hay.includes(q);
    });

    if (!filtered.length) {
      host.innerHTML = `<div class="empty-state"><div class="empty-sub">${tab.hubSnapshot ? "没有匹配的活跃对话" : "正在拉取 Rex 四态态势..."}</div></div>`;
      return;
    }

    const defs = [
      { key: "needs_you", title: "需我处理 (Needs You)" },
      { key: "working", title: "运行中 (Working)" },
      { key: "done", title: "已完成 (Done)" },
      { key: "idle", title: "空闲 (Idle)", collapsible: true },
    ];

    for (const def of defs) {
      const group = filtered.filter((i) => i.triage === def.key);
      if (!group.length) continue;

      const section = document.createElement("section");
      section.className = "triage-section";

      const collapsed = Boolean(def.collapsible && !tab.hubShowIdle);
      const head = document.createElement("div");
      head.className = `triage-section-head ${def.key}${def.collapsible ? " clickable" : ""}`;
      head.innerHTML = `<span>${collapsed ? "▸" : "▾"} ${def.title} (${group.length})</span>${def.collapsible ? `<span style="font-weight:400;font-size:11.5px">${collapsed ? "点击展开" : "点击折叠"}</span>` : ""}`;
      if (def.collapsible) {
        head.addEventListener("click", () => {
          tab.hubShowIdle = !tab.hubShowIdle;
          renderToolbar();
          renderTriageSections(host, items, tab);
        });
      }
      section.appendChild(head);

      if (!collapsed) {
        const grid = document.createElement("div");
        grid.className = "hub-grid";
        for (const item of group) {
          grid.appendChild(buildHubCard(item));
        }
        section.appendChild(grid);
      }

      host.appendChild(section);
    }
  }

  function safetyBadgeInfo(safety) {
    const level = safety && safety.level ? String(safety.level).toLowerCase() : "";
    if (level === "safe_whitelist") return { label: "白名单可放行", cls: "ok" };
    if (level === "high_risk_blocked") return { label: "高危拦截", cls: "err" };
    if (level === "needs_review") return { label: "需审阅", cls: "warn" };
    return null;
  }

  function formatCommandPreview(cmd, maxLines = 2, maxChars = 180) {
    if (!cmd) return "";
    const lines = String(cmd)
      .split(/\r?\n/)
      .map((l) => l.trim())
      .filter(Boolean);
    const sliced = lines.slice(0, maxLines).join("\n");
    const clipped = sliced.length > maxChars ? `${sliced.slice(0, maxChars - 1)}…` : sliced;
    return lines.length > maxLines && !clipped.endsWith("…") ? `${clipped} …` : clipped;
  }

  function buildHubCard(item) {
    const card = document.createElement("div");
    card.className = `hub-card triage-${item.triage} state-${item.state}`;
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

    // Meta line without garbled glyphs
    if (item.branch || item.cwd) {
      const meta = document.createElement("div");
      meta.className = "hub-card-meta";
      const parts = [];
      if (item.branch) {
        parts.push(`<span>(${escapeHtml(item.branch)}${item.dirty > 0 ? ` *${item.dirty}` : ""})</span>`);
      }
      if (item.cwd) {
        parts.push(`<span>${escapeHtml(shortenCwd(item.cwd))}</span>`);
      }
      meta.innerHTML = parts.join("");
      card.appendChild(meta);
    }

    // Orca action badges
    const tags = [];
    if (item.approvalPrompt) {
      const sb = safetyBadgeInfo(item.approvalPrompt.safety);
      if (sb) {
        tags.push(`<span class="hub-mini-tag ${sb.cls}">${sb.label}</span>`);
      } else {
        tags.push(`<span class="hub-mini-tag warn">待审批</span>`);
      }
    } else if (item.state === "awaiting_approval") {
      tags.push(`<span class="hub-mini-tag warn">待审批</span>`);
    }
    if (item.openGatesCount > 0) tags.push(`<span class="hub-mini-tag gate">Gate ${item.openGatesCount}</span>`);
    if (item.hasNewIntervention) tags.push(`<span class="hub-mini-tag warn">新插话</span>`);
    if (item.unreadMailCount > 0) tags.push(`<span class="hub-mini-tag info">未读邮件 ${item.unreadMailCount}</span>`);
    if (item.checkpoint && item.checkpoint.card_status) {
      tags.push(`<span class="hub-mini-tag ok">Checkpoint: ${escapeHtml(item.checkpoint.card_status)}</span>`);
    }
    if (tags.length) {
      const row = document.createElement("div");
      row.className = "hub-tag-row";
      row.innerHTML = tags.join("");
      card.appendChild(row);
    }

    if (item.approvalPrompt) {
      const ap = item.approvalPrompt;
      const sb = safetyBadgeInfo(ap.safety);
      const isHighRisk = sb && sb.cls === "err";
      const box = document.createElement("div");
      box.className = `hub-blocker${isHighRisk ? " is-error" : ""}`;
      const cmdSummary = formatCommandPreview(ap.command || ap.title || "", 2, 200);
      const headerLabel = [ap.title || "待确认命令", sb ? `[${sb.label}]` : ""].filter(Boolean).join(" ");
      box.innerHTML = `
        <div class="hub-snippet-label" style="color:inherit;opacity:0.85">${escapeHtml(headerLabel)}</div>
        ${cmdSummary ? `<div style="font-family:var(--font-mono);font-size:11.5px;white-space:pre-wrap;word-break:break-all">${escapeHtml(cmdSummary)}</div>` : ""}
        ${ap.reason ? `<div style="margin-top:3px;font-size:11px;opacity:0.85">${escapeHtml(String(ap.reason).slice(0, 140))}</div>` : ""}
      `;
      card.appendChild(box);
    } else if (item.blocker || item.state === "awaiting_approval" || item.state === "error") {
      const text = item.blocker || item.statusMsg || (item.state === "awaiting_approval" ? "检测到确认框，等待人工确认" : "检测到异常或拦截");
      const box = document.createElement("div");
      box.className = `hub-blocker${item.state === "error" ? " is-error" : ""}`;
      box.textContent = text;
      card.appendChild(box);
    }

    if (item.activeTaskTitle || item.taskNote) {
      const box = document.createElement("div");
      box.className = "hub-snippet";
      box.innerHTML = `<div class="hub-snippet-label">编排任务 ${escapeHtml(item.activeTaskId || "")}</div>${escapeHtml([item.activeTaskTitle, item.taskNote].filter(Boolean).join(" — "))}`;
      card.appendChild(box);
    }

    if (item.checkpoint && item.checkpoint.comment) {
      const box = document.createElement("div");
      box.className = "hub-snippet";
      box.innerHTML = `<div class="hub-snippet-label">最新 Checkpoint</div>${escapeHtml(item.checkpoint.comment.slice(0, 180))}`;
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
    const leftSpan = document.createElement("span");
    leftSpan.textContent = footLeft;
    foot.appendChild(leftSpan);

    const acts = document.createElement("div");
    acts.className = "hub-card-foot-actions";
    if (item.cwd && !state.standalone) {
      const diffBtn = document.createElement("button");
      diffBtn.className = "hub-link-btn";
      diffBtn.textContent = "审阅 Diff";
      diffBtn.addEventListener("click", (e) => {
        e.stopPropagation();
        postIpc({
          type: "open_diff_tab",
          path: item.cwd,
          target_agent: item.block_id || item.title,
        });
      });
      acts.appendChild(diffBtn);
    }
    const jumpSpan = document.createElement("span");
    jumpSpan.textContent = "跳转 Rex →";
    acts.appendChild(jumpSpan);
    foot.appendChild(acts);

    card.appendChild(foot);
    return card;
  }

  function renderHubHistorySubView(container, tab) {
    const controls = document.createElement("div");
    controls.className = "history-controls";

    const input = document.createElement("input");
    input.className = "history-search-input";
    input.type = "search";
    input.placeholder = "全文检索全部历史对话（Claude / AGY / Codex / OpenCode），按 Enter 搜索...";
    input.value = tab.hubHistoryQuery || "";

    const triggerSearch = (refresh = false) => {
      tab.hubHistoryQuery = input.value;
      postIpc({
        type: "hub_search_history",
        tab_id: tab.id,
        query: tab.hubHistoryQuery,
        agent: tab.hubHistoryAgent === "all" ? null : tab.hubHistoryAgent,
        refresh,
      });
    };

    input.addEventListener("keydown", (e) => {
      if (e.key === "Enter") triggerSearch(false);
    });

    const agentSel = document.createElement("select");
    agentSel.className = "history-select";
    for (const [val, label] of [
      ["all", "全部引擎"],
      ["claude", "Claude"],
      ["agy", "Antigravity"],
      ["codex", "Codex"],
      ["opencode", "OpenCode"],
    ]) {
      const opt = document.createElement("option");
      opt.value = val;
      opt.textContent = label;
      if (val === tab.hubHistoryAgent) opt.selected = true;
      agentSel.appendChild(opt);
    }
    agentSel.addEventListener("change", () => {
      tab.hubHistoryAgent = agentSel.value;
      triggerSearch(false);
    });

    const searchBtn = makeBtn("检索", () => triggerSearch(false), { primary: true });
    searchBtn.style.height = "32px";
    const rebuildBtn = makeBtn("增量刷新索引", () => triggerSearch(true));
    rebuildBtn.style.height = "32px";

    controls.appendChild(input);
    controls.appendChild(agentSel);
    controls.appendChild(searchBtn);
    controls.appendChild(rebuildBtn);
    container.appendChild(controls);

    const data = tab.hubHistory;
    if (!data) {
      const loading = document.createElement("div");
      loading.className = "empty-state";
      loading.innerHTML = `<div class="empty-sub">正在扫描全引擎历史会话并建立 FTS5 索引...</div>`;
      container.appendChild(loading);
      return;
    }

    const meta = document.createElement("div");
    meta.style.fontSize = "12px";
    meta.style.color = "var(--text-muted)";
    meta.style.marginBottom = "10px";
    meta.textContent = `命中 ${(data.results || []).length} 条 · 已索引总计 ${data.indexed_total || 0} 条历史会话`;
    container.appendChild(meta);

    const list = document.createElement("div");
    list.className = "history-list";
    for (const entry of data.results || []) {
      const card = document.createElement("div");
      card.className = "history-card";

      const head = document.createElement("div");
      head.className = "history-card-head";
      head.innerHTML = `
        <div class="hub-badges">
          <span class="engine-pill ${escapeHtml(entry.engine)}">${escapeHtml(entry.engine)}</span>
          <span style="font-family:var(--font-mono);font-size:11.5px;color:var(--text-muted)">${escapeHtml(entry.session_id.slice(0, 18))}</span>
          ${entry.branch ? `<span style="font-family:var(--font-mono);font-size:11.5px;color:var(--text-muted)">(${escapeHtml(entry.branch)})</span>` : ""}
          <span style="font-size:11.5px;color:var(--text-muted)">${escapeHtml(shortenCwd(entry.cwd || ""))}</span>
        </div>
        <div class="hub-card-foot-actions">
          <span style="font-size:11px;color:var(--text-muted)">${escapeHtml((entry.updated_at || "").slice(0, 16).replace("T", " "))} · ${entry.message_count || 0} 条</span>
        </div>
      `;

      const acts = head.querySelector(".hub-card-foot-actions");
      if (!state.standalone) {
        const resumeTabBtn = document.createElement("button");
        resumeTabBtn.className = "hub-link-btn";
        resumeTabBtn.textContent = "新标签恢复";
        resumeTabBtn.addEventListener("click", () => {
          postIpc({ type: "hub_resume_history", session_id: entry.session_id, in_split: false });
        });
        const resumeSplitBtn = document.createElement("button");
        resumeSplitBtn.className = "hub-link-btn";
        resumeSplitBtn.textContent = "分屏恢复";
        resumeSplitBtn.addEventListener("click", () => {
          postIpc({ type: "hub_resume_history", session_id: entry.session_id, in_split: true });
        });
        acts.appendChild(resumeTabBtn);
        acts.appendChild(resumeSplitBtn);
      }
      card.appendChild(head);

      const prompt = document.createElement("div");
      prompt.className = "history-prompt";
      prompt.textContent = entry.first_prompt || "(无首轮提示)";
      card.appendChild(prompt);

      if (entry.snippet && entry.snippet !== entry.first_prompt) {
        const snip = document.createElement("div");
        snip.className = "history-snippet";
        snip.textContent = entry.snippet;
        card.appendChild(snip);
      }

      list.appendChild(card);
    }

    if (!(data.results || []).length) {
      list.innerHTML = `<div class="empty-state"><div class="empty-sub">没有匹配的历史会话</div></div>`;
    }
    container.appendChild(list);
  }

  // --- AI Diff Review & Line Annotation View ---
  function renderDiffView(tab) {
    els.workspace.innerHTML = "";

    if (tab.diffError) {
      els.workspace.innerHTML = `
        <div class="empty-state">
          <div class="empty-title">无法加载 Git Diff</div>
          <div class="empty-sub">${escapeHtml(tab.diffError)}</div>
        </div>
      `;
      return;
    }

    const snap = tab.diffSnapshot;
    if (!snap) {
      els.workspace.innerHTML = `<div class="empty-state"><div class="empty-sub">正在分析仓库变更与已有批注...</div></div>`;
      return;
    }

    const files = snap.files || [];
    const annotations = snap.annotations || [];
    if (!files.length) {
      els.workspace.innerHTML = `
        <div class="empty-state">
          <div class="empty-title">工作区干净</div>
          <div class="empty-sub">${escapeHtml(snap.repo_root)} 相对 ${escapeHtml(snap.base_ref)} 暂无差异文件</div>
        </div>
      `;
      return;
    }

    tab.diffSelectedFile = Math.min(tab.diffSelectedFile || 0, files.length - 1);
    const curFile = files[tab.diffSelectedFile];

    const layout = document.createElement("div");
    layout.className = "diff-layout";

    // Sidebar: changed files
    const sidebar = document.createElement("aside");
    sidebar.className = "diff-sidebar";
    const sbHead = document.createElement("div");
    sbHead.className = "diff-sidebar-head";
    sbHead.textContent = `变更文件 (${files.length})`;
    sidebar.appendChild(sbHead);

    files.forEach((f, idx) => {
      const openCnt = annotations.filter((a) => a.file_path === f.path && !a.resolved).length;
      const item = document.createElement("div");
      item.className = `diff-file-item${idx === tab.diffSelectedFile ? " active" : ""}`;
      item.title = f.path;
      item.innerHTML = `
        <span class="diff-file-name">${escapeHtml(f.path)}</span>
        <span class="diff-file-stats">
          <span class="diff-stat-add">+${f.additions}</span>
          <span class="diff-stat-del">-${f.deletions}</span>
          ${openCnt > 0 ? `<span class="hub-mini-tag warn">${openCnt}</span>` : ""}
        </span>
      `;
      item.addEventListener("click", () => {
        tab.diffSelectedFile = idx;
        tab.diffComposer = null;
        renderDiffView(tab);
      });
      sidebar.appendChild(item);
    });

    // Main Diff Hunk Pane
    const main = document.createElement("div");
    main.className = "diff-main";

    const fHead = document.createElement("div");
    fHead.className = "diff-file-header";
    fHead.innerHTML = `
      <span>${escapeHtml(curFile.path)}</span>
      <span class="diff-file-stats">
        <span class="diff-stat-add">+${curFile.additions}</span>
        <span class="diff-stat-del">-${curFile.deletions}</span>
      </span>
    `;
    main.appendChild(fHead);

    const fileAnns = annotations.filter((a) => a.file_path === curFile.path);

    if (curFile.is_binary) {
      const msg = document.createElement("div");
      msg.className = "empty-state";
      msg.innerHTML = `<div class="empty-sub">二进制文件变更</div>`;
      main.appendChild(msg);
    } else {
      for (const hunk of curFile.hunks || []) {
        const hh = document.createElement("div");
        hh.className = "diff-hunk-head";
        hh.textContent = hunk.header;
        main.appendChild(hh);

        const tbl = document.createElement("table");
        tbl.className = "diff-table";
        const tbody = document.createElement("tbody");

        for (const line of hunk.lines || []) {
          const kind = String(line.kind || "context").toLowerCase();
          const isAdd = kind === "add" || kind === "added" || kind === "+";
          const isDel = kind === "del" || kind === "delete" || kind === "deleted" || kind === "-";
          const prefix = isAdd ? "+" : isDel ? "-" : " ";
          const anchorLine = line.new_line || line.old_line || 1;

          const tr = document.createElement("tr");
          tr.className = `diff-line-row${isAdd ? " add" : isDel ? " del" : ""}`;

          const addTd = document.createElement("td");
          addTd.className = "diff-add-col";
          if (!state.standalone && line.new_line) {
            const btn = document.createElement("button");
            btn.className = "diff-add-btn";
            btn.textContent = "+";
            btn.title = `在第 ${line.new_line} 行添加批注`;
            btn.addEventListener("click", () => {
              tab.diffComposer = {
                filePath: curFile.path,
                startLine: line.new_line,
                endLine: line.new_line,
                comment: "",
              };
              renderDiffView(tab);
            });
            addTd.appendChild(btn);
          }

          const oldTd = document.createElement("td");
          oldTd.className = "diff-gutter";
          oldTd.textContent = line.old_line != null ? String(line.old_line) : "";

          const newTd = document.createElement("td");
          newTd.className = "diff-gutter";
          newTd.textContent = line.new_line != null ? String(line.new_line) : "";

          const codeTd = document.createElement("td");
          codeTd.className = "diff-code-cell";
          codeTd.textContent = `${prefix} ${line.content || ""}`;

          tr.appendChild(addTd);
          tr.appendChild(oldTd);
          tr.appendChild(newTd);
          tr.appendChild(codeTd);
          tbody.appendChild(tr);

          // Render inline composer if anchored to this line
          if (
            tab.diffComposer &&
            tab.diffComposer.filePath === curFile.path &&
            tab.diffComposer.endLine === line.new_line
          ) {
            tbody.appendChild(buildDiffComposerRow(tab, snap));
          }

          // Render annotations ending at this line
          if (line.new_line != null) {
            const matched = fileAnns.filter((a) => a.end_line === line.new_line);
            for (const ann of matched) {
              tbody.appendChild(buildDiffAnnotationRow(tab, snap, ann));
            }
          }
          void anchorLine;
        }

        tbl.appendChild(tbody);
        main.appendChild(tbl);
      }
    }

    layout.appendChild(sidebar);
    layout.appendChild(main);
    els.workspace.appendChild(layout);
  }

  function buildDiffComposerRow(tab, snap) {
    const tr = document.createElement("tr");
    tr.className = "diff-ann-row";
    const td = document.createElement("td");
    td.colSpan = 4;

    const comp = tab.diffComposer;
    const box = document.createElement("div");
    box.className = "diff-composer";

    const row = document.createElement("div");
    row.className = "diff-composer-row";
    row.innerHTML = `<span>批注范围：<strong>${escapeHtml(comp.filePath)}</strong> 行</span>`;

    const startInput = document.createElement("input");
    startInput.type = "number";
    startInput.min = "1";
    startInput.className = "diff-line-input";
    startInput.value = String(comp.startLine);
    startInput.addEventListener("input", () => {
      comp.startLine = Math.max(1, Number(startInput.value) || comp.startLine);
    });

    const dash = document.createElement("span");
    dash.textContent = "—";

    const endInput = document.createElement("input");
    endInput.type = "number";
    endInput.min = "1";
    endInput.className = "diff-line-input";
    endInput.value = String(comp.endLine);
    endInput.addEventListener("input", () => {
      comp.endLine = Math.max(1, Number(endInput.value) || comp.endLine);
    });

    row.appendChild(startInput);
    row.appendChild(dash);
    row.appendChild(endInput);
    box.appendChild(row);

    const ta = document.createElement("textarea");
    ta.placeholder = "输入修订意见（支持 ⌘Enter 保存，稍后可一键批量发给 Agent）...";
    ta.value = comp.comment || "";
    ta.addEventListener("input", () => {
      comp.comment = ta.value;
    });

    const submit = () => {
      const comment = (ta.value || "").trim();
      if (!comment) {
        showToast("请输入批注内容", "error");
        return;
      }
      const sLine = Math.min(comp.startLine, comp.endLine);
      const eLine = Math.max(comp.startLine, comp.endLine);
      postIpc({
        type: "diff_annotate_add",
        tab_id: tab.id,
        repo_root: snap.repo_root,
        file_path: comp.filePath,
        start_line: sLine,
        end_line: eLine,
        comment,
        base_ref: tab.baseRef || null,
      });
      tab.diffComposer = null;
    };

    ta.addEventListener("keydown", (e) => {
      if ((e.metaKey || e.ctrlKey) && e.key === "Enter") {
        e.preventDefault();
        submit();
      } else if (e.key === "Escape") {
        tab.diffComposer = null;
        renderDiffView(tab);
      }
    });
    box.appendChild(ta);

    const actions = document.createElement("div");
    actions.className = "diff-composer-row";
    actions.appendChild(makeBtn("保存批注 (⌘Enter)", submit, { primary: true }));
    actions.appendChild(
      makeBtn("取消", () => {
        tab.diffComposer = null;
        renderDiffView(tab);
      })
    );
    box.appendChild(actions);

    td.appendChild(box);
    tr.appendChild(td);
    setTimeout(() => ta.focus(), 10);
    return tr;
  }

  function buildDiffAnnotationRow(tab, snap, ann) {
    const tr = document.createElement("tr");
    tr.className = "diff-ann-row";
    const td = document.createElement("td");
    td.colSpan = 4;

    const card = document.createElement("div");
    card.className = `diff-ann-card${ann.resolved ? " resolved" : ""}`;
    const range = ann.start_line === ann.end_line ? `L${ann.start_line}` : `L${ann.start_line}-L${ann.end_line}`;

    const head = document.createElement("div");
    head.className = "diff-ann-head";
    head.innerHTML = `<span>#${ann.id} · ${escapeHtml(range)} · ${ann.resolved ? "已解决" : "待处理"}</span>`;

    if (!state.standalone) {
      const btn = document.createElement("button");
      btn.className = "hub-link-btn";
      btn.textContent = ann.resolved ? "重新打开" : "标记已解决";
      btn.addEventListener("click", () => {
        postIpc({
          type: "diff_annotate_resolve",
          tab_id: tab.id,
          id: ann.id,
          resolved: !ann.resolved,
          repo_root: snap.repo_root,
          base_ref: tab.baseRef || null,
        });
      });
      head.appendChild(btn);
    }

    const body = document.createElement("div");
    body.className = "diff-ann-body";
    body.textContent = ann.comment;

    card.appendChild(head);
    card.appendChild(body);
    td.appendChild(card);
    tr.appendChild(td);
    return tr;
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
      case "hub_history": {
        const tab = state.tabs.find((t) => t.id === msg.tab_id);
        if (!tab) return;
        tab.hubHistory = msg.data;
        if (state.activeTabId === tab.id && tab.hubSubView === "history") {
          renderHubView(tab);
        }
        break;
      }
      case "diff_snapshot": {
        const tab = state.tabs.find((t) => t.id === msg.tab_id);
        if (!tab) return;
        tab.diffSnapshot = msg.snapshot;
        tab.diffError = null;
        tab.updatedAt = nowClock();
        if (state.activeTabId === tab.id) {
          renderToolbar();
          renderDiffView(tab);
        }
        break;
      }
      case "diff_error": {
        const tab = state.tabs.find((t) => t.id === msg.tab_id);
        if (!tab) return;
        tab.diffError = msg.error || "无法加载 Diff";
        if (state.activeTabId === tab.id) {
          renderToolbar();
          renderDiffView(tab);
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
