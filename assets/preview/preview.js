(function () {
  "use strict";

  var contentEl = document.getElementById("content");
  var lastReportedHeight = -1;
  var lastReportedMathCount = -1;
  var heightRafId = 0;

  function measureRenderedMathCount() {
    if (!contentEl) {
      return 0;
    }
    return contentEl.querySelectorAll(".katex-html").length;
  }

  function postToHost(payload) {
    if (
      window.chrome &&
      window.chrome.webview &&
      typeof window.chrome.webview.postMessage === "function"
    ) {
      window.chrome.webview.postMessage(payload);
    }
  }

  function measureCssHeight() {
    if (!contentEl) {
      return 0;
    }
    var style = window.getComputedStyle(document.body);
    var padTop = parseFloat(style.paddingTop) || 0;
    var padBottom = parseFloat(style.paddingBottom) || 0;
    var rectHeight = contentEl.getBoundingClientRect().height;
    return Math.ceil(rectHeight + padTop + padBottom);
  }

  function scheduleHeightReport() {
    if (heightRafId) {
      return;
    }
    heightRafId = window.requestAnimationFrame(function () {
      heightRafId = 0;
      var h = measureCssHeight();
      var mathCount = measureRenderedMathCount();
      if (h !== lastReportedHeight || mathCount !== lastReportedMathCount) {
        lastReportedHeight = h;
        lastReportedMathCount = mathCount;
        postToHost({ type: "height", cssHeight: h, renderedMath: mathCount });
      }
    });
  }

  function applyTheme(msg) {
    var root = document.documentElement;
    var dark = Boolean(msg.dark);
    root.dataset.theme = dark ? "dark" : "light";
    root.style.colorScheme = dark ? "dark" : "light";
    if (document.body && typeof msg.compact === "boolean") {
      document.body.dataset.compact = msg.compact ? "1" : "0";
    }
    if (msg.vars && typeof msg.vars === "object") {
      var keys = Object.keys(msg.vars);
      for (var i = 0; i < keys.length; i++) {
        var name = keys[i];
        var val = msg.vars[name];
        if (typeof val === "string" && name.indexOf("--") === 0) {
          root.style.setProperty(name, val);
        }
      }
    }
    scheduleHeightReport();
  }

  function renderMathIn(container) {
    if (typeof window.katex === "undefined" || typeof window.katex.render !== "function") {
      return;
    }
    var nodes = container.querySelectorAll(".bf-math");
    for (var i = 0; i < nodes.length; i++) {
      var el = nodes[i];
      var tex = el.getAttribute("data-tex");
      if (tex === null) {
        continue;
      }
      var displayMode = el.getAttribute("data-display") === "1";
      try {
        window.katex.render(tex, el, {
          displayMode: displayMode,
          throwOnError: false,
          strict: false,
          trust: false
        });
      } catch (_err) {
        el.textContent = tex;
      }
    }
  }

  function applyRender(msg) {
    if (!contentEl) {
      return;
    }
    var blocks = Array.isArray(msg.blocks) ? msg.blocks : [];
    var targetLen = blocks.length;

    while (contentEl.children.length > targetLen) {
      contentEl.removeChild(contentEl.lastElementChild);
    }

    for (var i = 0; i < targetLen; i++) {
      var blk = blocks[i];
      var key = blk && typeof blk.key === "string" ? blk.key : "";
      var html = blk && typeof blk.html === "string" ? blk.html : "";
      var existing = i < contentEl.children.length ? contentEl.children[i] : null;
      if (existing && existing.getAttribute("data-key") === key) {
        continue;
      }
      var section = document.createElement("section");
      section.className = "bf-block";
      section.setAttribute("data-key", key);
      section.innerHTML = html;
      renderMathIn(section);
      if (existing) {
        contentEl.replaceChild(section, existing);
      } else {
        contentEl.appendChild(section);
      }
    }

    contentEl.dataset.streaming = msg.streaming ? "1" : "0";
    scheduleHeightReport();
  }

  function applyPatch(msg) {
    if (!contentEl) {
      return;
    }
    var fromIndex = typeof msg.fromIndex === "number" && msg.fromIndex >= 0 ? msg.fromIndex : 0;
    var totalCount = typeof msg.totalCount === "number" && msg.totalCount >= 0 ? msg.totalCount : 0;
    var blocks = Array.isArray(msg.blocks) ? msg.blocks : [];

    // Desync guard: if the DOM has fewer blocks than fromIndex, request a full render resync.
    if (contentEl.children.length < fromIndex) {
      postToHost({ type: "resync" });
      return;
    }

    while (contentEl.children.length > totalCount) {
      contentEl.removeChild(contentEl.lastElementChild);
    }

    for (var i = 0; i < blocks.length; i++) {
      var idx = fromIndex + i;
      var blk = blocks[i];
      var key = blk && typeof blk.key === "string" ? blk.key : "";
      var html = blk && typeof blk.html === "string" ? blk.html : "";
      var existing = idx < contentEl.children.length ? contentEl.children[idx] : null;
      if (existing && existing.getAttribute("data-key") === key) {
        continue;
      }
      var section = document.createElement("section");
      section.className = "bf-block";
      section.setAttribute("data-key", key);
      section.innerHTML = html;
      renderMathIn(section);
      if (existing) {
        contentEl.replaceChild(section, existing);
      } else {
        contentEl.appendChild(section);
      }
    }

    contentEl.dataset.streaming = msg.streaming ? "1" : "0";
    scheduleHeightReport();
  }

  function handleMessage(event) {
    var msg = event && event.data;
    if (typeof msg === "string") {
      try {
        msg = JSON.parse(msg);
      } catch (_err) {
        return;
      }
    }
    if (!msg || typeof msg !== "object") {
      return;
    }
    if (msg.type === "theme") {
      applyTheme(msg);
    } else if (msg.type === "render") {
      applyRender(msg);
    } else if (msg.type === "patch") {
      applyPatch(msg);
    }
  }

  function isAllowedExternalUrl(href) {
    return /^(https?:|mailto:)/i.test(href);
  }

  function handleContentClick(event) {
    var target = event.target;
    if (!(target instanceof Element)) {
      return;
    }

    var copyBtn = target.closest(".bf-copy-code");
    if (copyBtn) {
      event.preventDefault();
      var wrap = copyBtn.closest(".bf-code-wrap");
      var codeEl = wrap ? wrap.querySelector("pre > code") : null;
      if (codeEl) {
        postToHost({ type: "copy_text", text: codeEl.textContent || "" });
        copyBtn.textContent = "已复制";
        copyBtn.classList.add("copied");
        if (copyBtn._bfCopyTimer) {
          window.clearTimeout(copyBtn._bfCopyTimer);
        }
        copyBtn._bfCopyTimer = window.setTimeout(function () {
          copyBtn.textContent = "复制";
          copyBtn.classList.remove("copied");
          copyBtn._bfCopyTimer = 0;
        }, 1400);
      }
      return;
    }

    var link = target.closest("a[href]");
    if (link) {
      event.preventDefault();
      var href = link.getAttribute("href") || "";
      if (isAllowedExternalUrl(href)) {
        postToHost({ type: "open_link", url: href });
      }
    }
  }

  function init() {
    contentEl = document.getElementById("content");
    if (contentEl) {
      contentEl.addEventListener("click", handleContentClick);
      if (typeof window.ResizeObserver === "function") {
        var ro = new window.ResizeObserver(function () {
          scheduleHeightReport();
        });
        ro.observe(contentEl);
      }
    }

    if (
      window.chrome &&
      window.chrome.webview &&
      typeof window.chrome.webview.addEventListener === "function"
    ) {
      window.chrome.webview.addEventListener("message", handleMessage);
    }

    if (document.fonts && document.fonts.ready && typeof document.fonts.ready.then === "function") {
      document.fonts.ready.then(function () {
        scheduleHeightReport();
      });
    }

    postToHost({
      type: "ready",
      katexLoaded: Boolean(window.katex && typeof window.katex.render === "function")
    });
  }

  if (document.readyState === "loading") {
    document.addEventListener("DOMContentLoaded", init);
  } else {
    init();
  }
})();
