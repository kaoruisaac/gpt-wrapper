# ESP32 V2 Wi-Fi + BLE transport (firmware 0.9.1)

## Scope and authorization

One pairing uses exactly one runtime transport. Only the selected, committed,
authenticated peer may control the app. Both transports enter the same Rust Host,
raw-button arbitrator, permission leases, P8AU decoder and CPAL bridge. No hotspot,
Bluetooth audio/HID profile, automatic transport fallback,
extra audio driver, Android support or legacy `esp32/` firmware change is included.
The virtual microphone remains Windows VB-CABLE / macOS `VB-Cable` (the exact
Core Audio device name). PCM remains 16 kHz, signed16, mono, 320 samples / 20 ms;
the bridge retains +12 dB, limiter, jitter buffer and 48 kHz playback. ESP32 V2
uses IMA ADPCM for BLE by default and PCM for Wi-Fi.

The user confirmed on 2026-12-03 and reaffirmed on 2026-12-06 that macOS
preserves its current behavior while the screen is locked. Sleep and switching out of the user session revoke
work. Windows screen lock continues to revoke work. This is the explicit macOS
exception to the implementation plan's general lock-revocation rule.

## Runtime service and stack

Arduino ESP32 **3.3.12** on **XIAO ESP32S3** ships **NimBLE** (generic ESP32 uses a
different stack). Runtime uses the native NimBLE APIs bundled with that core
for host lifecycle, GATT and advertising. The user approved this API choice on
2026-12-06 so the firmware can bound the host sync wait and clean up partial
initialization. Setup and runtime share one controller and host. After the
desktop reads FINALIZE and closes setup, firmware stops WiFiProv Security-1 and
waits for Arduino's provisioning-end event, which follows manager deinit. A
lost setup reply can still recover through the signed runtime proof. No
controller memory is released, so explicit light-sleep wake can rebuild runtime.
Services have separate UUIDs and must be rediscovered after the transition;
Windows explicitly requests uncached service discovery. A cached provisioning
service or connected peripheral is never sufficient runtime evidence.

| UUID | Direction / role |
| --- | --- |
| `9f7a1000-6d36-4b9a-a3e0-38a02a72b901` | Runtime service, version 1 |
| `9f7a1001-6d36-4b9a-a3e0-38a02a72b901` | Host → device, control write with response |
| `9f7a1002-6d36-4b9a-a3e0-38a02a72b901` | Device → host, control notification |
| `9f7a1003-6d36-4b9a-a3e0-38a02a72b901` | Device → host, encrypted audio notification |

Runtime discovery matches the service UUID from the advertisement and the full
`GPTW_BLE_<device suffix>` from the scan response against known BLE records.
The signed runtime exchange authenticates the device and pair. Runtime
scan/discovery and setup operations serialize. Established runtime peers
retain their workers, with 5–30 s reconnect backoff. An active enrollment
has priority, shorter retries within its 60-second deadline, and a new
connection and session for each retry.
Windows owns and removes ValueChanged / device / GattSession status handlers.
macOS owns subscription streams and disconnects/unsubscribes on close. A dedicated
writer prevents GATT write waits from blocking the notification reader. Runtime
Each outbound runtime control message has a 200 ms fragment deadline shared by all
serial writes. The 1200 ms permission and 2 s heartbeat deadlines are unchanged.

## Framing: BTF/1

Every characteristic value carries exactly one fragment. No callback chunk is
interpreted as a complete application message without framing validation.
All multibyte integers are unsigned big-endian.

| Byte | Content |
| --- | --- |
| 0–1 | ASCII `BT` |
| 2 | Version `1` |
| 3 | Type: control `1`, encrypted P8AU `2` |
| 4–7 | Nonzero monotonically allocated message ID, per connection |
| 8 | Zero-based fragment index |
| 9 | Fragment count, 1–128 |
| 10–11 | Total application-message length |
| 12… | Fragment bytes |

