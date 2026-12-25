# GPT Wrapper

Tauri app for **Windows (x64, WebView2)** and **macOS (Apple Silicon, WKWebView)** that keeps ChatGPT and Claude Web available as a push-to-talk dictation window with multiple tabs in one native window. Both platforms share the Rust logic for tabs, providers, PTT, settings and ESP32 control. Each platform uses native APIs for Bluetooth, credential storage and audio.

## Run

Install dependencies once:

```powershell
cd C:\workspace\Projects\gpt-wrapper
npm install
```

Start the Tauri app in development mode:

```powershell
npm run tauri dev
```

Build the app:

```powershell
npm run tauri build
```

The SolidJS tab bar and Settings UIs are built automatically by the Tauri dev/build flow; no separate frontend build step is required.

## Downloads

From v0.0.8 onward, a complete release carries two assets. A one-platform prerelease exposes the available installer while the other platform is pending or failed:

- **Windows x64:** `GPT.Wrapper_<version>_x64-setup.exe`, the NSIS per-user installer (not code-signed; SmartScreen may ask for confirmation).
- **macOS Apple Silicon (M1 or later, macOS 12+):** `GPT-Wrapper_<version>_aarch64.dmg`, signed with a Developer ID Application certificate, notarized by Apple and stapled. Open the DMG and drag **GPT Wrapper** to Applications; Gatekeeper opens it normally, without right-click → Open or removing quarantine. There is no Intel Mac build.

Releases up to v0.0.7 contain only the Windows installer.

### ESP32 dictation audio policy (v0.0.18)

The selected microphone verification policy (B) supersedes the earlier requirement to observe the Finish control before granting audio. On Windows and macOS, after the guarded Start click, the current ChatGPT or Claude dictation request must verify the exact virtual microphone on its own temporary route. Audio can then flow while the authenticated PTT is held, even if the Finish control has not appeared. The existing macOS processing checks still apply. No audio is replayed from before permission.

Release still closes the audio gate. Finishing and sending still require the provider's controls. If Finish cannot be confirmed, the app suppresses Send and enters recovery. Keyboard PTT is unchanged.

## Releases (maintainers)

`.github/workflows/release.yml` is the only workflow that creates or publishes a GitHub Release. It runs when a `vX.Y.Z` tag is pushed (three numeric parts without leading zeroes; `v0.0.8-beta` and similar are rejected):

1. **prepare** — checks out the exact tag commit, runs release tests and verifies all five version files match the tag. It does not require the macOS signing secrets.
2. **draft** — creates one draft for that tag or reuses an existing draft or one-platform prerelease. A fully published stable release is never changed.
3. **windows** and **macos** build independently from the exact tag, retaining verified Actions artifacts for 14 days. Windows NSIS and the Developer ID signed, notarized, stapled Apple Silicon DMG keep the existing checks. Only the macOS job requires Apple secrets and runs Rust/Node regression tests.
4. **publish_windows** and **publish_macos** depend only on their own successful build. The reusable release-platform workflow serializes short release mutations, verifies the exact tag and expected asset SHA-256/size, and never overwrites an uploaded asset. The first platform is a public prerelease (not latest); once both assets exist the same release becomes stable/latest.

If neither platform succeeds, the release stays a draft. A failure or runner shortage on one platform does not block the other platform's downloads.

To release a new version:

```powershell
npm run version 0.0.9
```

```powershell
git commit -am "[chore]: release v0.0.9"
```

```powershell
git push origin main
```

```powershell
git tag v0.0.9
```

```powershell
git push origin v0.0.9
```

`npm run version` updates all five version files, including the root crate entry of `Cargo.lock`. The workflow never changes versions and never creates or moves tags.

**Retry and recovery**

- A failed job (e.g. runner capacity or transient notarization): **Actions → Release → Re-run failed jobs**. The same draft or prerelease is reused; verified existing assets stay intact.
- Or run **Actions → Release → Run workflow** on main with an existing tag, choosing all, windows, or macos. Build code is always checked out at the exact tag; publishing logic comes from the invoking workflow revision. A single missing platform can build without rebuilding the other.
- Missing Apple secrets, rejected notarization or a failed build blocks only that platform. Unexpected, incomplete or conflicting uploaded assets fail closed; resolve manually, do not overwrite published assets.
- If the code itself must change, do not move the tag: bump to the next version and tag again.

