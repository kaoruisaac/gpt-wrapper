(() => {
  // Only the trusted top-level ChatGPT document receives DOM control.
  if (window !== window.top || location.protocol !== "https:" ||
      !["chatgpt.com", "chat.openai.com"].includes(location.hostname) ||
      window.__GPT_WRAPPER__) return;

  const state = { timer: null, generation: 0, activeSegment: false };
  const cancelTimer = () => {
    if (state.timer !== null) clearInterval(state.timer);
    state.timer = null;
    state.generation++;
  };
  const q = (selector) => document.querySelector(selector);
  const visible = (el) => {
    if (!el) return false;
    const r = el.getBoundingClientRect();
    return r.width > 0 && r.height > 0;
  };
  const buttons = () => [...document.querySelectorAll("button")];
  const aria = (b) => (b?.getAttribute("aria-label") || "").trim();
  // Observed ChatGPT button labels in Traditional Chinese and English.
  const CONTROL_LABELS = {
    stop: ["停止", "Stop"],
    send: ["傳送", "Send"],
    voice: ["開始語音對話", "Start Voice", "聽寫"],
  };

  const composer = () =>
    q("textarea#mobile-composer-prompt") ||
    q("textarea[name='prompt']") ||
    q("#prompt-textarea") ||
    q('[data-testid="prompt-textarea"]') ||
    q('form [contenteditable="true"]');

  // Send never depends on the provider's composer markup or contents.
  // Dot/Chat can expose different input structures and use the same button.
  const ariaButtons = (root) => [...root.querySelectorAll("button[aria-label]")];
  const findAriaButton = (candidates, labels) =>
    candidates.find((button) => labels.includes(aria(button)) && visible(button));
  const sendButton = (candidates = ariaButtons(document)) =>
    findAriaButton(candidates, CONTROL_LABELS.send) ||
    findAriaButton(candidates, ["傳送訊息", "Send message", "Send prompt"]);
  const sendReady = (button) =>
    !!button && visible(button) && button.isConnected !== false &&
    !button.disabled && button.getAttribute("aria-disabled") !== "true";

  const startStatusObserver = () => {
    let lastStatus = null;
    let pending = null;
    const update = () => {
      // Dot may keep a visible Send button even when its composer is empty.
      // Use the same control lookup as Explicit Submit, but only show Send
      // (blue) when the button is enabled; otherwise consider Voice or fallback.
      // Reuse only within this synchronous update. A later mutation or Submit
      // must observe the new DOM. Stop and Voice keep form-first priority.
      const form = composer()?.closest("form");
      const local = form && ariaButtons(form);
      const all = ariaButtons(document);
      const matchingAriaButton = (labels) =>
        (local && findAriaButton(local, labels)) || findAriaButton(all, labels);
      const status = matchingAriaButton(CONTROL_LABELS.stop) ? "working" :
        sendReady(sendButton(all)) ? "send" :
        matchingAriaButton(CONTROL_LABELS.voice) ? "voice" : "fallback";
      if (status === lastStatus) return;
      // Shared host bridge: WebView2 (Windows) or WKScriptMessageHandler
      // "gptWrapper" (macOS). Same JSON string payload on both.
      const webview = window.chrome?.webview ?? window.webkit?.messageHandlers?.gptWrapper;
      if (!webview?.postMessage) return;
      try {
        webview.postMessage(JSON.stringify({ kind: "gpt-wrapper-tab-status", status }));
        lastStatus = status;
      } catch (error) {
        console.debug("[gpt-wrapper] tab status delivery failed", error);
      }
    };
    // Rust requests a fresh snapshot after navigation in case the first message was missed.
    window.__GPT_WRAPPER__.reportStatus = () => {
      lastStatus = null;
      update();
    };
    const scheduleUpdate = () => {
      if (pending !== null) return;
      pending = setTimeout(() => {
        pending = null;
        update();
      }, 100);
    };
    const observer = new MutationObserver(scheduleUpdate);
    observer.observe(document.documentElement, {
      subtree: true,
      childList: true,
      attributes: true,
      attributeFilter: ["aria-label", "class", "style", "hidden", "disabled", "aria-disabled"],
    });
    update();
    window.addEventListener("pagehide", () => {
      if (state.timer !== null) {
        console.warn("[gpt-wrapper] Submit cancelled: page unloaded");
      }
      cancelTimer();
      observer.disconnect();
      if (pending !== null) clearTimeout(pending);
    }, { once: true });
  };

  const focusComposerAtEnd = (el) => {
    el.focus({ preventScroll: true });

    if (el instanceof HTMLTextAreaElement || el instanceof HTMLInputElement) {
      const end = el.value.length;
      el.setSelectionRange(end, end);
      return (
        document.activeElement === el &&
        el.selectionStart === end &&
        el.selectionEnd === end
      );
    }

    if (el.isContentEditable) {
      const selection = window.getSelection();
      if (!selection) return false;
      const range = document.createRange();
      range.selectNodeContents(el);
      range.collapse(false);
      selection.removeAllRanges();
      selection.addRange(range);
      return (
        document.activeElement === el &&
        selection.rangeCount === 1 &&
        selection.getRangeAt(0).collapsed &&
        el.contains(selection.getRangeAt(0).endContainer)
      );
    }

    return false;
  };

  window.__GPT_WRAPPER__ = {
    provider: "chatgpt",

    showRecoveryStatus(message) {
      let notice = document.getElementById("gpt-wrapper-ptt-recovery");
      if (!notice) {
        notice = document.createElement("div");
        notice.id = "gpt-wrapper-ptt-recovery";
        notice.setAttribute("role", "status");
        Object.assign(notice.style, {
          position: "fixed", right: "16px", bottom: "20px", zIndex: "2147483647",
          maxWidth: "360px", padding: "10px 14px", borderRadius: "9px",
          background: "#303030", color: "#fff", fontSize: "13px",
          boxShadow: "0 4px 18px #0005", pointerEvents: "none",
        });
        document.body?.append(notice);
      }
      notice.textContent = message;
      // Stale timers must not remove a newer warning.
      const version = Number(notice.dataset.version || 0) + 1;
      notice.dataset.version = String(version);
      setTimeout(() => {
        if (notice.isConnected && Number(notice.dataset.version) === version) notice.remove();
      }, 4500);
    },

    applyMessagePrefix(prefix) {
      if (prefix === "") return "success";
      const el = composer();
      if (!el || !(el instanceof HTMLElement) || !el.isConnected) return "not-ready";

      try {
        if (el instanceof HTMLTextAreaElement || el instanceof HTMLInputElement) {
          if (el.disabled || el.readOnly) return "not-ready";
          const prototype = el instanceof HTMLTextAreaElement
            ? HTMLTextAreaElement.prototype
            : HTMLInputElement.prototype;
          Object.getOwnPropertyDescriptor(prototype, "value").set.call(el, prefix);
        } else if (el.isContentEditable) {
          el.textContent = prefix;
        } else {
          return "not-ready";
        }
        el.dispatchEvent(new InputEvent("input", { bubbles: true, inputType: "insertText", data: prefix }));
        const actual = el.value ?? el.innerText ?? el.textContent ?? "";
        if (actual !== prefix) return "failure";
        return focusComposerAtEnd(el) ? "success" : "failure";
      } catch (error) {
        console.error("[gpt-wrapper] message prefix injection failed", error);
        return "failure";
      }
    },

    prepareStart() {
      state.activeSegment = true;
    },

    // The host verifies PTT Finish and controls auto-submit. If the native
    // Finish control itself sent the message, cancel any queued Submit.
    finishPttSegment(nativeSent = false) {
      state.activeSegment = false;
      if (nativeSent) {
        cancelTimer();
        console.info("[gpt-wrapper] native dictation Send handled by ChatGPT");
      }
    },

    cancelExplicitSend() {
      cancelTimer();
      state.activeSegment = false;
      console.warn("[gpt-wrapper] pending Submit cancelled");
    },

    requestExplicitSend() {
      if (state.timer !== null) {
        console.info("[gpt-wrapper] duplicate pending Submit request ignored");
        return "already-pending";
      }
      const started = Date.now();
      const generation = ++state.generation;
      console.info("[gpt-wrapper] Submit requested; delivery remains unconfirmed");

      const check = () => {
        if (generation !== state.generation) return;
        if (Date.now() - started >= 15000) {
          cancelTimer();
          console.warn("[gpt-wrapper] Submit timed out: Send unavailable; draft remains unsent");
          return;
        }
        // Wait only for the existing PTT lifecycle to finish and for the
        // provider's Send control to be enabled. No composer or transcript
        // inspection, text comparison, or arbitrary settling window.
        if (state.activeSegment) return;
        const send = sendButton();
        if (!sendReady(send)) return;
        cancelTimer();
        send.click();
        console.info("[gpt-wrapper] Send button clicked; delivery unconfirmed");
      };
      state.timer = setInterval(check, 100);
      check();
      return "requested";
    },

   };

  if (document.readyState === "loading") {
    document.addEventListener("DOMContentLoaded", startStatusObserver, { once: true });
  } else {
    startStatusObserver();
  }
})();
