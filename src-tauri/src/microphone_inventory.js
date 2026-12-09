// Settings lists devices in their own provider origin. Capture is only used
// for the explicit permission probe, with the stream live during enumeration.
(() => {
  const PINNED = /*GPT_WRAPPER_PROVIDER*/null;
  const HOST_TOKEN = /*GPT_WRAPPER_MIC_TOKEN*/null;
  const HOSTS = { chatgpt: ["chatgpt.com", "chat.openai.com"], claude: ["claude.ai"] };
  const providerId = Object.keys(HOSTS).find((id) => HOSTS[id].includes(location.hostname));
  if (window.top !== window ||
      location.protocol !== "https:" || !providerId ||
      (PINNED !== null && PINNED !== providerId) ||
      window.__GPT_WRAPPER_MIC_INVENTORY__) return;

  const media = navigator.mediaDevices;
  // This script is installed before microphone_route.js. The probe must never
  // be classified by the provider's Dictation/Voice capture wrapper.
  const nativeCapture = media?.getUserMedia;
  let access = null;
  let grantedInDocument = false;
  const post = (payload) => {
    try {
      (window.chrome?.webview ?? window.webkit?.messageHandlers?.gptWrapper)?.postMessage(JSON.stringify({
        kind: "gpt-wrapper-microphone-inventory", ...payload,
      }));
    } catch { /* A closed tab needs no reply. */ }
  };
  const stop = (stream) => {
    for (const track of stream?.getTracks?.() || []) {
      try { track.stop(); } catch { /* stop remaining tracks */ }
    }
  };
  const cancel = (id) => {
    if (!access || (id && id !== access.id)) return;
    const probe = access;
    probe.cancelled = true;
    if (probe.stream) {
      stop(probe.stream);
      probe.stream = null;
      access = null;
      probe.replied = true;
      post({ requestId: probe.id, error: "AbortError" });
    }
  };

  const inventory = {
    query(id, origin) { return list(id, false, origin); },
    requestAccess(id, origin, token = null) {
      if (token === HOST_TOKEN) return list(id, true, origin);
    },
    cancelAccess(id, token = null) {
      if (token === HOST_TOKEN) cancel(id);
    },
    accessPending: () => access !== null,
  };
  if (HOST_TOKEN) Object.defineProperty(window, "__GPT_WRAPPER_MIC_INVENTORY__", { value: Object.freeze(inventory) });
  else window.__GPT_WRAPPER_MIC_INVENTORY__ = inventory;
  window.addEventListener?.("pagehide", () => cancel());

  async function list(requestId, requestAccess, origin) {
    if (typeof requestId !== "string" || !requestId || requestId.length > 100) return;
    if (origin && origin !== location.origin) return;
    if (!media?.enumerateDevices || (requestAccess && typeof nativeCapture !== "function")) {
      post({ requestId, error: "NotSupportedError" });
      return;
    }
    if (requestAccess && (access || window.__GPT_WRAPPER_MIC_ROUTE__?.hasDictationLease?.())) {
      post({ requestId, error: "Busy" });
      return;
    }
    const probe = requestAccess ? { id: requestId, stream: null, cancelled: false } : null;
    if (probe) access = probe;
    let result;
    try {
      if (probe) {
        probe.stream = await Reflect.apply(nativeCapture, media, [{ audio: true }]);
        if (!probe.cancelled) grantedInDocument = true;
      }
      if (!probe?.cancelled) {
        const denied = !probe && await microphoneDenied();
        if (denied) grantedInDocument = false;
        const raw = (await media.enumerateDevices()).filter(device => device.kind === "audioinput");
        const pseudo = (id) => id === "default" || id === "communications";
        const devices = raw.filter(device => device.deviceId && !pseudo(device.deviceId)).map(device => ({
          deviceId: device.deviceId,
          groupId: device.groupId || "",
          label: device.label || "",
        }));
        result = {
          devices,
          counts: {
            raw: raw.length,
            missingIds: raw.filter(device => !device.deviceId).length,
            pseudo: raw.filter(device => pseudo(device.deviceId)).length,
            unnamed: raw.filter(device => !device.label?.trim()).length,
          },
          permission: denied ? "denied" : grantedInDocument ? "granted" : "unknown",
        };
      }
    } catch (error) {
      const known = ["NotAllowedError", "SecurityError", "NotFoundError", "NotReadableError", "AbortError", "NotSupportedError"];
      const name = known.includes(error?.name) ? error.name : "UnknownError";
      if (name === "NotAllowedError" || name === "SecurityError") grantedInDocument = false;
      result = { error: name };
    } finally {
      if (probe) {
        stop(probe.stream);
        if (access === probe) access = null;
      }
      if (!probe?.replied) post({ requestId, ...(probe?.cancelled ? { error: "AbortError" } : result) });
    }
  }

  async function microphoneDenied() {
    try {
      return (await navigator.permissions?.query({ name: "microphone" }))?.state === "denied";
    } catch { return false; }
  }
})();