**macOS signing secrets** (repository → Settings → Secrets and variables → Actions; same format as Pedelec). Their values are never stored in the repository or printed in logs:

| Secret | Content |
| --- | --- |
| `APPLE_CERTIFICATE` | Base64 of the exported Developer ID Application `.p12` (certificate **and** private key) |
| `APPLE_CERTIFICATE_PASSWORD` | Password used when exporting that `.p12` |
| `APPLE_SIGNING_IDENTITY` | Exact identity name, `Developer ID Application: <Name> (<TEAM_ID>)` |
| `APPLE_API_ISSUER` | App Store Connect API Issuer ID (UUID) of the team key |
| `APPLE_API_KEY` | App Store Connect API Key ID |
| `APPLE_API_KEY_PRIVATE` | Full PEM text of `AuthKey_<KEY_ID>.p8`, including the `BEGIN`/`END PRIVATE KEY` lines (not Base64) |

The macOS job imports the certificate into a temporary keychain under `RUNNER_TEMP` with a random password, checks that `APPLE_SIGNING_IDENTITY` is in it, and writes the `.p8` to a restricted temporary file. A release-only Tauri config override (`scripts/release/tauri-release-config.cjs`) replaces only the ad-hoc `signingIdentity` with the Developer ID and checks that Hardened Runtime, the entitlement, bundle identifier, resources and minimum macOS 12.0 are unchanged. Tauri signs and notarizes the `.app`. An `xcrun` shim (`.github/scripts/xcrun` → `scripts/release/macos-stapler.cjs`) retries `stapler staple` up to three times and only succeeds after `stapler validate` passes. The workflow then checks the app: ARM64, `codesign --verify --deep --strict`, Developer ID authority, hardened runtime, secure timestamp, stapled ticket, `spctl --assess --type execute`, microphone entitlement, Info.plist and bundled resources. It notarizes the DMG with `notarytool submit --wait` (only `Accepted` passes), staples and validates it, assesses it with `spctl --assess --type open --context context:primary-signature`, and re-checks the app inside the mounted DMG. The keychain, certificate and API key are always removed and the original keychain list restored, including when a step fails.

GitHub Actions must be enabled for the repository. Only the draft and per-platform publish jobs get `contents: write` through the built-in `GITHUB_TOKEN`; the build jobs are read-only and no extra release token is required.

## macOS (Apple Silicon) development and builds

Scope of the first macOS version: Apple Silicon (`aarch64-apple-darwin`) only — no Intel, Universal or Mac App Store build. Minimum macOS is **12.0** (WKWebView per-site media-capture permission API); it was built and tested on **macOS 26.2 (Mac mini, M1)** only, so 12–25 are declared but not tested.

```bash
cd '/Users/isaaclin/workspace/docs assistant/gpt-wrapper'
npm ci
npm run frontend:build
cargo test --manifest-path src-tauri/Cargo.toml
node --test src-tauri/tests/*.test.cjs tests/*.test.cjs
npm run tauri -- build --target aarch64-apple-darwin
```

Outputs: `src-tauri/target/aarch64-apple-darwin/release/bundle/macos/GPT Wrapper.app` and `src-tauri/target/aarch64-apple-darwin/release/bundle/dmg/GPT Wrapper_<version>_aarch64.dmg`. `tauri.macos.conf.json` selects the `app`/`dmg` bundles and `tauri.windows.conf.json` keeps Windows on `nsis`, so `npm run tauri build` picks the right bundle on each OS; explicit `--bundles` / `--config` overrides still apply on top.

