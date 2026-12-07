import { indicatorLabel, type IndicatorSnapshot } from "./indicator";

export default function Esp32Indicator(props: {
  snapshot: IndicatorSnapshot;
  unavailable: boolean;
  open: () => Promise<unknown>;
  notice: (message: string) => void;
}) {
  const label = () => indicatorLabel(props.snapshot, props.unavailable);
  return (
    <button
      class="gpt-wrapper-esp32-indicator"
      type="button"
      title={label()}
      aria-label={label()}
      onClick={() => void openDevicesSettings(props.open, props.notice)}
    >
      <span class="gpt-wrapper-esp32-dot" data-status={props.snapshot.status} aria-hidden="true" />
    </button>
  );
}

export async function openDevicesSettings(open: () => Promise<unknown>, notice: (message: string) => void) {
  try { await open(); }
  catch { notice("無法開啟 Devices 設定，請再試一次。"); }
}
