# CLAUDE.md

Guidance for Claude Code when working in this repository.

## What this is

WhipCast is a low-latency stream viewer. The streamer publishes via WHIP/WebRTC
(typically MediaMTX); viewers watch over WHEP.

There is **no shared code between platforms** — two independent implementations:

| Platform | Entry point | Stack |
|---|---|---|
| Windows | `whipcast-rs/` (Rust, edition 2024) | Native: str0m WebRTC, Media Foundation H.264 on the GPU, D3D11, egui overlay, Opus via cpal |
| Linux | `embed_linux.py` (single file) | Python, shells out to a Chromium browser in `--app` mode |

The Windows app used to be a C# WinForms + WebView2 wrapper around the server's player page
(`WhipCast/`, removed; it is in git history). `whipcast-rs` replaces it with the same
features, menu, config file and run modes, without a browser engine (~25 MB RAM instead of
~130 MB). The Linux side does not import anything from `whipcast-rs/`, and vice versa.

## Build & run

No test suite exists.

The Windows app builds with the **GNU toolchain** (`stable-x86_64-pc-windows-gnu`) and
MinGW-w64 (UCRT) on `PATH`: gcc compiles OpenH264 (C++) and libopus (C, via cmake), windres
embeds the icon. Locally that is WinLibs; in CI it is MSYS2's UCRT64.

```bash
cd whipcast-rs
cargo build --release          # target/release/whipcast.exe
```

A release build takes a few minutes (`lto = true`, `codegen-units = 1`). The build emits
**no compiler warnings — keep it that way.**

The `.exe` must run on a clean Windows with **no DLLs beyond the system's**. Two things make
that so, and both matter:

- `whipcast-rs/.cargo/config.toml` links the MinGW C runtime statically (`crt-static`,
  `-static`).
- `whipcast-rs/build.rs` copies MinGW's static `libstdc++.a` into a directory searched first:
  OpenH264 asks for `-lstdc++`, which rustc otherwise links dynamically against
  `libstdc++-6.dll`. (`CXXSTDLIB_STATIC` does not work: it clashes with the link modifiers
  OpenH264's build already sets.)

Check with `objdump -p target/release/whipcast.exe | grep "DLL Name"`; CI fails the build if
`libstdc++`/`libgcc`/`libwinpthread` show up.

Releases are produced by [`.github/workflows/build.yml`](.github/workflows/build.yml):
`workflow_dispatch` with a `vX.Y.Z` input builds both targets and attaches them to a GitHub
Release. Pull requests touching `whipcast-rs/` only build and check the Windows `.exe`.

Linux:

```bash
python embed_linux.py http://192.168.x.x:8889/stream 1280 720
```

`embed_linux.py` imports nothing outside the standard library, so `requirements.txt`
carries only PyInstaller, needed to produce the Linux binary in CI.

## Windows architecture (`whipcast-rs/src`)

Threads: **network** (WHEP + str0m) → **decoder** → **UI** (winit event loop), and network →
**audio**; plus a **hotkeys** thread that owns the keyboard hook and the tray icon.

- **`main.rs`** — the orchestrator, the port of `AppContext.cs`: owns the config, the window,
  the renderer and the egui overlay; creates the window per run mode (`start_cycle`), runs
  the attached-mode tracking tick, handles hotkeys, tray commands and menu actions.
- **`whep.rs`** — WHEP client: one HTTP POST with the SDP offer (H.264 + Opus, receive-only),
  then a sans-IO str0m loop on a UDP socket with an 8 MiB receive buffer (the Windows default
  of 64 KiB drops packets of every 1080p keyframe). `Shared` holds the cross-thread state:
  stream state (connecting / live / offline), URL and restart request, pause, mute, volume.
  A 404 from the server means nobody is publishing → offline.
- **`hw.rs`** — Media Foundation's H.264 decoder bound to a shared D3D11 device (DXVA,
  low-latency mode); decoded NV12 is copied GPU-side into one texture and drawn by the D3D11
  renderer (flip-model swap chain, max frame latency 1). The picture never touches the CPU.
- **`hw_ui.rs`** — paints egui meshes with D3D11. **`hw_blur.rs`** — frosted glass behind the
  menu and the hamburger (copy back buffer → 4× downsample → separable Gaussian → paste into
  the glass rects), the native take on the CSS `backdrop-filter`.
- **`decode.rs`** / **`render.rs`** — software fallback: OpenH264 (with error concealment via
  its raw API) drawn with wgpu. Used when hardware decoding is unavailable or with
  `WHIPCAST_SOFTWARE=1`; it has **no overlay UI**.