**Signing (local builds):** local and development builds stay ad-hoc signed (`signingIdentity: "-"`, Hardened Runtime, entitlement `com.apple.security.device.audio-input` only) and need no Apple account. Gatekeeper rejects such a build once it is downloaded, so use it only for your own testing (right-click → **Open**). Because the ad-hoc signature changes with every build, macOS may ask for microphone permission again after each rebuild. Only the release workflow produces Developer ID signed, notarized builds (see **Releases**), and it never falls back to an ad-hoc or unsigned build.

**macOS behavior differences**
- Default PTT, Explicit Submit and Switch Tabs shortcuts use Control + Command (global hotkeys on macOS are system-wide, so plain Command+key would break other apps): PTT `⌃⌘0` / `⌃⌘Num0`, Explicit Submit `⌃⌘.` / `⌃⌘Num.`, Switch Tabs `⌃⌘=` / `⌃⌘Num+`. Settings → Shortcuts additionally accepts Command with exactly one of Control / Option / Shift and rejects known macOS system shortcuts (input sources, Spaces, screenshots, lock screen, force quit, Dock, zoom, Finder hidden files) with an explicit message. A settings file that still holds the Windows default list is migrated to the macOS defaults once; custom bindings are kept. If a saved shortcut cannot be registered at launch, the app still starts, falls back to the macOS defaults and shows the problem in Settings → Shortcuts. Hotkeys use Carbon `RegisterEventHotKey`, so no Accessibility or Input Monitoring permission is requested.
- Microphone: the first dictation triggers the macOS microphone prompt for GPT Wrapper (the usage text is in `Info.plist`). Inside the app only the tab's own provider page (https chatgpt.com / chat.openai.com or claude.ai, top frame) may capture audio; camera, other sites and iframes are denied. If permission was denied, enable it in **System Settings → Privacy & Security → Microphone**, then retry PTT. "System default" means the macOS **Sound → Input** device.
- Closing the window hides GPT Wrapper to the **Menu Bar** (click the status item for Open / Settings / Quit); clicking the Dock icon also brings the window back. Quit (menu, ⌘Q) exits completely. Login autostart uses a per-user LaunchAgent with `--autostart` (starts hidden in the Menu Bar).
- Completion cards and the Default Project toast are non-activating panels: they never take focus from the app you are using, including when you click a card's ×. The completion chime plays through AppKit.
- Right-clicking a link offers **在新分頁中開啟連結** and **在預設瀏覽器開啟連結**; `target=_blank` / `window.open` always go to the default browser and never open uncontrolled WebKit windows.
- **Devices (ESP32)** supports pairing, controller gestures and microphone streaming on macOS. Allow Bluetooth and Local Network access when macOS prompts. The selected device works in the foreground and background, so an otherwise eligible operation can still run while the screen is locked. Sleep and switching out of the current user session cancel device work.

**macOS CI smoke build:** `.github/workflows/macos-adhoc-build.yml` runs only manually (**Actions → Run workflow**). It runs the unit tests, builds the ad-hoc `.app` (zipped) and `.dmg`, verifies architecture/signature/entitlement/Info.plist/resources and keeps them as an Actions artifact (`gpt-wrapper-ci-<sha>-macos-arm64-adhoc-unsigned`, 14 days). It uses no secrets and never creates or uploads to a GitHub Release.

## Usage