A sender snapshots the actual ATT payload (MTU minus 3) for each message and uses
`min(255, payload - 12)` fragment data bytes. MTU 247 therefore means at most
232 fragment data bytes. Valid BLE audio totals are exactly 212 bytes (IMA ADPCM)
or 688 bytes (PCM). The control envelope is bounded to 768 bytes and its inner P6/X1
packet remains bounded to 512 bytes. Empty, oversized, inconsistent, duplicate,
stale or conflicting fragments do not reach the packet decoder. Host reassembly
is connection-local, allows at most four messages, expires after 200 ms, and keeps
a bounded 256-ID replay window per type. Device writes are ordered by the single
writer; firmware requires contiguous indices and expires assembly at 200 ms.
Reconnection discards all assembly state. Notification channels must match the
framed type.

Control has priority between audio fragments. Firmware has an eight-message
urgent lane for grant ACK and reset, a 16-message ordered lane with four slots
reserved for deadline traffic, 32 write-fragment slots, and one replaceable
snapshot slot. The desktop has two 32-message outbound lanes and one assembled
snapshot slot per BLE endpoint, separate from the bounded reliable inbox.
A waiting ordered message gets a turn after at most three urgent messages.
Firmware preserves the relative order of STATE and input on the ordered lane.
BTF/1 IDs are assigned when a complete message is selected. Control fragments
from different messages never interleave. Firmware envelopes an optional sample
at selection. Optional samples older than 100 ms in their replaceable slot are
dropped. Required control queued for 400 ms fails closed. A receiver counts
incomplete BTF/1 envelopes and cannot determine their application traffic class.
Required application messages retain their ACK deadlines.

Firmware carries at most **one** encrypted audio frame queued or fragmenting.
Desktop audio queues evict old data and reject audio older than 100 ms.
Firmware tests the audio gate and connection generation before each fragment.
PTT release, Submit and lease expiry close capture and discard queued audio.
Encrypted sequence numbers are consumed on every attempt and never reused
within session material.

The minimum ATT MTU of 23 leaves 8 data bytes per BTF fragment. A 300-byte
authenticated envelope thus needs 38 fragments at MTU 23 and two at MTU 247.
Serial writes at the minimum MTU may miss the 200 ms bound. Capture actual MTU,
fragment counts and the first fault when measuring BLE goodput.

## Authentication and transport binding

Wi-Fi P6/X1/P8AU wire formats and UDP ports are unchanged: Host 3335/3333,
device 3334/3336. Wi-Fi runtime still requires signed `P6|O|…|W` plus compatible
X1 and a committed `PAIRED` or `FINALIZED` role. Setup's signed `B` is not runtime.

For BLE derive a 32-byte domain key:

```
Kble = HMAC-SHA256(pairKey, UTF8("GPTW-BLE-runtime-v1|device|pairId"))
```

Here `device` and `pairId` are their actual canonical wire values, separated by
literal pipes. Every BLE control message is the canonical signed P6/X1 packet
inside another HMAC envelope:

```
BT1|runtime|pairId|<complete inner signed packet>|hex(HMAC-SHA256(Kble, preceding bytes))
```

Only the bounded BLE envelope verifier permits 768 bytes; the original Wi-Fi
verifier stays at 512. BLE still performs fresh P6 challenge/proof/ack, session
heartbeat, X1 raw capability, reliable control ACK and permission leases. Signed
runtime heartbeat role is `L`; X1 V/R uses `ble1|runtime` instead of UDP ports.
BLE audio uses the original P8AU HKDF/AES-256-GCM construction with `Kble` as input
key and the existing device + fresh deviceNonce + fresh hostNonce context. This
binds control and audio to the transport/domain/version/pair and fresh session.
AES-GCM validation and replay checks run after complete frame assembly. BLE link
encryption is not a substitute for application authentication or P8AU encryption.

## P8AU/1 audio formats

The 32-byte header starts with ASCII `P8AU` and version byte `1`. Byte 5 is
the authenticated format. Device (6 bytes), session binding (8), sequence (8)
and segment (4) follow in their existing positions. Sequence and segment are
big-endian. The entire header is AES-256-GCM AAD. A 16-byte GCM tag follows the
encrypted audio payload. The existing HKDF label, nonce derivation, sequence
limit and replay domain are shared by both formats in each session.

