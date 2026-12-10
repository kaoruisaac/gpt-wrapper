# GPT Wrapper macOS audio dependency patches

The macOS application uses the vendored CPAL 0.15.3 and coreaudio-rs 0.11.3 crates. The Windows application still uses the registry CPAL 0.15.3 via WASAPI.

| Crate | Published archive SHA-256 | Upstream git revision |
| --- | --- | --- |
| CPAL 0.15.3 | `873dab07c8f743075e57f524c583985fbaf745602acbe916a01539364369a779` | `ac6cbb2ba55e61665a35ab88ae136a83380d1354` |
| coreaudio-rs 0.11.3 | `321077172d79c662f64f5071a03120748d5bb652f5231570141be24cfcd2bace` | `c5f94b1033d6a2c82f3d027b71a8ebeb1fc3e4c9` |

The bundled licenses, Cargo manifests and version-control metadata come from the published crates. The repository Cargo.lock resolves both path dependencies and the original Windows registry dependency.

- CPAL's macOS backend removes the per-stream device-disconnect listener and its owning clone, builds paused, and gives the worker sole responsibility for I/O start, pause and checked disposal. GPT Wrapper polls the explicit HAL object's presence and handles current-stream errors and callback stalls. Diagnostic C's sample-rate setup retains a bounded wait and uses property reads in place of a temporary native listener. The upstream property-listener source is retained for comparison and has no macOS module registration.
- coreaudio-rs establishes ownership before native initialization and keeps callback allocations owned through registration. The input callback owns its buffer and buffer list, including after a block-size change. Checked disposal retains both callbacks until native disposal succeeds. If best-effort cleanup during a partial build fails, further AudioUnit creation is blocked in that process and any callback storage stays live.
- The app accepts a replacement only after the old output returns success from both pause and checked disposal. This also covers failed starts, which may have enabled I/O partially. If stop or disposal remains uncertain on app shutdown, the app holds the callback storage until process exit.
