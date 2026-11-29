export const ACTIONS = ["ptt", "submit", "switchTabs", "closeTab", "hideToTray"] as const;
export type Action = typeof ACTIONS[number];
export type Settings = Record<Action, string[]>;

// Settings records physical KeyboardEvent codes. Accept existing symbolic aliases too.
function canonical(binding: string): string {
  const keys: Record<string, string> = { "-": "Minus", ".": "Period", "=": "Equal", ",": "Comma" };
  const parts = binding.split("+");
  parts[parts.length - 1] = keys[parts.at(-1)!] ?? parts.at(-1)!;
  return parts.join("+");
}
function isDefault(defaults: Settings, action: Action, binding: string): boolean {
  return defaults[action].some(item => canonical(item) === canonical(binding));
}
export function bindingConflict(settings: Settings, defaults: Settings): boolean {
  const custom = new Set<string>();
  for (const action of ACTIONS) {
    const seen = new Set<string>();
    for (const binding of settings[action]) {
      const key = canonical(binding);
      if (seen.has(key)) return true;
      seen.add(key);
      if (!isDefault(defaults, action, binding)) {
        if (custom.has(key)) return true;
        custom.add(key);
      }
    }
  }
  return false;
}
export function overriddenBy(settings: Settings, defaults: Settings, action: Action, binding: string): Action | undefined {
  if (!isDefault(defaults, action, binding)) return undefined;
  return ACTIONS.find(other => other !== action && settings[other].some(item =>
    canonical(item) === canonical(binding) && !isDefault(defaults, other, item)));
}