| Format | Transport | Plaintext | Total |
| --- | --- | ---: | ---: |
| 1 · signed 16-bit LE PCM | Wi-Fi and BLE | 640 bytes | 688 bytes |
| 2 · mono IMA ADPCM | BLE | 164 bytes | 212 bytes |

Both formats reconstruct 320 samples (20 ms at 16 kHz). Format 2 is an
independent raw block. Bytes 0–1 store source sample 0 (signed little-endian),
byte 2 is the initial IMA step index (0–88), and byte 3 is zero. The remaining
160 bytes encode samples 1–319 in low-nibble-first order, with the final high
nibble zero. For each code, step, step/2 and step/4 are the magnitude thresholds
with integer truncation. Reconstruction adds step/8 plus the selected terms,
applies the code sign, saturates the predictor to signed 16 bits, and clamps the
next index to 0–88. Firmware carries the index within a capture segment and
starts a new capture at index 0. Each block supplies its own predictor and
index for decoding after a gap or reordering. The decoder checks the exact
format/size pair, authenticates, checks block shape, then updates audio replay.

Setup HELLO continues to advertise `appProtocol=1` and `audio=P8AU/1`. The new
host accepts legacy BLE PCM. Use a matched host for default ADPCM firmware.
Build with `GPTW_BLE_AUDIO_ADPCM=0` to send PCM to a pre-extension BLE host.
Keep the existing identity flags and pairing data when changing the codec build.

| ATT MTU | PCM fragments | ADPCM fragments |
| ---: | ---: | ---: |
| 23 | 86 | 27 |
| 185 | 5 | 2 |
| 227 | 4 | 1 |
| 247 | 3 | 1 |
| 512 | 3 | 1 |

At MTU 227 or higher the 224-byte ATT value (12 BTF + 212 P8AU) fits one
notification. At 50 frames/s the application audio rate before BTF/ATT falls from
275.2 to 84.8 kbps (69.2%). Validate the actual negotiated MTU and received
sequence continuity with the target hardware. Existing lossy queue and gate
behavior still applies.

## Runtime control modes

After the authenticated version exchange and an accepted runtime grant, new
firmware offers signed `X1|T` with `buttonEdges2`. The host echoes `X1|U` after
verifying the session, transport readiness, compatible role, and live durable
Paired record. For BLE FINALIZED, the host also requires `X1|F` for this session
and pair. Pending enrollment still requires matching the original finalization
nonces before promotion. U2 confirms readiness and promotion. PTT permission
continues to use its own signed grant.

Firmware sends up to three T2 offers at 400 ms intervals, then offers
`buttonEdges1` if no matching U2 arrived. An accepted legacy choice is sticky for
that session. Legacy peers use the 25 ms periodic `BUTTON_STATE`, required ACKs
and recurring management exchange. A new authentication renegotiates capabilities.

| Class | Traffic | Delivery |
| --- | --- | --- |
| Reliable | Session setup, `BUTTON_BASELINE`, `BUTTON_EDGE`, safety transitions | The watermark-zero baseline and raw edges retain their original signed bytes and sequence until ACK. Edges before baseline ACK wait and are released in sequence order. Duplicate baseline and edge frames receive an ACK and are applied at most once. |
| Deadline | `X1\|E` STATE, `X1\|A`, `X1\|G/K` | STATE and grants run at 400 ms. A pending optimized STATE keeps its original delivery deadline. Release and reset retain required delivery. |
| Replaceable | `BUTTON_SAMPLE:watermark:millis:mask` in `X1\|E` | This is the optimized periodic BUTTON_STATE. It is latest-only on BLE, best effort on both transports, and has no ACK or retransmission. |
| Lossy | Encrypted P8AU | Frames can be discarded under backpressure or when the audio gate closes. |

