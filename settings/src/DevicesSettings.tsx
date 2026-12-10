import { createSignal, onCleanup, onMount, For, Show } from "solid-js";
import { invoke } from "@tauri-apps/api/core";
import { audioBridgeView, copyBrew, type AudioBridge } from "./audioBridge";
import AudioBridgePanel from "./AudioBridgePanel";
import "./DevicesSettings.css";

type Stage = "search" | "securing" | "identify" | "transport" | "waiting_runtime" | "wifi" | "connecting" | "discovering" | "authenticating" | "preparing" | "committing" | "waiting_wifi_only" | "done" | "canceling" | "canceled" | "error" | "requires_reset";
type Target = { id: string; name: string };
type Network = { ssidHex: string; name: string; channel: number; auth: number; supported: boolean };
type Device = { transport: "wifi" | "ble"; gatt?: string; id: string; name: string; ssid: string; pair: string; selected: boolean; link: string; hostAuth: boolean; error?: string };
type DeviceError = { code: string; stage: string; reason: string; retryAction: string; needsPhysicalReset: boolean };
type BleProgress = { stage: string; attempts: number; elapsedMs: number; lastError?: string };
type Wizard = { bleProgress?: BleProgress; bleRuntime: boolean; transport: "wifi" | "ble"; id: string; revision: number; targetId?: string; stage: Stage; targets: Target[]; networks: Network[]; error?: DeviceError; needsPhysicalReset: boolean };
type Snapshot = { revision: number; receiver: string; audio: string; audioBridge?: AudioBridge; selectedId?: string; devices: Device[]; wizard?: Wizard; error?: string };
type Confirm = { title: string; description: string; confirmLabel: string; danger?: boolean; action: () => void };

const stepNames = ["BLE 搜尋", "實體確認", "連線方式", "Host 驗證", "配對完成"];
const stages: Record<Stage, string> = {
  search: "搜尋附近可配對的 ESP32", securing: "建立安全 BLE 連線", identify: "確認正確的 ESP32 裝置",
  transport: "選擇裝置連線方式", waiting_runtime: "重新連接 BLE 並驗證正式 runtime",
  wifi: "設定 ESP32 的 2.4 GHz Wi-Fi", connecting: "連接 Wi-Fi", discovering: "尋找電腦",
  authenticating: "驗證電腦", preparing: "儲存配對資料", committing: "確認雙端 COMMIT",
  waiting_wifi_only: "確認 BLE 已關閉", done: "ESP32 配對完成", canceling: "安全取消配對中",
  canceled: "已取消", error: "配對未完成", requires_reset: "需要實體重置裝置",
};
const bleRuntimeSteps: Record<string, string> = {
  awaiting_scan: "等待搜尋正式 BLE 服務", scanning: "搜尋正式 BLE 廣播",
  advertisement: "找到正式 BLE 廣播", connecting: "建立 BLE 連線",
  service: "找到正式 GATT 服務", characteristics: "確認控制與音訊特徵",
  control_subscribed: "已訂閱控制通知", audio_subscribed: "已訂閱音訊通知",
  session_active: "GATT 工作階段已啟用", control_frame: "收到已驗證的控制封包",
  authenticated: "Host 身分已驗證", version: "已驗證通訊協議版本",
  final_proof: "收到 FINALIZE 簽章證明", idle_state: "收到有效的閒置心跳",
};
const bleRuntimeErrors: Record<string, string> = {
  ble_runtime_discovery_timeout: "找不到裝置的正式 BLE 廣播",
  ble_runtime_gatt_failed: "無法啟用 GATT 服務或完成通知訂閱",
  ble_runtime_auth_timeout: "正式 BLE 連線未完成 Host 或協議驗證",
  ble_runtime_final_proof_timeout: "未收到符合本次交易的 FINALIZE 簽章證明",
  ble_runtime_idle_state_timeout: "缺少新鮮的閒置心跳",
  ble_runtime_completion_timeout: "正式連線未滿足配對完成條件",
};
function errorText(reason?: string | DeviceError) {
  if (!reason) return "";
  if (typeof reason === "string") return reason;
  if (bleRuntimeErrors[reason.reason]) return bleRuntimeErrors[reason.reason] + "（" + reason.reason + "）。";
  if (reason.code === "E09") return "E09：找不到電腦，可重新搜尋。";
  if (reason.code === "E08") return "E08：Wi-Fi 連線失敗（" + reason.stage + " / " + reason.reason + "），請確認網路及密碼。";
  if (reason.code === "E12") return "E12：Host 驗證失敗（" + reason.stage + " / " + reason.reason + "）。";
  if (reason.code === "E07") return "E07：實體確認逾時，可重新確認。";
  return reason.code + " / " + reason.stage + " / " + reason.reason;
}
function wizardStep(stage: Stage): number {
  if (stage === "search" || stage === "securing") return 0;
  if (stage === "identify") return 1;
  if (stage === "wifi" || stage === "transport") return 2;
  if (stage === "done") return 4;
  return 3;
}
function progressState(stage: Stage, index: number, error?: DeviceError): "done" | "running" | "failed" | "pending" {
  const mapping: Partial<Record<Stage, number>> = {
    connecting: 0, discovering: 1, authenticating: 2, preparing: 3, committing: 3, waiting_wifi_only: 3, waiting_runtime: 3, done: 4,
  };
  const current = mapping[stage];
  if (current !== undefined) return current > index ? "done" : current === index ? "running" : "pending";
  if (stage === "error" || stage === "requires_reset") {
    const hint = (error?.stage ?? "").toLowerCase();
    const failed = hint.includes("wifi") || hint.includes("connect") ? 0 :
      hint.includes("discov") || hint.includes("host_search") ? 1 :
      hint.includes("auth") || hint.includes("verify") ? 2 : 3;
    return failed > index ? "done" : failed === index ? "failed" : "pending";
  }
  return "pending";
}