1. Log in to ChatGPT manually inside the app.
2. Use the `+` button to open additional ChatGPT tabs in the same app window.
3. Click a tab to switch without reloading it, or use its `×` button to close it.
   - The **G / C** switcher at the far left of the tab bar chooses ChatGPT (G) or Claude (C). Each provider has its own tabs and remembers its last active tab; the other provider's tabs stay loaded in the background (drafts and running replies continue). `+`, drag-reorder, close and the Switch Tabs shortcut only act on the visible provider. Closing a provider's last tab leaves its list empty until you press `+` or switch back to it. The first visit to Claude opens https://claude.ai; the selected provider is restored on the next launch (older installs start on G). Switching is refused while PTT is held, a dictation Finish is still running, or a PTT recovery check is in progress.
   - PTT, Submit, Switch Tabs, the auto-submit setting and the ESP32 controller work the same on both providers and act on the tab where the press started. On Claude the app clicks `口述輸入` to start and `完成聽寫` or `停止口述輸入` to finish dictation (Finish never sends). With auto-submit on, it waits until the dictated text has appeared and stayed unchanged and **傳送訊息** is available, then clicks Send once; if that does not happen within 15 seconds the draft stays unsent. Claude replies (`停止回應` visible) drive the same tab status light and background completion notification as ChatGPT.
   - Settings → Shortcuts also offers **Close Tab (`Ctrl+Minus`)** and **Hide to Tray (`Ctrl+Shift+Minus`)** on Windows/macOS. Close targets the currently visible provider's active Tab at execution time; Hide preserves Tabs and running replies. Both do nothing while tray-hidden, while Settings has focus, or during PTT/Finish/recovery. A custom binding takes priority over another action's default binding; the overridden default stays visible in Settings but does not fire. Custom/custom conflicts are rejected, and OS registration failures restore the previous settings. Long key holds trigger close/hide only once.
   - ESP32 V2 firmware 0.7.0 reports raw button events. Press **PTT + Submit + Switch** in any order within 100 ms, with all three overlapping, then release all three to switch between ChatGPT and Claude. This works without the audio bridge. **Submit + Switch** still closes the current tab on release before 400 ms or hides to the tray at 400 ms. Standalone Submit and device PTT wait for evidence that excludes a three-button press, normally within 125 ms plus transport from the first debounced press. PTT + Submit retains its recording and device reset behavior. [ESP32 V2 build and protocol guide](<ESP32 V2/README.md>)
4. Hold `Ctrl + 0` on either the main keyboard row or numeric keypad.
5. When the app is visible, dictation starts in the current active tab.
6. Speak while holding the shortcut, then release it to finish dictation.
7. By default, the app waits for transcription and submits the prompt in the same tab where dictation started. In **Settings → General**, you can turn off **PTT shortcuts 自動送出訊息**. When ChatGPT exposes a dictation-only Finish control, the transcript stays in the composer for editing and manual Send. This setting applies to keyboard PTT, both foreground and background.
8. Press **Ctrl + .** on the main keyboard or **Ctrl + Numpad .** (numeric keypad decimal key) to explicitly request Send in the active ChatGPT tab when the main window is visible, minimized, or unfocused. Both shortcuts use the guarded `aria-label="Send"` / `aria-label="傳送"` button (never Enter), regardless of the PTT auto-submit setting. Release a held PTT first. **When the main window is hidden to the system tray** (including autostart), Submit instead restores the window without sending or promoting the standby tab. Switch Tabs short press operates the Default Project switcher: the first press displays the current provider and project in a non-activating toast, subsequent presses within three seconds cycle through the provider's home and saved bookmarks in Settings order, and each selection is saved immediately. A 400 ms Switch hold toggles ChatGPT / Claude while keeping the window hidden and displays the new provider's current default; the standby WebView is prepared for that provider. No message is sent. The same mappings apply to the ESP32 buttons.

Open **Settings → 專案書籤** from the tray menu to save Project URLs. Use the **G / C** selector at the top to edit the ChatGPT or Claude list; each provider has its own bookmarks, Default project and Message Prefixes. Claude bookmarks must be `https://claude.ai/...` pages, and Claude URLs cannot be added to the ChatGPT list (existing ChatGPT bookmarks are kept as they are). Older settings files are migrated automatically: their bookmarks become the ChatGPT list. Choose a **Default project** to use it for new tabs, including the first tab after restart and the standby tab prepared while the app is hidden. Existing tabs stay on their current pages. Selecting **chatgpt.com** / **claude.ai** restores that provider's built-in default. Each bookmark can have a **Message Prefix**, which is prefilled in the composer when a new tab for that project opens. The prefix is inserted once; foreground PTT does not reset it after you edit or remove it.

Press and release the tab bar **+** to open a tab with the visible provider's Default project. Hold **+** for about 400 ms to open that provider's Project Bookmark menu, then drag to a project and release to open it in a new tab. Release outside the menu to cancel. Choosing a project here does not change the Default project.