GPIO debounce stays at 25 ms. Mask changes, including the safety-inhibit bit,
produce a reliable edge. The baseline starts as soon as raw mode is active.
After any change, 25 ms samples through at least 125 ms cover the inclusive
100 ms arbitration window. Steady held buttons use 100 ms and steady physical
all-released uses 500 ms. The inhibit bit remains in each sample even when all
physical buttons are released. The desktop still classifies combinations and
400 ms long presses using device time. The 10-second watchdog, contiguous
edge watermarks and all-release rearm are unchanged. A 1000 ms idle evidence
gap can tolerate one lost sample. An unresolved edge gap or resumed evidence
after a gap beyond 1200 ms requires a new authenticated session.

Reliable retries reuse signed bytes and sequence. They start 180 ms after
transmission and allow up to five attempts within the original 1200 ms delivery
deadline. Optional sequence gaps do not advance required replay or the edge
watermark. Raw traffic does not refresh desktop control freshness. The existing
1200 ms grant/required ACK and 2000 ms control heartbeat bounds still apply.
A retired BLE route discards unsent work and makes a bounded final attempt to
deliver the deny grant at the next complete-message boundary. A physical reset
inhibits audio locally and proceeds at ACK, transport failure or the 1200 ms
delivery deadline.

After verifying U2, firmware stops recurring P6 O, X1 V/R and BLE X1 F for that
session. Readiness, version and proof still retry during negotiation, discovery,
provisioning and reconnect. The optimized steady idle budget is 2 snapshots,
2.5 STATE, 2.5 STATE ACK, 2.5 grants and 2.5 grant ACKs per second. That totals
12 logical messages/s across both directions before retries. BTF fragments are
counted separately.

The 10-second logs report negotiated mode, logical counts by traffic class,
snapshot replacement/drop counts, retries, queue depth and high-water, send
latency, ACK timing and BLE MTU/fragment counts where applicable. BLE diagnostics
also report capture/encode/enqueue counts by segment, completed notifications
and transport drops by window, and host reassembly, inbox and playout counters.
Desktop expiry
distinguishes `transport_inactive` from `state_freshness`. Firmware reports its
first failure before clearing session state. Host BLE send completion means the
last GATT write completed. Firmware send completion means NimBLE accepted its
last notification. The remote X1 ACK is tracked separately. Compare counters
over matching elapsed intervals. Use current measurements to assess power.

## Pairing and finalize proof

HELLO adds `bleRuntime1`; an older HELLO without it offers only Wi-Fi. Security-1,
physical IDENTIFY, random BEGIN key/transaction and durable PREPARE → COMMIT →
FINALIZE remain shared. Bluetooth selection never calls HOST_CONFIG, prov-config,
SSID scanning or saved-password retrieval.

Within the encrypted setup RPC:

1. `SELECT_BLE {version:1,hostNonce}` returns fresh `deviceNonce` and a signed
   `BTSET1|D|device|pairId|ble|1|deviceNonce|hostNonce` proof.
2. Host verifies it and sends `BLE_PROOF {deviceNonce,hostNonce,proof}` with signed
   `BTSET1|H|device|pairId|ble|1|deviceNonce|hostNonce`.
3. Device verifies it, enables candidate authentication/version state, and returns
   signed `BTSET1|A|…` acknowledgement. Only then may PREPARE accept these nonces.
4. Desktop persists a candidate before COMMIT and marks uncertainty **before**
   sending COMMIT. COMMIT/FINALIZE ambiguity never permits CANCEL or retry.
5. FINALIZE persists PAIRED and keeps its original setup nonces in RAM. Firmware
   exits enrollment, disables Wi-Fi/UDP and advertises the distinct runtime service.
6. Desktop closes setup and reconnects/subscribes, then performs fresh P6/X1.
   The signed runtime `X1|F|device|newDeviceNonce|newHostNonce|pairId|finalDeviceNonce|finalHostNonce`
   carries the original finalization nonces. Only matching transaction, original
   nonces, **new** runtime nonces, fresh idle STATE evidence (under two seconds),
   and a ready FINALIZED role on the current connection allow the desktop's
   atomic promotion to Paired. Runtime permission grants follow promotion.

