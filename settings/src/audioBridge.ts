export type AudioBridge = { platform: "windows" | "macos" | "unsupported"; driver: "vb-cable" | "blackhole-2ch" | null; status: "checking" | "not_installed" | "ready" | "error"; reason: string | null };
export const BREW_COMMAND = "brew install --cask blackhole-2ch";
const drivers = {
  windows: { driver: "vb-cable", name: "VB-CABLE", capture: "CABLE Output", url: "https://vb-audio.com/Cable/" },
  macos: { driver: "blackhole-2ch", name: "BlackHole 2ch", capture: "BlackHole 2ch", url: "https://existential.audio/blackhole/" },
} as const;

export function audioBridgeView(metadata?: AudioBridge, pending = false, failed = false) {
  const config = metadata?.platform === "windows" || metadata?.platform === "macos" ? drivers[metadata.platform] : undefined;
  const valid = !!metadata && !!config && metadata.driver === config.driver &&
    ["checking", "not_installed", "ready", "error"].includes(metadata.status);
  const status = failed ? "error" : pending ? "checking" : !metadata ? "checking" : valid ? metadata.status : "error";
  const reason = failed ? "snapshot_failed" : !metadata && !pending ? null : !valid && metadata ? "metadata_invalid" : metadata?.reason;
  const title = { checking: "正在檢查音訊橋接", not_installed: "尚未安裝", ready: "Audio Ready · 虛擬麥克風已就緒", error: "音訊橋接異常" }[status];
  let hint = "請重新檢查；若問題持續，依官方說明確認驅動程式與音訊裝置。";
  if (reason?.includes("ambiguous")) hint = "偵測到重複或無法唯一辨識的端點，請確認只保留可唯一辨識的虛擬音訊裝置後重新檢查。";
  else if (reason?.includes("missing") || reason?.includes("incomplete") || reason?.includes("unavailable") && !reason.includes("48khz")) hint = "虛擬音訊端點不完整，請依官方說明檢查驅動安裝並確認輸入與輸出端點，再重新檢查。";
  else if (reason === "native_retire_failed") hint = "舊音訊串流未能停止或釋放，ESP32 聽寫已停用。請重新檢查，若仍失敗請重新啟動應用程式。";
  else if (reason === "endpoint_changed") hint = "音訊裝置已移除或變更，ESP32 聽寫已停用；確認裝置後重新檢查。";
  else if (reason?.includes("format") || reason === "48khz_unavailable") hint = "無法使用所需的 48 kHz 音訊格式，請確認虛擬裝置支援的格式後重新檢查。";
  else if (reason?.includes("callback") || reason?.includes("output_")) hint = "音訊輸出未正常運作，請確認裝置可用後重新檢查，必要時重新啟動應用程式。";
  else if (reason?.includes("enumeration") || reason?.includes("worker")) hint = "無法讀取音訊裝置狀態，請重新檢查，必要時重新啟動應用程式。";
  else if (reason === "snapshot_failed" || reason === "metadata_invalid") hint = "音訊狀態檢查失敗，請重試。";
  if (status === "checking") hint = "正在確認驅動、音訊端點及輸出 callback，請稍候。";
  if (status === "not_installed") hint = "需要安裝虛擬音訊驅動程式，供 ESP32 PTT 將音訊傳入 ChatGPT / Claude 聽寫。請下載並依官方安裝指引執行，完成後重新檢查。";
  if (status === "ready") hint = `${config!.capture} 已就緒。固定 +12 dB Gain＋Limiter · Jitter Buffer 自動管理`;
  if (metadata?.platform === "unsupported") hint = "此平台尚未支援 ESP32 音訊橋接。";
  return { status, title, hint, reason, name: config?.name ?? "Audio Bridge", url: config?.url,
    showDownload: !!config && ["not_installed", "error"].includes(status),
    showBrew: metadata?.platform === "macos" && !!config && status === "not_installed",
    pairing: status === "ready" ? "Audio Ready。選定啟用並驗證 Host 後即可使用 ESP32 PTT。" : `已配對，但 ${config?.name ?? "音訊橋接"} 尚未就緒；可以稍後啟用，修復音訊前不會收音。`,
    footer: `解除安裝與忘記裝置不會清除 ESP32 端設定或 ${config?.name ?? "虛擬音訊驅動程式"}。不會變更系統預設音訊裝置。`,
  };
}

export async function copyBrew(write: (text: string) => Promise<void>): Promise<string> {
  try { await write(BREW_COMMAND); return "已複製安裝指令。"; }
  catch { return "複製失敗，請手動選取並複製上方指令。"; }
}
