# ESP32 V2 firmware

Target: **Seeed XIAO ESP32S3 Sense**, Arduino ESP32 **3.3.12**, USB CDC enabled.
Connect each normally open button between its pin and GND. PTT uses D0/GPIO1,
Submit uses D1/GPIO2, and Switch Tabs uses **D3/GPIO4**. All use internal pullups.
PDM CLK is GPIO42 and DATA is GPIO41, with 16kHz mono signed16 PCM and 320 samples
per 20ms. LED GPIO21 is active low.
Firmware **0.9.1** optimizes runtime control on both Wi-Fi and BLE with matching
desktop app **0.0.13**. Firmware 0.9.0 introduced dual transport and raw
Submit/Switch GPIO evidence. Rust alone decides
single/combo and short/long actions. Existing X1 PTT controls, Combo, Host permission
lease, P8AU AES-256-GCM audio, and Security-1 provisioning remain in place.
A valid legacy schema-1 PAIRED blob is loaded as Wi-Fi without re-pairing. New
transactions use schema 2; BLE records omit Wi-Fi credentials. No erase-all is
used. See [transport protocol and migration details](TRANSPORT_PROTOCOL.md).

## Dual transport (0.9.0)

Add Device performs Security-1 + physical confirmation, then offers Bluetooth
(BLE, preselected on capable firmware) or Wi-Fi. BLE needs no SSID/password,
router, host Wi-Fi or IP address. The websites still need the internet. Older
firmware keeps its existing Wi-Fi setup. Changing transport requires the same
physical PTT+Submit five-second reset and Add Device; it never switches or falls
back automatically. Devices shows transport, GATT status, Host authentication,
Audio Ready and PTT separately. Only the selected authenticated pair can act.
The virtual microphone and all existing button/gesture timing are shared.

On this target Arduino 3.3.12 supplies NimBLE. Setup and runtime use that same
stack sequentially with separate services. Runtime P6/X1 are domain-bound and
signed; P8AU stays encrypted and is fragmented to actual ATT capacity. No custom
Bluetooth audio driver or experimental sketch is needed. Windows uses WinRT;
macOS uses CoreBluetooth via btleplug. macOS preserves the user-approved existing
screen-lock behavior; sleep and user session switching still revoke work.

BLE standby retains the link after five seconds so the first ready PTT is not
discarded. Both modes retain the 30-minute explicit light sleep, GPIO wake,
wake-press suppression, fresh authentication/all-released rearm and Ready LED.
Wi-Fi's existing modem-sleep behavior is preserved. Radio stop failure aborts
sleep. Hardware throughput, first-frame latency and power behavior still need the
one final manual acceptance below; a successful build is not hardware acceptance.