The BLE transition allows 60 seconds for bounded discovery/backoff; this changes
only the pairing deadline, not runtime authorization leases. Wi-Fi retains its
15-second signed FINALIZED/W completion and exact original session nonces. A lost
FINALIZE RPC reply can be recovered only by the matching transport's proof. A
reboot loses the in-memory finalization proof; pending desktop data quarantines,
and uncertain enrollment requires physical reset instead of guessing success.

## Storage and downgrade

Desktop store schema stays 1, with an explicit `transport` enum (`wifi`, `ble`).
Missing transport defaults to Wi-Fi. Unknown enum/schema or malformed records fail
closed. Device ID, keys, pair ID, name, selected state, candidate quarantine,
DPAPI/Keychain encryption and atomic save remain intact. Serialization always
includes transport, so an old app with deny_unknown_fields rejects newly written
stores rather than treating BLE as Wi-Fi. Back up the app configuration before
downgrading; old apps are not promised new-store compatibility.

Firmware reads the exact legacy schema-1 PairRecord blob and loads valid existing
PAIRED data as Wi-Fi without reset or an NVS rewrite. New saves use one atomic
schema-2 blob: native PairHeader (schema/state/key/transaction/transport) followed
by wifi_config_t only for Wi-Fi. BLE blobs omit credentials and never call
esp_wifi_get_config. Length, schema, enum, state, transaction and nonzero key are
validated. Corrupt/unknown data does not become a runtime pair. Reset markers and
physical PTT+Submit 5-second reset remain; reset initializes Wi-Fi briefly if
needed to clear saved credentials. Firmware older than schema 2 cannot read
schema 2. To roll back this optimization, use the preceding BLE-capable app and
firmware (54d2c9c) with the same desktop OS user, device store and ESP32 NVS
partition. That revision uses the same record formats and legacy control mode.
Retain a backup of the app configuration and preserve NVS during the rollback.

## Power and verification boundary

Wi-Fi retains 5-second minimum modem sleep, 30-minute explicit light sleep,
GPIO1/2/4 EXT1 wake, dropped wake press and 600 ms Ready LED. BLE leaves Wi-Fi and
both UDP sockets off during normal runtime, keeps its established link in 5-second
standby (no unverified forced interval policy), and explicitly stops NimBLE and
controller before 30-minute sleep. Failed radio shutdown aborts sleep. Wake rebuilds
the selected transport, authenticates afresh, waits for stable all-released input,
and accepts only a fresh press. PDM remains on demand, with idle clock low,
settle/discard and grant-boundary cleaning. The microphone rail is not switched.

Compilation and unit tests do not establish hardware goodput or audio quality.
Final Windows + Apple Silicon + XIAO acceptance must measure sustained 50 frames/s
plus control/fragment overhead, actual MTU, drops, jitter, control latency and first
usable capture (<200 ms target, <500 ms maximum when already ready). Record
observed loss as an unmet acceptance criterion. See the
README's final acceptance checklist.

## Implementation validation (2026-12-03)

- Windows native `cargo test --locked`: 202 passed, 1 existing real-driver probe ignored.
- Apple Silicon native `cargo test --locked`: 203 passed, 1 existing real-driver probe ignored;
  executed against an isolated copy of the same source snapshot, without editing the Mac working tree.
- Node regression suite: 60 passed. TypeScript check and Settings production build passed.
- Arduino ESP32 3.3.12 normal firmware compile passed with the documented USB CDC FQBN:
  1,284,996 bytes flash (38%), 55,220 bytes global RAM (16%). No upload was performed.
- SDK/developer-document assessment: no SDK version was upgraded. `futures-util` and
  `windows-future` are now explicit dependencies already present in the lockfile;
  this protocol document and the firmware README cover the new native integration.
- No BLE radio/audio, pairing, upgrade, throughput, latency or power hardware acceptance
  is claimed. Perform the complete final checklist in the README on both platforms.
