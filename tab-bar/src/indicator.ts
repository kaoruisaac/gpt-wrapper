export type IndicatorStatus = "unknown" | "inactive" | "offline" | "audio_unready" | "online";
export type IndicatorSnapshot = {
  status: IndicatorStatus;
  transport: "wifi" | "ble" | null;
  revision: number;
};

export const UNKNOWN_INDICATOR: IndicatorSnapshot = { status: "unknown", transport: null, revision: -1 };

export function indicatorLabel(snapshot: IndicatorSnapshot, unavailable = false): string {
  const labels: Record<IndicatorStatus, string> = {
    unknown: unavailable ? "狀態無法取得" : "正在取得狀態",
    inactive: "未啟用裝置",
    offline: "未連線",
    audio_unready: "已連線，虛擬麥克風未就緒",
    online: "已連線",
  };
  const transport = snapshot.transport === "wifi" ? " · Wi-Fi" : snapshot.transport === "ble" ? " · BLE" : "";
  return `ESP32 · ${labels[snapshot.status]}${transport} · 點擊開啟 Devices 設定`;
}

// The trusted host callback is installed synchronously before the initial IPC.
// Its independent revision covers selection, link and audio changes.
export function indicatorSync(
  read: () => Promise<IndicatorSnapshot>,
  update: (value: IndicatorSnapshot, unavailable: boolean) => void,
  report: () => void,
) {
  let disposed = false;
  let revision = -1;
  const accept = (value: IndicatorSnapshot) => {
    if (disposed || value.revision <= revision) return;
    revision = value.revision;
    update(value, value.status === "unknown" && value.revision > 0);
  };
  return {
    accept,
    start: async () => {
      try { accept(await read()); }
      catch {
        if (!disposed) {
          update(UNKNOWN_INDICATOR, true);
          report();
        }
      }
    },
    dispose: () => { disposed = true; },
  };
}