Closing the main window hides GPT Wrapper to the system tray and preloads a hidden standby tab for the Default project of the provider (G or C) that was visible. The tray Default Project switcher (Ctrl + . while hidden) also only previews and cycles that provider's list; its toast shows `G · …` or `C · …`. If PTT is pressed while the app is hidden, GPT Wrapper restores the window, promotes that standby into a new active tab, fills its Message Prefix, and then starts dictation. Reopening from the tray normally keeps the existing active tab and discards the unused standby. Choose **Quit** from the tray menu to exit completely.

The first dictation attempt may show the WebView2 microphone permission prompt. Allow it once.

### Dictation microphone selection for ChatGPT and Claude (physical audio UAT pending)

In **Settings → General → 聽寫麥克風**, pick the list source (**G** or **C**), then choose **Windows Default** or a particular `audioinput` reported by that provider's actual WebView (a tab of that provider must be open), and use Refresh to rescan. There is one shared choice, but browser device IDs differ per website, so a ChatGPT device ID is never used on Claude (or the reverse). Choosing the same device from the other provider's list confirms its ID for that provider. Until then, that provider matches the device by its exact name in its own list; if the name is missing, duplicated, or hidden by missing site permission, dictation on that provider stops with a message asking you to confirm the microphone in Settings (it never falls back to Windows Default or picks another device). If device names are hidden, use **允許 … 麥克風** to grant that site's microphone permission. Claude Voice Mode capture is not routed; only Claude Dictation is. ESP32 PTT on Claude uses the same VB-CABLE lease as on ChatGPT. On ChatGPT the same preference also controls newly started Voice Mode capture. The choice is persisted for all tabs and reloaded on startup.

For an explicitly chosen device, the app recognizes the **Dictation** or **Start Voice** button click and changes only classified audio captures to `deviceId: { exact: selectedId }`, preserving other audio constraints. It verifies every returned audio track's device ID; mismatches stop the Stream and reject the capture without fallback. Voice's observed multiple initial audio streams share a short, rolling capture window (8 seconds before the first request, 12 seconds between requests, maximum 45 seconds from Start Voice), rather than an indefinitely active ticket. This is a bounded DOM-gesture heuristic, **not a guaranteed Voice session protocol**. A device disappearance, permission denial, or mismatch creates an error local to that tab; the next Voice/Dictation click can retry without a persistent lock. Voice failures never cancel a PTT hold or pending Send; Dictation keeps its existing per-attempt PTT cancellation. When the preference changes, managed audio tracks are stopped; restart an ongoing Voice call to capture the new source. With **Windows Default**, native capture constraints and returned Promises remain unchanged. New tabs receive preference without proactive enumeration; only Settings initial load / Refresh and explicit selection enumerate inputs. PTT still waits for per-tab preference acknowledgement without device preflight. The affected ChatGPT tab shows a recovery alert and Settings entry.

**UAT status:** Existing Dictation and multi-tab behavior has passed user-reported manual testing (2026-10-09). **Voice Mode with two physically isolated microphones is not yet manually verified.** The classification comes from a live ChatGPT POC with two sequential Voice captures in the top frame, and may be invalidated by DOM changes, reuse of existing streams, delayed reacquisition after the 45-second classification window, or captures in other frames. Do not claim Voice input routing is physically validated until the Voice checks in `.agent_temp/voice-mode-microphone-selection/implementation.md` pass with distinct microphones and a rebuilt app. The wrapper never records, stores, or retransmits audio. Development-only capture diagnostics can be enabled with `$env:GPT_WRAPPER_MICROPHONE_POC = "1"` before a **debug** launch and disabled by removing that environment variable and restarting.

## Current implementation

