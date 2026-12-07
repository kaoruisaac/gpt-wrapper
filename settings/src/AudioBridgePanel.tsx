import { Show } from "solid-js";
import { BREW_COMMAND, type audioBridgeView } from "./audioBridge";

type Props = {
  view: ReturnType<typeof audioBridgeView>;
  retryDisabled: boolean;
  copyMessage: string;
  onRetry: () => void;
  onDownload: () => void;
  onCopy: () => void;
};

export default function AudioBridgePanel(props: Props) {
  return <>
    <div class="devices-section-title"><h2>Audio Bridge</h2><small>{props.view.name} · 由使用者自行安裝</small></div>
    <section class="devices-card devices-bridge" aria-label="Audio Bridge" aria-busy={props.view.status === "checking"}>
      <div class="devices-bridge-head">
        <div><h3>{props.view.name}</h3><p class="devices-sub">ESP32 PTT 聽寫使用此虛擬音訊裝置；一般麥克風與 Voice Mode 保留原有設定。</p></div>
        <span class="devices-badge" classList={{ ok: props.view.status === "ready", warn: props.view.status !== "ready" }}>{props.view.title}</span>
      </div>
      <div class="devices-bridge-content">
        <div role="status" aria-live="polite"><b>{props.view.title}</b><p class="devices-sub">{props.view.hint}</p><Show when={props.view.status === "error" && props.view.reason}><code class="devices-audio-reason">{props.view.reason}</code></Show></div>
        <div class="devices-inline-actions">
          <button class="devices-btn" disabled={props.retryDisabled} onClick={props.onRetry}>重新檢查</button>
          <Show when={props.view.showDownload}><button class="devices-btn primary" onClick={props.onDownload}>官方下載頁 ↗</button></Show>
        </div>
      </div>
      <Show when={props.view.showBrew}><div class="devices-brew"><p>可選用 Homebrew 安裝；未安裝 Homebrew 可直接使用官方下載。</p><code tabindex="0">{BREW_COMMAND}</code><button class="devices-btn" onClick={props.onCopy}>複製指令</button><p role="status">{props.copyMessage}</p></div></Show>
      <Show when={props.view.status !== "ready"}><p class="devices-section-foot">Audio 未就緒只停用 ESP32 聽寫；已驗證裝置的獨立 Submit 仍可使用。</p></Show>
    </section>
  </>;
}
