export type NavigationSnapshot = { revision: number; target: string | null };

// A consumed/empty response must never reset the current page, even if it
// overtakes the response that actually contains the pending Devices target.
export function settingsNavigation(apply: (target: "devices") => void) {
  let revision = -1;
  let disposed = false;
  return {
    accept: (value: NavigationSnapshot) => {
      if (disposed || value.target !== "devices" || value.revision <= revision) return;
      revision = value.revision;
      apply("devices");
    },
    dispose: () => { disposed = true; },
  };
}