```text
Single native window
  -> host WebView renders the tab strip
  -> one child WebView per ChatGPT / Claude tab
  -> hidden tabs stay alive, preserving conversation/composer state

Ctrl+0 / Ctrl+Numpad0 while visible
  -> keep the current active tab
  -> lock the dictation session to that tab
  -> start dictation with the existing trusted WebView2 input flow

Close to system tray
  -> keep normal tabs unchanged
  -> preload one hidden standby ChatGPT WebView

Ctrl+0 / Ctrl+Numpad0 while tray-hidden
  -> promote the standby into a new active tab
  -> restore/focus the native window
  -> fill the Default project's Message Prefix after the tab is ready
  -> start dictation while the shortcut is still held

Shortcut Released
  -> return to the tab captured on Pressed
  -> finish dictation only if the Start button was found and a click was dispatched
  -> prefer a dictation-only Finish button; never click a send-on-finish button when auto-submit is off
  -> if PTT auto submit is enabled (default), wait for transcript in the composer and click Send
  -> otherwise leave the transcript in the composer for manual Send (if the safe Finish control exists)

Ctrl+. / Ctrl+NumpadDecimal pressed while main window is not tray-hidden
  -> capture the active ChatGPT tab
  -> use the same guarded DOM Send action for Explicit Submit
  -> only click the available Send control when the draft is ready

Ctrl+. / Ctrl+NumpadDecimal while main window is tray-hidden
  -> first press shows the saved Default Project (no change)
  -> further presses within the same 3-second session save the next Default Project
  -> update a single non-activating taskbar-area toast and refresh standby PTT
  -> never send a ChatGPT message or activate the main window
```

The ChatGPT Web DOM is not a public API, so its adapter selectors may need maintenance if the site UI changes.

## Optional ESP32 device integration

ESP32 V2 firmware **0.9.0** supports an explicit **Wi-Fi or Bluetooth (BLE)**
runtime transport on Windows and macOS Apple Silicon. Add Device uses BLE
Security-1 and physical confirmation, then preselects BLE on capable firmware;
Wi-Fi keeps its scan/manual/password-consent flow. BLE runtime needs no SSID,
router, IP address or host Wi-Fi. Only the selected, committed and authenticated
pair can control the app. The P8AU virtual-microphone bridge and existing button
behavior are shared. ESP32 V2 sends IMA ADPCM over BLE with the matching host,
and the original PCM over Wi-Fi. The new host also accepts legacy BLE PCM.
No hotspot or automatic fallback is added.
See [V2 build, migration, upload and final acceptance](ESP32%20V2/README.md) and
[the transport protocol](ESP32%20V2/TRANSPORT_PROTOCOL.md). Existing V2 Wi-Fi pairs
load without re-pairing. Dual-transport real-hardware acceptance is pending;
previous successful Wi-Fi acceptance below does not establish BLE performance.

Settings → Devices now contains the ESP32 Add Device wizard: BLE Security-1, physical identification, Wi-Fi scan/manual entry, separate password consent, built-in Rust Host authentication, and two-sided persistent commit. The user confirmed successful full real-device connection, automatic recovery after fully quitting/reopening the app, and recovery after ESP32 power cycling on 2026-10-16. Fault scenarios and the remaining hardware acceptance checks are still pending. See [firmware build, flash approval and pairing instructions](esp32/README.md). Phase 3 now includes authenticated X1 PTT/Submit/Combo, P8AU AES-GCM microphone transport, the built-in Rust CABLE bridge, and a per-Dictation WebView route lease. Firmware 0.3.0 was uploaded with explicit approval on 2026-10-16; flash hashes, crypto self-test and PDM startup passed. The user confirmed successful real App × ESP32 × ChatGPT speech transcription and Submit on 2026-10-16. Remaining Combo, fault recovery, routing and acceptance scenarios are pending; Phase 3 is not fully signed off. Pairing alone never opens the audio gate. Keyboard PTT, Explicit Submit, tabs, bookmarks, tray/standby and normal microphone selection remain available without an ESP32 or VB-CABLE.

**Deprecated Android prototype:** The `android/` project is retained for historical reference only and is no longer an actively supported controller. See [Android legacy README](android/README.md). The Android Bluetooth Controller has been retired. The app no longer starts its GATT central, receives Android control events or exposes its Scan/Approve/Disconnect/Forget/Enable commands. An existing private `ble-controller.json` is left on disk but is never read or used. Windows Bluetooth bonds are left intact. ESP32 provisioning uses its own Protocomm protocol after Add Device; the separate BLE runtime manager scans only for known BLE pairing candidates.