- **`audio.rs`** — Opus (libopus, FEC/PLC on gaps) → cpal/WASAPI, 48 kHz stereo, jitter
  buffer that starts at 40 ms and drops back to it past 120 ms.
- **`ui.rs`** — the overlay, rebuilt 1:1 from the old `menu.html`: hamburger + sliding
  sidebar (stream URL, attach toggle, hotkeys, offsets/margins, presets, config copy /
  Explorer, Save and Restart, Exit), status line under the logo, player bar (pause, mute,
  volume, fullscreen), Connecting / Offline screens. Colors and sizes follow the old CSS.
- **`config.rs`** — `%APPDATA%\whip-cast\config.json`, same keys and defaults as the C# app;
  keys it does not know survive a save.
- **`win.rs`** — Win32: single-instance mutex, finding Discord, owner/tool-window/fullscreen
  tricks, dark title bar, the low-level keyboard hook and the tray icon.

### The two run modes

`ATTACH_TO_WINDOW` selects between them:

- **Standalone (`false`, the default)** — a normal 1280×720 window, centred, in the taskbar,
  with the app icon and an immersive dark title bar. Title `WhipCast - <url>`.
- **Attached (`true`)** — a borderless window **owned** by Discord's hwnd
  (`with_owner_window`), marked `WS_EX_TOOLWINDOW`, positioned on every tick at
  `discordRect + OFFSET_* - MARGIN_*` (at least 100×100). Discord is found by enumerating
  visible windows titled `"Discord"` or ending in `" - Discord"`, wider than 200 px.

Gotchas carried over from the C# app, all still true:

- **The tracking tick runs at the fastest monitor's refresh interval** and is dirty-checked
  against the last Discord rect. Anything that moves the overlay behind its back (leaving
  fullscreen, showing it again) **must reset `last_discord_rect` to `None`**.
- **Changing the mode rebuilds the window** (`recreate` → `start_cycle` on the next tick);
  never mutate a window into the other mode. The stream keeps playing across rebuilds.
- In attached mode `start_cycle` may create no window (Discord missing, minimized or hidden
  to the tray); the tick retries. Minimized Discord hides owned windows by itself; hidden to
  the tray it does not, so the tick hides ours.
- Attached fullscreen detaches the owner (`GWL_HWNDPARENT` = 0) and covers Discord's monitor
  topmost; leaving it re-owns and un-topmosts.

Pitfalls specific to the Rust port:

- **winit rewrites the extended window style when it shows a window**, so
  `WS_EX_TOOLWINDOW` is applied after `set_visible(true)`.
- **Each new window gets a fresh `egui::Context`.** egui uploads its font atlas once per
  context; a new renderer starts without textures, so reusing the context leaves the overlay
  undrawn (only its blur shows).
- **Windows does not run the low-level keyboard hook for input aimed at our own window.**
  `win::feed_key` therefore also takes the window's key events; a window event for a key the
  hook already saw is skipped, and a repeated "down" for a held key is ignored (winit reports
  some presses twice). Hotkey strings are `+`-joined .NET `Keys` names (`f7+f8`, `ctrl+…`).
- The keyboard hook and the tray icon live on their own thread with its own message loop.
- The same single-instance mutex as the C# build (`Global\whip-cast_SingleInstance_Mutex`);
  `WHIPCAST_DEV_INSTANCE=1` uses a separate one, to test next to a running copy.
- Every launch starts **muted**.

### Adding a config field

Touch it in three places or it will silently not round-trip:

1. `config.rs` — field on `Config` (or `Placement`), plus `Store::load` and `Store::to_json`.
2. `ui.rs` — the `Form` field, `Form::from` (config → form) and `Form::to_config`
   (form → config).
3. Wherever the app reads it (`main.rs`).

## Config file locations

- Windows: `%APPDATA%\whip-cast\config.json`
- Linux: `~/.config/whip-cast_stream_overlay/config.json` — note this does **not**
  match the path claimed in the README (`~/.config/whip-cast`), and the two platforms
  use different config schemas (`STREAM_URL` is the only shared key).

The Linux side creates its own isolated Chromium profile so the user's extensions cannot
break the player.

## Gotchas

- Default `STREAM_URL` is a hard-coded LAN address (`http://192.168.8.122:8889/stream`)
  in both `whipcast-rs/src/config.rs` and `embed_linux.py`.
- Config defaults for `OFFSET_*` / `MARGIN_*` are tuned for Discord's chrome and are
  meaningless in standalone mode.
- MediaMTX advertises `127.0.0.1` among its ICE candidates; sends to it fail from a socket
  bound to the LAN address and are ignored.
- `.gitignore` ignores `TODO*`.
- Commit history and code comments are English; CI workflow input descriptions are Polish.