export default function DevicesSettings() {
  const [snapshot, setSnapshot] = createSignal<Snapshot>();
  const [busy, setBusy] = createSignal(false);
  const [audioPending, setAudioPending] = createSignal(false);
  const [audioFailed, setAudioFailed] = createSignal(false);
  const [copyMessage, setCopyMessage] = createSignal("");
  const bridge = () => audioBridgeView(snapshot()?.audioBridge, audioPending(), audioFailed());
  const [opening, setOpening] = createSignal(false);
  const [message, setMessage] = createSignal("");
  const [chosenTarget, setChosenTarget] = createSignal("");
  const [transport, setTransport] = createSignal<"ble" | "wifi">("ble");
  const [network, setNetwork] = createSignal("");
  const [ssid, setSsid] = createSignal("");
  const [password, setPassword] = createSignal("");
  const [consent, setConsent] = createSignal(false);
  const [readConsent, setReadConsent] = createSignal(false);
  const [confirm, setConfirm] = createSignal<Confirm | null>(null);
  let mounted = true, polling = false, requestEpoch = 0;
  const wizard = () => snapshot()?.wizard;
  const isAudioReady = () => bridge().status === "ready";
  const isReceiverReady = () => snapshot()?.receiver === "Ready";
  const isOpen = () => !!wizard() && wizard()?.stage !== "canceled";
  // Platforms without an ESP32 backend report unsupported_platform and
  // the page must not offer pairing, receiver retries or fake device states.
  const unsupported = () => snapshot()?.receiver === "unsupported_platform" || snapshot()?.audioBridge?.platform === "unsupported";
  const refresh = async () => {
    if (polling || busy()) return;
    polling = true;
    const epoch = requestEpoch;
    try { const next = await invoke<Snapshot>("devices_snapshot"); if (mounted && epoch === requestEpoch) { setSnapshot(next); setAudioFailed(!next.audioBridge); } }
    catch (error) { if (mounted && epoch === requestEpoch) { setMessage(String(error)); setAudioFailed(true); } }
    finally { polling = false; }
  };
  onMount(() => {
    let timer: ReturnType<typeof setInterval> | undefined;
    void refresh().then(() => {
      if (unsupported()) return;
      void act("recheck_audio", { automatic: true });
      if (mounted) timer = setInterval(() => void refresh(), 500);
    });
    const onKey = (event: KeyboardEvent) => {
      if (event.key !== "Escape") return;
      if (confirm()) { setConfirm(null); event.stopPropagation(); }
      else if (isOpen() && !busy()) { void dismissWizard(); event.stopPropagation(); }
    };
    document.addEventListener("keydown", onKey);
    onCleanup(() => { mounted = false; if (timer !== undefined) clearInterval(timer); document.removeEventListener("keydown", onKey); setPassword(""); });
  });
  const act = async (op: string, args: Record<string, unknown> = {}): Promise<Snapshot | undefined> => {
    if (busy() || !snapshot()) return;
    requestEpoch += 1;
    setBusy(true); setMessage("");
    if (op === "recheck_audio") { setAudioPending(true); setAudioFailed(false); setCopyMessage(""); }
    try {
      const next = await invoke<Snapshot>("devices_action", {
        action: { op, args, wizardId: wizard()?.id ?? null, expectedRevision: snapshot()!.revision },
      });
      if (mounted) { setSnapshot(next); setAudioFailed(!next.audioBridge); }
      if (op === "choose" || op === "add") setTransport("ble");
      if (["cancel", "retry", "add", "later", "reset_done"].includes(op)) {
        setPassword(""); setConsent(false); setReadConsent(false); setNetwork(""); setSsid(""); setChosenTarget("");
      }
      return next;
    } catch (error) {
      if (op === "recheck_audio") setAudioFailed(true);
      if (mounted) setMessage(errorText(String(error)));
    } finally { setAudioPending(false); setBusy(false); void refresh(); }
  };
  const addDevice = async () => {
    setChosenTarget(""); setOpening(true);
    try { await act("add"); }
    finally { setOpening(false); }
  };
  const dismissWizard = async () => {
    if (busy()) return;
    if (wizard()?.stage === "done") await act("later");
    else await act("cancel");
  };
  const activate = async (id: string) => {
    const next = await act("select", { id });
    if (next?.wizard?.stage === "done") await act("later");
  };
  const configure = () => {
    const selected = wizard()?.networks.find(n => n.ssidHex === network());
    const args = { ...(selected ? { ssidHex: selected.ssidHex } : { ssid: ssid() }), password: password(), consent: consent() };
    setPassword("");
    void act("configure_wifi", args);
  };
  const hostWifi = async (readPassword: boolean) => {
    if (!wizard() || busy() || !snapshot()) return;
    const selected = wizard()?.networks.find(n => n.ssidHex === network());
    const ssidHex = selected?.ssidHex ?? Array.from(new TextEncoder().encode(ssid()), b => b.toString(16).padStart(2, "0")).join("");
    setBusy(true); setMessage("");
    try {
      const result = await invoke<{ password?: string; name?: string } | null>("devices_wifi", {
        wizardId: wizard()!.id, expectedRevision: snapshot()!.revision,
        consent: readPassword && readConsent(), ssidHex: readPassword ? ssidHex : null,
      });
      if (readPassword) setPassword(result?.password ?? "");
      else if (result?.name) {
        setNetwork(""); setSsid(result.name);
        setMessage("已填入電腦目前的網路，請確認 ESP32 可使用對應的 2.4 GHz 網路。");
      } else setMessage("沒有可推薦的 Wi-Fi，請選擇 ESP32 掃描結果或手動輸入。");
    } catch { setMessage(readPassword ? "無法讀取已存密碼，請手動輸入。" : "無法讀取目前網路，請手動選擇。"); }
    finally { setBusy(false); }
  };
  const wifiValid = () => consent() && (network() ? true : !!ssid().trim() && new TextEncoder().encode(ssid()).length <= 32);
  const retryText = () => wizard()?.error?.code === "E09" ? "重新搜尋" :
    wizard()?.error?.code === "E07" ? "重新確認" :
    wizard()?.error?.code === "E08" ? "重新填寫 Wi-Fi" : "建立新連線重試";
  const requestConfirm = (data: Confirm) => setConfirm(() => data);
  const deviceResetHint = "不能從 Settings 直接覆寫已配對裝置的連線方式。請在 ESP32 上同時按住 PTT 與 Submit 5 秒，清除裝置端 Wi-Fi 與 Host 設定，進入 BLE 安全設定後再使用 Add Device。";

  const unsupportedPanel = <div class="devices-page" data-devices-unsupported="">
    <header class="devices-header">
      <div>
        <div class="devices-eyebrow">DEVICE MANAGEMENT</div>
        <h1>Devices</h1>
        <p class="devices-sub">ESP32 無線 PTT 裝置</p>
      </div>
    </header>
    <div class="devices-callout warning" role="status">
      <strong>此平台尚未支援 ESP32 裝置（unsupported_platform）。</strong>
      請使用鍵盤快捷鍵進行 PTT 聽寫與送出。
    </div>
  </div>;

  return <Show when={!unsupported()} fallback={unsupportedPanel}><div class="devices-page">
    <header class="devices-header">
      <div>
        <div class="devices-eyebrow">DEVICE MANAGEMENT</div>
        <h1>Devices</h1>
        <p class="devices-sub">管理已配對的 ESP32 無線 PTT 裝置與音訊橋接狀態。</p>
      </div>
      <button class="devices-btn primary" disabled={busy() || !snapshot() || (isOpen() && wizard()?.stage !== "done")} onClick={addDevice}>＋ Add Device</button>
    </header>

    <div class="devices-info"><strong>同一時間只有一台 ESP32 可以啟用。</strong> 選取裝置不代表立即開始收音；必須通過 Host 身分驗證與 Audio Ready。斷線不會自動切換到其他 ESP32。</div>
    <Show when={message()}><div class="devices-callout error" role="alert">{message()}</div></Show>
    <Show when={snapshot()?.error}><div class="devices-callout error" role="alert">{snapshot()?.error}</div></Show>
    <Show when={!isReceiverReady()}><div class="devices-callout warning">Receiver：{snapshot()?.receiver ?? "檢查中"}。<button class="devices-btn sm" disabled={busy()} onClick={() => void act("retry_receiver")}>重試 Receiver</button></div></Show>

    <div class="devices-section-title"><h2>ESP32 Wireless PTT</h2><small>{snapshot()?.devices.length ?? 0} 台裝置</small></div>
    <Show when={snapshot()?.devices.length} fallback={<Show when={snapshot()} fallback={<div class="devices-card devices-empty">正在載入裝置…</div>}>
      <div class="devices-card devices-empty">
        <div class="devices-empty-icon">⌁</div>
        <h3>尚未配對 ESP32</h3>
        <p class="devices-sub">新增裝置後，選擇 Bluetooth (BLE) 或 Wi-Fi，完成 Host 驗證。</p>
        <button class="devices-btn primary" disabled={busy() || !snapshot()} onClick={addDevice}>＋ Add Device</button>
      </div>
    </Show>}>
      <For each={snapshot()?.devices}>{device => {
        const connected = () => device.link === "Online" && device.hostAuth;
        const usable = () => device.selected && device.pair === "Paired" && connected() && isAudioReady();
        return <article class="devices-card devices-device" classList={{ selected: device.selected }}>
          <div class="devices-device-top">
            <div class="devices-device-icon" aria-hidden="true">⌁</div>
            <div class="devices-device-name">
              <div class="devices-device-title">{device.name} <Show when={device.selected}><span class="devices-badge ok">啟用中</span></Show></div>
              <div class="devices-device-meta">ESP32 無線 PTT · ID #{device.id.slice(-6)}</div>
            </div>
            <div class="devices-device-actions">
              <Show when={!device.selected}><button class="devices-btn sm soft" disabled={busy() || device.pair !== "Paired"} onClick={() => requestConfirm({
                title: "啟用 " + device.name,
                description: "切換啟用裝置時會先安全停止現有 ESP32 聽寫並保留已輸入草稿，不會自動送出。若新裝置尚未 Ready，仍可選定，但不能開始收音。",
                confirmLabel: "設為啟用", action: () => void activate(device.id),
              })}>設為啟用</button></Show>
              <Show when={device.selected}><button class="devices-btn sm" disabled={busy()} onClick={() => void act("disable")}>停用</button></Show>
              <button class="devices-btn sm" disabled={busy()} onClick={() => requestConfirm({
                title: "更換連線方式", description: deviceResetHint, confirmLabel: "知道了", action: () => {},
              })}>更換連線方式</button>
              <button class="devices-btn sm" disabled={busy()} onClick={() => {
                const name = window.prompt("裝置名稱", device.name)?.trim();
                if (name && name !== device.name) void act("rename", { id: device.id, name });
              }}>改名</button>
              <button class="devices-btn sm danger" disabled={busy()} onClick={() => requestConfirm({
                title: "Forget " + device.name + "？",
                description: "這只會刪除此使用者的本機配對紀錄，不會清除 ESP32 本體的 Host 綁定。重新配對前，請在 ESP32 上同按 PTT 與 Submit 5 秒重置。",
                confirmLabel: "Forget", danger: true, action: () => void act("forget", { id: device.id, confirmed: true }),
              })}>Forget</button>
            </div>
          </div>
          <div class="devices-details">
            <span>Transport <b>{device.transport === "ble" ? "Bluetooth (BLE)" : "Wi-Fi"}</b></span>
            <Show when={device.transport !== "ble"}><span>SSID <b>{device.ssid || "未設定"}</b></span></Show>
            <Show when={device.transport === "ble" && device.gatt}><span>BLE <b>{device.gatt}</b></span></Show>
            <span>連線 <span class="devices-badge" classList={{ ok: connected(), off: !connected() }}>● {connected() ? "已驗證" : "離線／待驗證"}</span></span>
            <span>音訊 <span class="devices-badge" classList={{ ok: connected() && isAudioReady(), warn: connected() && !isAudioReady(), off: !connected() }}>● {!connected() ? "Unavailable" : isAudioReady() ? "Audio Ready" : "Audio Error"}</span></span>
            <span>PTT <b>{usable() ? "可使用" : "已停用"}</b></span>
            <Show when={device.pair !== "Paired"}><span class="devices-badge warn">配對未完成／已隔離</span></Show>
          </div>
          <Show when={device.error}><div class="devices-callout error" role="alert">{device.error}</div></Show>
        </article>;
      }}</For>
    </Show>
    <p class="devices-section-foot">更換連線方式 需要在 ESP32 上同時長按 PTT＋Submit 5 秒，重新啟動 BLE 安全設定，再選擇連線方式。</p>

    <AudioBridgePanel view={bridge()} copyMessage={copyMessage()}
      retryDisabled={busy() || audioPending() || bridge().status === "checking" && !!snapshot() && !audioFailed()}
      onRetry={() => snapshot() ? void act("recheck_audio") : void refresh()}
      onDownload={() => void invoke("open_audio_bridge_download", { url: bridge().url }).catch(() => setMessage("無法開啟官方下載頁，請稍後重試。"))}
      onCopy={async () => setCopyMessage(await copyBrew(text => navigator.clipboard.writeText(text)))} />
    <p class="devices-note">BLE Security-1 使用此原型專案的共用 PoP；此設定不提供量產級防冒名保證。若韌體或配對資料故障，請使用 USB / Arduino 修復相容韌體（保留 NVS，勿執行 Erase All Flash），必要時再雙鍵重置重新配對。{bridge().footer}</p>

    <Show when={opening() && !isOpen()}><div class="devices-overlay" role="status"><div class="devices-modal devices-loading-modal">正在搜尋附近的 ESP32，請確認裝置正在 BLE 配網模式…</div></div></Show>
    <Show when={isOpen()}>
      <div class="devices-overlay" role="presentation">
        <section class="devices-modal" role="dialog" aria-modal="true" aria-labelledby="devices-wizard-title" aria-busy={busy()}>
          <header class="devices-modal-head">
            <div><div class="devices-eyebrow">ADD ESP32 DEVICE</div><h2 id="devices-wizard-title">{wizard()?.stage === "done" ? "ESP32 配對完成" : "新增無線 PTT 裝置"}</h2><p class="devices-sub">步驟 {wizardStep(wizard()!.stage) + 1} / 5 · {stepNames[wizardStep(wizard()!.stage)]}</p></div>
            <button class="devices-btn sm" aria-label="關閉配對流程" disabled={busy() || wizard()?.stage === "canceling"} onClick={() => void dismissWizard()}>✕</button>
          </header>
          <div class="devices-steps"><For each={stepNames}>{(label, index) => <div class="devices-step" classList={{ current: index() === wizardStep(wizard()!.stage), done: index() < wizardStep(wizard()!.stage) }} aria-current={index() === wizardStep(wizard()!.stage) ? "step" : undefined}><i>{index() < wizardStep(wizard()!.stage) ? "✓" : index() + 1}</i><span>{label}</span></div>}</For></div>
          <div class="devices-modal-body">
            <h3>{stages[wizard()!.stage]}</h3>
            <Show when={wizard()?.targetId}><p class="devices-sub">選定裝置：#{wizard()?.targetId?.slice(-6)}</p></Show>
            <Show when={message()}><div class="devices-callout error" role="alert">{message()}</div></Show>
            <Show when={wizard()?.error}><div class="devices-callout error" role="alert">{errorText(wizard()?.error)}</div></Show>
            <Show when={wizard()?.stage === "search"}>
              <p class="devices-sub">僅列出目前處於 BLE 配網廣播狀態的裝置。請確認 ESP32 已通電。</p>
              <div class="devices-options"><For each={wizard()?.targets}>{target => <label class="devices-option" classList={{ chosen: chosenTarget() === target.id }}><input type="radio" name="devices-target" checked={chosenTarget() === target.id} onChange={() => setChosenTarget(target.id)} /><div><strong>{target.name}</strong><div class="devices-option-sub">唯一識別尾碼 #{target.id.slice(-6)} · BLE 可搜尋</div></div></label>}</For></div>
              <Show when={!wizard()?.targets.length}><div class="devices-callout">尚未搜尋到裝置，請確認電腦的藍牙已開啟，並讓 ESP32 進入 BLE 配網模式。</div></Show>
              <button class="devices-btn" disabled={busy()} onClick={() => void act("scan")}>↻ 重新搜尋</button>
            </Show>
            <Show when={wizard()?.stage === "securing"}><div class="devices-holdbox"><div class="devices-hold-symbol">◎</div><p>正在建立加密 BLE 連線，請保持裝置通電。</p></div></Show>
            <Show when={wizard()?.stage === "identify"}>
              <p class="devices-sub">確認選定 ESP32 的 LED 正在閃爍。先放開兩鍵，再於 30 秒內在實體裝置短按並放開 PTT。</p>
              <div class="devices-holdbox"><div class="devices-hold-symbol">◎</div><h3>等待實體確認</h3><p class="devices-sub">這次 PTT 不會開始 ChatGPT / Claude 聽寫或收音；確認結果會自動更新。</p><button class="devices-btn" disabled={busy()} onClick={() => void act("identify")}>重新讓 LED 閃爍</button></div>
            </Show>
            <Show when={wizard()?.stage === "transport"}>
              <p class="devices-sub">已完成安全連線與實體確認。每台裝置只使用一種連線方式；變更需實體重置後重新配對。</p>
              <div class="devices-options">
                <label class="devices-option" classList={{ chosen: transport() === "ble" }}><input type="radio" name="runtime-transport" checked={transport() === "ble"} onChange={() => setTransport("ble")} /><div><strong>Bluetooth (BLE)</strong><div class="devices-option-sub">不需 Wi-Fi、路由器或網際網路即可連接本機。ChatGPT / Claude 仍需要網際網路。</div></div></label>
                <label class="devices-option" classList={{ chosen: transport() === "wifi" }}><input type="radio" name="runtime-transport" checked={transport() === "wifi"} onChange={() => setTransport("wifi")} /><div><strong>Wi-Fi</strong><div class="devices-option-sub">沿用 2.4 GHz Wi-Fi 配對與音訊傳輸。</div></div></label>
              </div>
            </Show>
            <Show when={wizard()?.stage === "wifi"}>
              <Show when={!wizard()?.bleRuntime}><p class="devices-sub">此韌體僅支援 Wi-Fi；使用 BLE runtime 需要升級韌體。</p></Show>
              <p class="devices-sub">電腦可連接 5 GHz 或乙太網路。請為 ESP32 選擇能與這台電腦互通的 2.4 GHz 網路。</p>
              <div class="devices-inline-actions devices-wifi-tools">
                <button class="devices-btn" disabled={busy()} onClick={() => void act("scan_wifi")}>↻ 掃描 2.4 GHz 網路</button>
                <button class="devices-btn" disabled={busy()} onClick={() => void hostWifi(false)}>使用電腦目前的網路作為候選</button>
              </div>
              <div class="devices-field"><label for="devices-wifi">Wi-Fi 網路</label><select id="devices-wifi" value={network()} onChange={e => { setNetwork(e.currentTarget.value); setPassword(""); }}><option value="">手動輸入／隱藏 SSID</option><For each={wizard()?.networks}>{n => <option value={n.ssidHex} disabled={!n.supported}>{n.name} · CH{n.channel}{n.supported ? "" : "（不支援的安全型態）"}</option>}</For></select><div class="devices-hint">網路清單由 ESP32 的 2.4 GHz Scan 提供。</div></div>
              <Show when={!network()}><div class="devices-field"><label for="devices-ssid">SSID</label><input id="devices-ssid" maxlength={32} autocomplete="off" value={ssid()} onInput={e => setSsid(e.currentTarget.value)} /></div></Show>
              <div class="devices-field"><label for="devices-password">Wi-Fi 密碼</label><input id="devices-password" type="password" autocomplete="off" maxlength={64} value={password()} onInput={e => setPassword(e.currentTarget.value)} /></div>
              <label class="devices-check"><input type="checkbox" checked={readConsent()} onChange={e => setReadConsent(e.currentTarget.checked)} />同意本次嘗試讀取電腦已儲存的 Wi-Fi 密碼</label>
              <button class="devices-btn" disabled={busy() || !readConsent() || !(network() || ssid())} onClick={() => void hostWifi(true)}>嘗試讀取已存密碼</button>
              <label class="devices-check"><input type="checkbox" checked={consent()} onChange={e => setConsent(e.currentTarget.checked)} />同意將本次 Wi-Fi 設定透過加密 BLE 傳送給選定裝置</label>
            </Show>
            <Show when={["connecting", "discovering", "authenticating", "preparing", "committing", "waiting_wifi_only", "waiting_runtime", "error", "requires_reset", "canceling"].includes(wizard()?.stage ?? "")}>
              <p class="devices-sub">連線方式、Host 身分驗證與金鑰提交由實際裝置回報；雙端確認前不會宣告配對成功。</p>
              <Show when={wizard()?.bleProgress}>{progress => (
                <div class="devices-callout" classList={{ warning: wizard()?.needsPhysicalReset }}>
                  <div>{bleRuntimeSteps[progress().stage] ?? progress().stage} · 已嘗試 {progress().attempts} 次 · {Math.floor(progress().elapsedMs / 1000)} 秒</div>
                  <Show when={progress().lastError}>{reason => <div>最近一次問題：{reason()}</div>}</Show>
                </div>
              )}</Show>
              <div class="devices-progress"><For each={[wizard()?.transport === "ble" ? "BLE Runtime" : "Wi-Fi Connecting", "Host Discovery", "Authentication", "COMMIT"]}>{(label, index) => {
                const state = () => progressState(wizard()!.stage, index(), wizard()?.error);
                return <div class="devices-progress-item" classList={{ done: state() === "done", running: state() === "running", failed: state() === "failed" }}><span class="devices-progress-number">{state() === "done" ? "✓" : state() === "failed" ? "!" : index() + 1}</span><b>{label}</b><span class="devices-progress-state">{state() === "done" ? "完成" : state() === "running" ? "進行中" : state() === "failed" ? "錯誤" : "等待中"}</span></div>;
              }}</For></div>
              <Show when={wizard()?.stage === "error" && !wizard()?.needsPhysicalReset}><button class="devices-btn primary" disabled={busy()} onClick={() => void act(wizard()?.error?.code === "E07" ? "identify" : "retry")}>{retryText()}</button></Show>
              <Show when={wizard()?.needsPhysicalReset}><div class="devices-callout warning">請同按 ESP32 的 PTT 與 Submit 5 秒。確認裝置重置後按下方按鈕，忘記這筆未完成的配對並重新新增。</div><button class="devices-btn primary" disabled={busy()} onClick={() => void act("reset_done", { confirmed: true })}>已完成實體重置，重新新增</button></Show>
            </Show>
            <Show when={wizard()?.stage === "done"}>
              <div class="devices-success"><div class="devices-success-symbol">✓</div><h3>ESP32 配對完成</h3><p class="devices-sub">雙端 COMMIT、正式連線與 Host 證據已確認，現在可選擇是否啟用。</p></div>
              <div class="devices-callout" classList={{ warning: !isAudioReady() }}>{bridge().pairing}</div>
            </Show>
          </div>
          <footer class="devices-modal-footer">
            <div><Show when={wizard()?.stage === "identify" || wizard()?.stage === "transport" || wizard()?.stage === "wifi"}><button class="devices-btn" disabled={busy()} onClick={() => void act("back")}>返回</button></Show></div>
            <div class="devices-inline-actions">
              <Show when={wizard()?.stage !== "done"}><button class="devices-btn" disabled={busy() || wizard()?.stage === "canceling"} onClick={() => void dismissWizard()}>取消</button></Show>
              <Show when={wizard()?.stage === "search"}><button class="devices-btn primary" disabled={busy() || !wizard()?.targets.some(t => t.id === chosenTarget())} onClick={() => void act("choose", { id: chosenTarget() })}>下一步 →</button></Show>
              <Show when={wizard()?.stage === "transport"}><button class="devices-btn primary" disabled={busy()} onClick={() => void act(transport() === "ble" ? "configure_ble" : "transport_wifi")}>{transport() === "ble" ? "連線並配對" : "設定 Wi-Fi"} →</button></Show>
              <Show when={wizard()?.stage === "wifi"}><button class="devices-btn primary" disabled={busy() || !wifiValid()} onClick={configure}>連線並配對 →</button></Show>
              <Show when={wizard()?.stage === "done"}>
                <button class="devices-btn" disabled={busy()} onClick={() => void act("later")}>稍後啟用</button>
                <button class="devices-btn primary" disabled={busy() || !wizard()?.targetId} onClick={() => void activate(wizard()!.targetId!)}>啟用此裝置</button>
              </Show>
            </div>
          </footer>
        </section>
      </div>
    </Show>
    <Show when={confirm()}><div class="devices-overlay confirm-overlay" role="presentation">
      <section class="devices-modal devices-confirm-modal" role="dialog" aria-modal="true" aria-labelledby="devices-confirm-title">
        <header class="devices-modal-head"><h2 id="devices-confirm-title">{confirm()!.title}</h2></header>
        <div class="devices-modal-body"><p>{confirm()!.description}</p></div>
        <footer class="devices-modal-footer"><button class="devices-btn" onClick={() => setConfirm(null)}>返回</button><button class="devices-btn" classList={{ danger: confirm()?.danger, primary: !confirm()?.danger }} onClick={() => { const action = confirm()?.action; setConfirm(null); action?.(); }}>{confirm()!.confirmLabel}</button></footer>
      </section>
    </div></Show>
  </div></Show>;
}