ESP32 V2 BLE defaults to IMA ADPCM, with 320 samples per 20 ms P8AU/1
packet. Use a host with format 2 support. The host also accepts existing BLE
PCM firmware. Wi-Fi continues to use the original PCM packets. For a BLE PCM
rollback, append `-DGPTW_BLE_AUDIO_ADPCM=0` to the value of
`--build-property "compiler.cpp.extra_flags=…"` on the direct CLI build, keeping
the flags of the installed BLE identity. Upload that build directory directly
to preserve the selected flags. See [P8AU/1 audio formats](TRANSPORT_PROTOCOL.md#p8au1-audio-formats).

### Build and upload 0.9.1

From the repository root on Windows or macOS:

```sh
npm run esp32:build
npm run esp32:upload
# Or specify a verified USB port explicitly:
npm run esp32:upload -- --port COM5
npm run esp32:upload -- --port /dev/cu.usbmodem12301
```

Build outputs are stored in `.agent_temp/esp32-build`. Upload selects a USB serial
port interactively (even if only one is detected), or uses the explicitly supplied
port, then recompiles and checks that the selected port is still present before
flashing. Confirm the physical XIAO ESP32S3 Sense and port before selecting it or
passing `--port`; USB discovery alone does not prove board identity. Enter `q` to
cancel selection. No erase-all or pairing reset is requested.

The script checks Arduino ESP32 Core **3.3.12**. It uses `ARDUINO_CLI_PATH` if set,
otherwise searches PATH and standard Windows/macOS Arduino IDE installations.
Install the CLI and required core yourself if missing; no automatic installation
or upgrade is performed. Upload requires explicit approval for agent-driven use.

To monitor live firmware Serial logs without compiling or uploading:

```sh
npm run esp32:monitor
npm run esp32:monitor -- --port COM5
npm run esp32:monitor -- --port /dev/cu.usbmodem12301
```

Monitor uses the same CLI discovery and USB port selection, with 115200 baud and
line timestamps. Press Ctrl+C to stop and release the serial port before uploading
or opening another serial monitor. It does not check the compiler core version,
compile, upload or explicitly reset the board. USB CDC may disconnect during light
sleep; wake/reconnect the device and rerun the command if needed.

For direct CLI usage, use Arduino ESP32 **3.3.12**, with no extra BLE library installation:

```powershell
$arduino = 'C:\Program Files\Arduino IDE\resources\app\lib\backend\resources\arduino-cli.exe'
& $arduino compile --fqbn esp32:esp32:XIAO_ESP32S3:USBMode=hwcdc,CDCOnBoot=default --build-path .agent_temp/dual-wifi-ble/build 'ESP32 V2/firmware'
& $arduino board list
# After explicit upload approval, replace the verified port below:
$port = 'COM_REPLACE_WITH_VERIFIED_PORT'
& $arduino upload --port $port --fqbn esp32:esp32:XIAO_ESP32S3:USBMode=hwcdc,CDCOnBoot=default --input-dir .agent_temp/dual-wifi-ble/build 'ESP32 V2/firmware'
```

Do not erase flash. Confirm this is the XIAO ESP32S3 Sense before upload; retain
USB CDC flags, pins and existing NVS. If needed, hold BOOT while plugging in USB,
release it, then identify the resulting port again. Verify USB logs report firmware
0.9.1 and `AUDIO_CRYPTO_SELFTEST PASS`. The default build also reports
`BLE_AUDIO_CODEC IMA_ADPCM SELFTEST PASS`. The PCM rollback reports
`BLE_AUDIO_CODEC PCM`.
On macOS the equivalent CLI is `arduino-cli` with the same FQBN and a verified
`/dev/cu.usbmodem…` port. For rollback, follow the pairing-preserving steps in
[Storage and downgrade](TRANSPORT_PROTOCOL.md#storage-and-downgrade).

### Final manual acceptance (both desktop platforms)

1. Upgrade an already paired Wi-Fi V2 without erase/reset; confirm it stays paired.
   Also test fresh Wi-Fi setup: scan, manual/hidden SSID, optional saved-password
   consent, wrong password, retry, cancel and uncertain commit/reset recovery.
2. Reset and add a BLE pair on Windows and on Apple Silicon separately. Confirm
   BLE is preselected, there are no Wi-Fi fields/consents, runtime service is
   discovered, Host authenticates and Audio Ready/PTT are shown separately. Disable
   host Wi-Fi or use an offline network: BLE local buttons/connectivity must remain.
3. With the existing virtual cable installed, test ChatGPT and Claude actual PTT
   transcription, Submit, Switch, 100/400 ms arbitration, all current chords,
   provider switching, background behavior, Close Tab and Hide to Tray. No gesture
   policy moved into firmware. Only the selected device may act.
4. Speak continuously; measure **50 complete authenticated P8AU frames/s** with
   overhead margin, actual MTU, fragment drops, jitter, control latency and audible
   continuity. Measure fresh ready PTT first stable audio: target <200 ms, max
   <500 ms. Repeat quick press/release/double presses. No compressed/lower-rate
   substitute or automatic Wi-Fi fallback is allowed if hardware fails this test.
5. Disconnect/re-enable Bluetooth, quit/reopen the app, power-cycle the ESP32,
   change Wi-Fi networks, sleep/resume the host, lock/unlock, select/disable/Forget
   devices and repeat physical reset/mode change. No old press/dictation or Submit
   may resume. Windows lock revokes; macOS screen lock retains existing behavior,
   but macOS sleep/user-session switch revokes. Candidate/unauthorized devices
   cannot send control or audible PCM.
6. In both modes check five-second standby and 30-minute idle light sleep, each
   of the three wake pins, suppressed wake press/chords, reconnect, stable release,
   600 ms Ready LED and a new working press. Observe PDM stop/clock-low behavior
   and first-frame quality. Use battery power with USB unplugged for power tests.
7. On matching app/firmware builds, idle for 15 minutes each over Wi-Fi and BLE.
   Check for optimized mode, at most two periodic snapshots per second, and the
   idle budget of 12 logical control messages per second across both directions.
   Interrupt the link during PTT and verify capture stops within the safety lease
   and requires fresh safe input to resume. See [Runtime control modes](TRANSPORT_PROTOCOL.md#runtime-control-modes)
   for the counters, deadlines and mixed-version behavior.

The sections below preserve the detailed 0.8.0 power/raw-control documentation and
historical acceptance records. The current protocol/build/migration notes above take
precedence where the old sections describe a Wi-Fi-only runtime.

A separate core-0 worker opens I2S/PDM on an eligible PTT DOWN or COMBO_RESUME
while the Host prepares dictation. It waits for a notification between segments
and sends at most one frame in flight. The main loop owns mutable session Strings
and the control socket. The worker owns a separate audio socket.
Session-derived HKDF / GCM material and the public synthetic packet
are checked by the original prototype crypto self-test. Audio sequence allocation
is consumed even when encryption/send fails; changing a press/Combo segment never
resets the sequence. Raw PTT release / Submit press and permission/ACK expiry
also close the worker gate immediately before send. I2S/DMA stop when capture
ends, and GPIO42 stays low in idle and sleep. The microphone supply stays on.
The worker drops settling frames and PCM from before the current transport
grant. Init failure mutes that segment. A fresh eligible segment can retry.
No plaintext fallback exists.

DOWN requires current Dictation readiness, both buttons released since reconnect,
and a fresh press. COMBO immediately pauses audio; releasing Submit first resumes
the same press with a fresh audio segment; releasing PTT first finishes without
sending. Outside wake recovery, a five-second chord performs the persistent
physical reset even without a Host. A fresh independent Submit requires Submit readiness, which
is separate from audio readiness. Permission lease expiry rotates the session;
reconnection never resumes a held press.

Switch Tabs retains the keyboard Shortcut behavior (default Ctrl + +): release
before **400ms** to cycle visible Tabs; hold at least **400ms** to create one Tab.
With one Tab, short press has no effect. Raw device input uses device timestamps
in the unified Rust arbitrator; keyboard and legacy firmware retain their existing
paths. A raw session never enters either legacy device gesture timer.

The board independently debounces each GPIO for 25ms and immediately reports every
atomic change of PTT/Submit/Switch/safety state. It makes no Submit/Switch gesture
or action decisions and has no 100ms/400ms button policy. PTT local audio gating,
suppress-send, five-second physical reset, and provisioning remain local safety
responsibilities. Reconnect requires all-released evidence and a fresh press.

## Runtime power and wake (0.8.0)

- **Active** — Wi-Fi uses full performance during physical input and for five
  seconds after release. Only PTT capture uses PDM.
- **Standby** — After five seconds idle, Wi-Fi uses minimum Modem-sleep while
  preserving the link and authenticated session. Any raw button press restores
  full Wi-Fi performance before the button follows its ordinary path.
- **Sleep** — After 30 minutes idle, with all keys released and reliable control
  events settled, the device retires the session and stops both UDP sockets,
  I2S/PDM and the Wi-Fi driver. The LED is off. ESP32-S3 explicit light sleep
  uses GPIO1/2/4 as active-low EXT1 wake sources with internal pull-ups. The
  desktop can show the device as offline during sleep.
- **Wake/Reconnecting** — The wake press and all input during reconnection are
  discarded, including reset chords. The device restarts Wi-Fi with its saved
  pairing and establishes a fresh authenticated Host session. After version
  and raw-button capability negotiation and a stable all-released sample,
  fresh input is enabled. The LED flashes rapidly while waiting, lights for
  600 ms when ready, then returns to its ordinary pattern. If the network or
  Host stays unavailable, another 30 minutes of inactivity allows sleep again.
  Outside this wake lifecycle, the physical reset chord still works offline.

Capture stops on observable cancellation, including physical PTT release,
Submit chord, loss of readiness, permission or ACK expiry, or a grant being
revoked. Before the first grant, the current Host may silently reject PTT while
continuing to report readiness. The worker can keep capturing until release or
another observable stop condition, with the transport gate closed and PCM
discarded throughout. Seeed documents the PDM pin assignments on the Sense
expansion board. [Seeed microphone pinout](https://wiki.seeedstudio.com/xiao_esp32s3_sense_mic/)

Hardware USB CDC remains best effort. While the chip sleeps, the PC may report a
disconnected COM port. Replug the USB cable if the port fails to recover after
GPIO wake. Use battery power with USB unplugged to assess normal battery
runtime. [Espressif USB Serial/JTAG sleep behavior](https://docs.espressif.com/projects/esp-idf/en/stable/esp32s3/api-guides/usb-serial-jtag-console.html)

## Host Submit + Switch arbitration and desktop shortcuts (0.7.0)

Press Submit and Switch in either order, with their **debounced down edges at most
100ms apart and physically overlapping**. Duration starts at the second edge:
release the first key before **400ms** to close the current visible provider's
active Tab; hold for **400ms** to hide the App to the tray once. Releasing after
the long action does nothing. Release both keys before another gesture. Closing
uses the ordinary Tab close path, including running replies and last-tab behavior.
Hiding preserves Tabs and generation; restore the App from the tray as usual.
Both new actions do nothing while tray-hidden or while Settings has focus.

An independent Submit waits for proof that its inclusive 100ms event-time window
has ended (or an earlier release proves no overlap), once per press. Normal
25ms snapshots produce a held Submit decision within 125ms of the debounced down
edge, plus transport/main-thread latency; early release can be immediate. Switch starts its original 400ms clock immediately. A second key
more than 100ms late suppresses the remaining overlapping input until both keys
release; an already completed single action is never reversed. PTT takes priority,
including raw PTT during a three-key overlap. The existing PTT + Submit audio gate,
suppress-send and five-second physical reset are unchanged.

Windows and macOS Settings → Shortcuts add **Close Tab: Ctrl+Minus** and
**Hide to Tray: Ctrl+Shift+Minus**, with the existing multiple bindings, limits,
save/reset and registration rollback. The older macOS defaults keep Control +
Command. A binding outside its own action's platform defaults counts as custom:
it wins over another action's default, whose value is retained and shown as
overridden in Settings. Custom/custom duplicates are rejected. No migration state
or alternative default allocation is introduced. Keyboard repeats and releases
never execute another close/hide action.

### Raw protocol and bounded transport

The optional BLE capability and session-bound signed X1 T/U negotiation use
`buttonEdges1`, distinct from legacy `submitSwitch1`. Firmware waits for a matching
signed `X1|U|device|deviceNonce|hostNonce|buttonEdges1` before reporting raw input.
The corresponding request is `X1|T|...|buttonEdges1`. This grants no permission and
renews neither PTT nor audio leases. The existing signed 14-field X1 E/A envelope,
source validation, replay protection and permission checks are retained.

Two action metadata formats are HMAC-covered:

- `BUTTON_EDGE:<watermark>:<millis>:<mask>`: every atomic debounced state/safety change,
  with its own reliable ACK/retry slot and an incrementing contiguous watermark.
- `BUTTON_STATE:<watermark>:<millis>:<mask>`: generic snapshots every 25ms, carrying
  the last edge watermark. The first snapshot has watermark zero. Snapshots can
  be coalesced, but never overwrite unacknowledged edges or the ordinary PTT STATE.

Mask bits are actual debounced PTT=1, Submit=2, Switch=4, safety inhibit=8. Inhibit
includes raw PTT before debounce, the latched local PTT+Submit safety condition,
reset and missing Submit permission. The normal X1 PTT field still expresses its
original audio/control state; the raw mask supplies actual GPIO state separately.
Device millis is canonical unsigned 32-bit, including its full wrap range. Rust
unwraps forward deltas and validates them against its monotonic clock (1200ms
bound); only proven all-released boundaries refresh the clock anchor.

Rust buffers at most 64 out-of-order edges, and uses a snapshot only after all
edges through its watermark have been processed. It never infers a held key from
an arrival timer or a missing Up. Physical 100ms/400ms thresholds are unchanged by
network latency. Inclusive 100ms combos require proof strictly beyond 100ms before
a held single Submit can fire; Switch timing starts at its own down, combo timing
at the second down. Missing releases have a ten-second watchdog in both Host and
event time. Safety cancellation invalidates queued main-thread work.

An unresolved gap waits at most 1200ms. A gap timeout, queue overflow or impossible
clock/state evidence cancels actions and drops the peer; ordinary permission expiry
then rotates the firmware session and reconnects automatically. New nonces and
all-released evidence prevent delayed old packets from replaying actions. No pairing
reset is required. A normal PTT safety cancellation drains input until all released;
PTT STATE sequence barriers also reject delayed raw work predating that cancellation.

Firmware has 64 reliable event slots plus separate PTT STATE and raw snapshot slots.
Retries stay at 180ms, at most five sends, with the existing 1200ms ACK deadline.
An exhausted queue revokes the session instead of dropping an edge. The running
network loop emits at most one raw packet per sampling pass, retaining the existing
bounded receive/retry loop and separate audio worker. Generic snapshots are 40/s;
including ACKs, control payload is under about 20KB/s at maximum field widths,
plus edge traffic/retries and existing PTT control traffic. Actual Wi-Fi jitter and
audio continuity still require hardware acceptance; compilation and pure fixtures
are not a hardware throughput measurement. ACK means delivery, not action success.

### Upgrade and compatibility

**Use a Host that supports `buttonEdges1`, then upload 0.8.0 using the approval
procedure below.** The Host retains legacy `SUBMIT`, `SWITCH_TAB`, `SWITCH_DOWN/UP/CANCEL`,
and 0.6.0 `submitSwitch1` / `SUBMIT_PRESS/TAP` / `TAB_*` behavior. Those firmware
versions cannot supply missing raw edges; only `buttonEdges1` firmware moves all
Submit/Switch decisions to Rust. New firmware emits no legacy Submit/Switch or
TAB actions. A Host without `buttonEdges1` cannot rearm a device after light
sleep. With a compatible Host, release all three keys to finish rearming.

Pairing NVS, keys and schema remain unchanged. No automatic upload, erase or reset
is performed. ESP32 V1 and Android are unchanged. Shared actions/shortcuts remain
platform-common Rust; macOS now uses the shared ESP32 backend; native shortcut/hardware acceptance
for the dual transport remains manual. This
follow-up changes no SDK/dependencies; these protocol/build notes and the root README
are the relevant developer documentation updates.

## Build (no board changes)

From the repository root, with Arduino CLI on PATH:

```powershell
arduino-cli compile --fqbn esp32:esp32:XIAO_ESP32S3:USBMode=hwcdc,CDCOnBoot=default --build-path .agent_temp/esp32-v2-power-saving/build-v2 'ESP32 V2/firmware'
```

The Windows installation used for development has CLI at
`C:\Program Files\Arduino IDE\resources\app\lib\backend\resources\arduino-cli.exe`.
No additional Arduino library installation is necessary: cJSON, NVS, mbedTLS,
WiFiProv and WiFiUDP come from the installed ESP32 core.
The device ID is read with `esp_read_mac(..., ESP_MAC_WIFI_STA)` independently
of Arduino netif startup. Read errors, all-zero or multicast addresses reject
startup; the ID is formatted as 12 uppercase hex digits.
For this board in Core 3.3.12, `CDCOnBoot=default` means Enabled and
`CDCOnBoot=cdc` means Disabled. Hardware CDC routes `Serial` to the same USB
COM port used for upload. The sketch rejects builds with incompatible USB flags.
USB diagnostic writes use a zero TX wait and may drop output when the host is
not reading. Serial backpressure must not delay control heartbeats or button
cancellation; a Serial monitor is not required for normal operation.

## Flash only after explicit approval

**Uploading overwrites the currently validated prototype firmware.** First boot
without a valid formal PAIRED record clears Wi-Fi settings and any incomplete
formal pairing. The old prototype namespace is not used for authorization.
Do not assume prototype Wi-Fi/pairing will survive switching firmware. Keep the
original prototype sources/build available before upload. Do not erase all flash
or change eFuse settings.

After approval, identify the correct USB board with `arduino-cli board list`, then:

```powershell
$port = Read-Host 'Confirmed USB board port'
arduino-cli upload --port $port --fqbn esp32:esp32:XIAO_ESP32S3:USBMode=hwcdc,CDCOnBoot=default --input-dir .agent_temp/esp32-v2-power-saving/build-v2 'ESP32 V2/firmware'
```

`COM5` was only an enumeration candidate during development; confirm the attached
Sense before upload. Do not upload to a guessed port. If USB upload fails, hold
the board BOOT button, press/release RESET, then release BOOT and enumerate the
USB bootloader port again. Upload the compatible build to that port without
erase-all. If authorization cannot be recovered safely, reset and pair again.

## Pair and recover

1. Start the rebuilt Windows app. Open Settings → Devices → Add Device.
   The selected device owns a GATT session with MaintainConnection enabled.
   Uncached full service discovery initiates the connection, followed by a
   bounded wait for Active, OS pairing, and endpoint discovery restricted to the
   provisioning service UUID. Handles are closed on failure or disconnect.
   Inactive session, unreachable service discovery, or discovery HRESULT
   80070016 permits one retry with fresh handles for the same selected address.
   Security-1 starts after that retry scope and is never transparently replayed.
   Windows pairing uses the prototype's Custom Pairing / ConfirmOnly flow;
   only ProtectionLevelCouldNotBeMet advances from EncryptionAndAuthentication
   to Encryption, then the OS default. Existing bonds are reused. OS pairing
   failure stops before Security-1 and reports native status/level or HRESULT
   in the E06 reason. Pairing does not replace the Security-1 handshake.
   Other WinRT failures report the operation and HRESULT (for example,
   `ble_get_services_failed_hresult_80070005`); endpoint exchange failures also
   identify the endpoint. Diagnostics omit native messages and packet payloads.
   A non-success read/write result includes the numeric GATT status and optional
   ATT protocol error in hex (`att_none` means Windows supplied no ATT code).
   Setup write failures also identify the command, such as `op_HELLO`.
   Firmware setup diagnostics record fixed HELLO/IDENTIFY/STATUS stages without
   payloads. A callback waits at most 1.5 seconds for the shared state mutex;
   `lock_timeout` rejects the request. The main loop releases that mutex before
   its delay, provisioning shutdown and restart.
2. Choose the advertised `PROV_GPT_` suffix. Confirm its flashing LED; release
   both buttons, then press/release PTT within 30 seconds.
3. Scan 2.4 GHz networks or enter a hidden SSID. Windows 5 GHz/Ethernet is allowed
   when it can reach the ESP32 LAN. Confirm sharing before sending credentials.
   Reading a Windows saved password has separate consent and manual fallback.
4. Wait for both persisted endpoints, authenticated FINALIZED and Wi-Fi-only W.
   Choose Enable or Later explicitly, including for the first device.
5. Quit/restart the app and power-cycle the ESP32 separately; verify fresh
   authentication without BLE. A paired device does not reopen BLE on Wi-Fi loss.

For an uncertain commit, hold **both external buttons continuously for five
seconds**, then Add again. Reset first commits a separate RESETTING marker,
clears formal pairing and Wi-Fi settings, then clears that marker. Interrupted
cleanup is continued at boot. Storage errors reject authorization. Forget only
removes the current Windows user's local record and requires physical device reset
before pairing again. It never removes Windows Bluetooth bonds.

Provisioning uses a short pulse each second, Identify uses 150 ms on/off,
ordinary reconnecting uses two short pulses per 1.5 seconds, authenticated idle
uses 80 ms per two seconds and reset countdown uses 80 ms on/off. The wake
reconnection pattern is described above.

## Power-saving manual acceptance

1. Use PTT, Submit, Switch and the existing short and long chords during Active
   and Standby. Try a quick PTT release and repress, a held PTT and COMBO_RESUME.
   Check speech onset for clipped words. The usable-PCM startup goal is under
   200 ms, with an acceptance threshold under 500 ms. These times have not been
   measured on hardware.
2. Leave the paired device in Standby and confirm the Host stays connected
   without repeated reconnections or permission timeouts. Press any key to
   perform its normal action.
3. After 30 idle minutes, check for an extinguished LED and an offline Host.
   Wake separately with each of the three buttons. Check a held key and a
   multi-key hold during wake or reconnection for unwanted actions or reset.
   Once the ready pulse appears, use a fresh press.
4. Restart the Host, interrupt and restore the AP, and confirm that the
   device can sleep again after a failed wake reconnection. Verify that waking
   and power cycling retain pairing. Check ordinary pairing and physical reset
   separately.
5. Fully charge the battery, disconnect USB, and observe runtime in ordinary
   use. Hardware acceptance and battery measurements are pending.

## Security and implementation boundaries

The shared fixed PoP matches the validated prototype. Its extraction/impersonation
risk is an **accepted personal-use tradeoff**, not a release blocker or a claim of
unique device identity. Wi-Fi pairing keys are independent random values. Windows
protects its entire pairing store with current-user DPAPI; firmware uses ordinary
NVS, without Secure Boot, flash encryption, Owner enrollment, Security-2 or eFuse.
Neither logs passwords, pairing keys or audio.

The historical Phase 2 build was uploaded to the ESP32-S3 on COM5 with user approval on
2026-10-16; esptool verified all written hashes. After correcting the USB flags,
the STA MAC fix was uploaded and Serial captured
`[BOOT] GPTW 0.2.0 68EE8F50EE44 (BLE)` and `[BLE] PROV_GPT_50EE44` on two boots,
matching the flasher's MAC. USB logging and the startup ID are verified;
the lock-scope fix also completed HELLO, IDENTIFY and STATUS handlers in a real
Windows app retry, with each response produced and no lock timeout. The user then
confirmed successful full real-device connection on 2026-10-16, followed by
automatic recovery after fully quitting/reopening the app and after ESP32 power
cycling, without repeating BLE provisioning. Fault scenarios, second-device
behavior and the remaining Phase 2 hardware gates
still require acceptance testing; this successful connection does not establish
NVS power-cut recovery or every failure path.

API references: [Espressif provisioning](https://docs.espressif.com/projects/esp-idf/en/v5.4/esp32/api-reference/provisioning/wifi_provisioning.html),
[Microsoft uncached GATT reads](https://learn.microsoft.com/en-us/uwp/api/windows.devices.bluetooth.genericattributeprofile.gattcharacteristic.readvalueasync).

## Windows Phase 3 bridge and validation

The App owns one Rust receiver and one CPAL/WASAPI worker, with exclusive Host
UDP 3335 (X1) and 3333 (P8AU); device sources are 3334 and 3336. Playback explicitly
opens CABLE Input at 48kHz, while only the target Dictation WebView origin resolves
and verifies its own CABLE Output deviceId. It never changes Windows default audio
or persistent microphone preferences. Voice and other tabs retain their policy.
Install/repair VB-CABLE yourself from https://vb-audio.com/Cable/ and use Settings
→ Devices → Audio Bridge → Recheck. The App does not distribute/remove the driver.

Audio uses fixed +12dB / peak 0.94 limiting, prototype release (+0.015 per frame),
16→48k linear interpolation, adaptive 2..10 frame jitter with maximum 12 queued
frames. UP/Combo/cancel discards queued output without tail draining. The callback
also verifies the Windows session generation and control deadline. Output failure,
missing capture proof, >700ms gated audio loss, Lock/Sleep or source change cancels
without Send; a new authenticated session and button release are required.

The runtime adds `cpal 0.15.3`, `aes-gcm 0.10.3`, `hkdf 0.12` and Windows desktop /
session event API features; Tauri, Windows crate and Arduino Core versions remain
unchanged. These development instructions cover the dependency/routing changes;
there is no separate SDK/dev-docs package to update. API references:
https://docs.rs/cpal/0.15.3/cpal/ and https://docs.rs/aes-gcm/0.10.3/aes_gcm/.

Engineering checks do not prove speech capture. The Phase 3 validation record is
`.agent_temp/esp32-product-integration-requirements/phase-3-validation.md`.
Firmware 0.3.0 was uploaded to the verified COM5 board (MAC 68EE8F50EE44) with explicit approval on 2026-10-16. All written hashes verified; boot reported WIFI_ONLY, crypto self-test PASS and PDM ready. No erase-all or physical NVS reset was performed. The rebuilt app was started and owns UDP 3335/3333. **The user confirmed real App × ESP32 × ChatGPT speech transcription and Submit PASS on 2026-10-16.** Remaining acceptance scenarios, including Combo and fault recovery, are pending; this is not full Phase 3 sign-off.
Do not interpret the historical Phase 2 connection report as Phase 3 PASS.

## Phase 4 lifecycle / recovery

Firmware 0.4.0 does not change pairing NVS schema or the X1/P8 wire protocol.
The LED is active-low: provisioning 200ms each second, identify 150ms/300ms,
reconnecting two 100ms pulses per 1500ms, authenticated idle 80ms/2000ms,
audio gate plus PDM ready continuously lit, Combo 80ms/160ms, fatal 100ms/200ms.
The gate light indicates authorized audio transport, not guaranteed ChatGPT capture
or transcript quality. Validate actual polarity/patterns on the board.

Only a still-uncommitted encrypted BLE owner session can use `WIFI_RETRY` after
failed Wi-Fi provisioning. It resets the SDK failed provisioning state, then returns
to Wi-Fi entry; the user must confirm credentials again. PAIRED/PREPARED/WAIT_FINAL
cannot use this command. Host authentication failure requires a fresh session;
uncertain commit requires physical reset. An existing paired Wi-Fi/Host can only
be changed by holding both buttons five seconds and pairing again.

The Windows Receiver retries with backoff and pauses after three consecutive
failures; stop the conflicting program and choose Devices → Retry. Audio driver
failures require Audio Bridge → Recheck. A reconnect never resumes a held PTT.
Forget removes only this user's local record; the board still needs physical reset.
USB repair: upload a compatible build without erase-all; if needed hold BOOT,
tap RESET, release BOOT and re-enumerate the bootloader COM port. Preserve NVS
where compatible; if credentials are lost, reset and pair again. The App's Devices
page includes these recovery steps. Hardware fault testing is tracked separately
in `.agent_temp/esp32-product-integration-requirements/phase-4-validation.md`.
No SDK/dependency versions changed for Phase 4; these development docs and the
protocol contract were updated for the added command and lifecycle behavior.

On 2026-10-16 the user explicitly approved uploading 0.4.0. COM5 was re-enumerated
and verified as ESP32-S3 MAC 68EE8F50EE44 before upload. Every written hash passed;
boot reported 0.4.0 WIFI_ONLY, crypto self-test PASS and PDM ready. Existing pairing
was retained and the final Windows App authenticated the device with Audio Ready.
Receiver port-conflict pause/manual retry and idle Tray Quit/port release/reopen
were verified with the user. LED, live PTT fault handling and the remaining Phase 4
UAT are separate pending checks, not implied by this compatible USB update.