ESP32 records are stored under the current user's app configuration directory. Windows uses `esp32-pairs.dpapi` with DPAPI. macOS uses `esp32-pairs.sealed` with a key in the current user's Keychain. On macOS you can enter Wi-Fi details manually if the current network or its saved password is unavailable. Pending transactions are quarantined after restart. An uncertain result requires a physical five-second reset and re-pairing. Forget clears only the local record. Wi-Fi exclusively reserves UDP 3335/3333; a bind failure is reported with retry and does not prevent BLE operation. BLE errors likewise do not stop Wi-Fi peers. A reproducible public OpenSSL Security-1 fixture is generated with `node scripts/esp32-security1-fixture.cjs`.

The ESP32 security model is for personal use: Security-1 uses a shared fixed PoP
automatically supplied by the App. It cannot provide production-grade device
identity or prevent impersonation by someone who knows that PoP. Each pairing
still uses an independent random key for authenticated Wi-Fi control and encrypted
audio. First-use USB Owner enrollment and Security-2 are not required.

Installer cleanup and update retention are tracked in the Phase 5 release UAT;
full installer acceptance is pending. The current-user NSIS implementation and
E23 recovery instructions are described in [installer maintenance](src-tauri/windows/README.md).
Reinstalling after normal uninstall requires holding both ESP32 buttons for five
seconds and pairing again. VB-CABLE remains a separately installed user dependency.

PTT ownership, deferred events, queued device Submit, generation guards and Start/Finish recovery remain in the transport-independent session controller in `src-tauri/src/main.rs`. The built-in Wi-Fi adapter validates the selected device, authenticated session, sequence, press epoch and Submit intent before dispatch. Keyboard Explicit Submit keeps the guarded DOM Send action; tray-hidden Submit restores the window, while Switch short/long presses select the default project/provider.

Focused checks: `npm run frontend:build`, `cargo check --manifest-path src-tauri/Cargo.toml`, `cargo test --manifest-path src-tauri/Cargo.toml`, and `node --test src-tauri/tests/*.test.cjs tests/*.test.cjs`. Phase 1 regression evidence and physical UAT status are recorded in `.agent_temp/esp32-product-integration-requirements/phase-1-validation.md`.

For ESP32 Dictation, install VB-CABLE for your platform, then use Devices → Audio
Bridge → Recheck. Windows uses CABLE Input for playback and CABLE Output for
dictation. macOS uses the VB-Cable input and output. The app resolves the capture
endpoint inside the ChatGPT or Claude tab used for dictation. [VB-CABLE downloads](https://vb-audio.com/Cable/)
Fixed +12dB gain/limiter and automatic bounded jitter buffering require no sliders.
Missing audio disables ESP32 Dictation while a fresh independent authenticated
Submit remains usable. Foreground independent hardware Submit targets the current
tab; a queued intent retains its captured session/tab. Tray Submit uses the existing
Default Project switch. Disable, source changes and faults cancel without sending.

Phase 4 adds bounded Receiver recovery (three consecutive failures pause automatic
retries until Devices → Retry), current-session Windows lock/sleep/logout handling,
and safe cleanup on every App exit. Hiding to the tray leaves the Receiver running.
Interruption notices reuse the non-activating notification cards: PTT failures notify
immediately on detection; idle offline notifies once after more than ten seconds.
No notification timer delays gate closure. Reconnection requires a fresh button press.
Devices separates pairing/Host authorization from Audio readiness, and explains
physical five-second reset for Wi-Fi/Host changes and local-only Forget.
Firmware 0.4.0 adds gate-driven LED patterns and uncommitted Wi-Fi retry; build and
USB recovery are documented in `esp32/README.md`. Hardware fault UAT and flash status
are tracked in `.agent_temp/esp32-product-integration-requirements/phase-4-validation.md`;
engineering checks alone do not complete Phase 4. No SDK versions changed.
