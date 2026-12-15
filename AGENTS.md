# AGENTS.md — Dancord

Dancord is a native, lightweight Discord client written in Rust (edition 2024) using `eframe`/`egui` (`0.37.0`) with the `glow` OpenGL backend. It targets Windows desktop (primary, with installer, system tray, hardware H.264, Media Foundation video playback, and per-process stream audio capture) as well as Android (built as a `cdylib` loaded by `NativeActivity`).

---

## Release Notes Requirement

**Please add a message to every release version of what the changes were.**

- Every GitHub release (`vX.Y.Z`) must include a clear human-readable summary of what changed in that version (new features, bug fixes, improvements).
- `release.ps1` currently calls `gh release create $tag $asset --title "Dancord $tag" --generate-notes`. After running `release.ps1` (or by updating `release.ps1` / running `gh release edit $tag --notes "..."`), make sure the GitHub release body contains a clear changelog of the version's changes.

---

## Architecture Overview

Dancord intentionally avoids an async runtime (`tokio`, etc.). Instead, it uses **plain OS threads** communicating with the `egui` UI thread over `std::sync::mpsc` channels and `Arc<Atomic*>` shared flags:

- **UI Thread (`src/lib.rs`)**:
  - Owns `App` (implements `eframe::App` with `raw_input_hook`, `logic`, `ui`, and `on_exit`).
  - `logic()` runs even while the window is hidden in the Windows system tray, draining `Ev` events from `self.rx`, handling ringing, tray actions (`SHOW` / `QUIT`), and cleanup of finished audio/video players.
  - `ui()` renders the Discord-like layout: server rail, channel/DM sidebar, chat pane, member list, floating user panel, call/reconnect panel, modals (settings, server settings, invite, join server, profile, image viewer, fullscreen video, Go Live picker, Ctrl+K quick switcher / forward), search and pins popups, and context menus.
  - `on_exit()` stops local media, disconnects any active voice call cleanly (`disconnect_for_exit()`), closes the gateway command channel, and waits up to 600 ms for the gateway thread to flush `VOICE_STATE_UPDATE (channel_id: null)` and a WebSocket Close frame before exiting.
  - On narrow screens (`width < 600 px`) or Android, it switches to a single-pane mobile layout (`Pane::List` / `Chat` / `Members`) with touch swipe and long-press right-click support.

- **Gateway Thread (`src/discord.rs`)**:
  - Connects to Discord's WebSocket gateway (`zlib-stream` compressed via `flate2`), maintains heartbeats, and supports session **RESUME** (`op 6`) across disconnects so calls survive brief drops.
  - Reads outgoing gateway commands (voice state updates, member list subscriptions `op 37`, DM call connects `op 13`, Go Live stream ops `18–22`) from `cmds: Receiver<String>` with a `100 ms` socket read timeout so outgoing commands and shutdowns react promptly.
  - Caches the latest `READY` payload in `ready.json` for instant startup UI before the live `READY` arrives.

- **REST Calls (`src/discord.rs`, `src/auth.rs`)**:
  - Fire-and-forget or result-returning `ureq` calls spawned on short-lived threads that send `Ev::*` back to `tx` and call `ctx.request_repaint()`.
  - Use `discord::http()` (one shared agent that keeps connections open), not `ureq::get` and friends, which open a new connection every time. Pictures go through `HttpImages` in `src/lib.rs`, over the same agent.

- **Voice & Video Calls (`src/call.rs`, `src/dave.rs`, `src/encode.rs`, `src/loopback.rs`)**:
  - Connects to Discord's Voice Gateway (v8) and UDP media transport with AEAD transport encryption (`aes-gcm` / `chacha20poly1305`) plus **DAVE** end-to-end encryption (`openmls` + per-sender AES-128-GCM ratchets).
  - Captures mic audio via `cpal`, runs WebRTC AEC3 echo cancellation via `sonora`, encodes/decodes Opus via `opus-pure`, and plays audio via `rodio`.
  - Supports webcam video (`nokhwa`), screen/window sharing (`xcap`), Windows per-process loopback audio capture (`loopback.rs`), hardware H.264 encoding/decoding via Windows Media Foundation (`encode.rs`), with `openh264` software fallback.

---

## Repository Layout

| Path | Purpose |
| --- | --- |
| `src/main.rs` | Thin desktop entry point (`#![windows_subsystem = "windows"]` in release) calling `dancord::main()`. |
| `src/lib.rs` | Core `App` state, `eframe::App` lifecycle, full UI (servers, channels, DMs, Friends, chat, composer with `:emoji:` and `@username` autocomplete, right-click menus, modals, fullscreen video overlay, call/reconnect panels, themes, fonts). |
| `src/discord.rs` | Discord WebSocket gateway (with zlib-stream & resume), REST API helpers (messages, pins, reactions, uploads, invites, profiles, friends, server rename/nick, leave server), JSON parsers, and `Ev` enum. |
| `src/auth.rs` | Login flows: email/password, 2FA/MFA, token login, QR code remote-auth gateway, and invite joining. |
| `src/call.rs` | Voice gateway v8, RTP/UDP media transport, jitter buffer, TWCC bandwidth feedback, pacing, packet recovery, audio mixing, webcam & screen share pipelines. |
| `src/dave.rs` | Discord DAVE (MLS RFC 9420) end-to-end encryption for voice/video frames. |
| `src/encode.rs` | Multi-threaded RGBA↔YUV/NV12 conversion, Windows Media Foundation hardware H.264 encoder & decoder (`CLSID_MSH264DecoderMFT`), and `openh264` software fallback. |
| `src/loopback.rs` | Windows WASAPI per-process loopback audio capture (Windows 10 2004+) for Go Live stream audio. |
| `src/video.rs` | In-app video attachment player. Streams to a self-cleaning temp file; on Windows decodes via Media Foundation `IMFSourceReader` (H.264 High Profile, B-frames, fragmented MP4, MOV, rotation, AAC/MP3/etc.) with live volume control; falls back to `mp4parse` + `openh264` + `symphonia`. |
| `src/voice.rs` | In-app Ogg/Opus voice message player (`opus-pure` + `rodio`). |
| `src/sound.rs` | Synthesised UI/call sound effects (messages, mentions, ringtones, join/leave, mute/deafen, streams). |
| `src/markdown.rs` | Parses Discord's message formatting (bold, code, quotes, lists, headings, spoilers, masked links, `<t:…>` times) into blocks and spans; `message_text` in `src/lib.rs` draws them. |
| `src/shortcodes.rs` | `:shortcode:` emoji suggestion and expansion (custom server emoji + standard gemoji), skipping backtick code spans. |
| `src/plugins.rs` | Persistent `Settings` (`settings.json`) and Vencord-style optional plugins (`MessageLogger`, `ViewIcons`, `ShowMeYourName`, `FakeNitro`, `ClearURLs`, `PlatformIndicators`, `SilentTyping`, `PinDMs`, `CallTimer`, `TypingIndicator`, `AnonymiseFileNames`, `NoBlockedMessages`, `RelationshipNotifier`, `MemberCount`), plus keyword notifications and `/shrug`-style text commands. |
| `src/tray.rs` | Windows system tray icon (`tray-icon`) for close-to-tray, restore on left-click, and Quit. |
| `src/update.rs` | GitHub releases update checker (`Varmite/Dancord`), streaming SHA-256-verified installer download (with throttled progress repaints), silent Inno Setup launch, and clean exit. |
| `src/logo.rs` | Procedural RGBA logo renderer (also `include!`d by `build.rs` — must stay dependency-free). |
| `build.rs` | Generates and embeds the Windows `.ico` resource from `src/logo.rs`. |
| `installer.iss` | Inno Setup 6 script producing `target\release\dancord-vX.Y.Z-setup.exe`. Ends any `dancord.exe` still running before replacing it (closing one only hides it in the tray). |
| `release.ps1` | End-to-end Windows release script: bumps `Cargo.toml`, runs `cargo test --profile quick --lib`, `cargo build --release`, Inno Setup, commits, tags, pushes, and creates the GitHub release. |
| `build-android.ps1` | Gradle-free Android APK builder (`cargo-ndk` + `aapt2` + `apksigner`). |
| `assets/` | Bundled fonts (Inter, Noto Sans/Emoji/Symbols) embedded via `include_bytes!`. |

---

## Local Data Files (`%APPDATA%\dancord` on Windows, `$XDG_CONFIG_HOME/dancord` on Linux)

- `token` — Saved Discord auth token.
- `ready.json` — Cached last `READY` payload for instant startup.
- `settings.json` — User preferences, audio devices/volumes, muted channels/servers/users, plugin toggles.
- `last_call.json` — Saved active call `(guild, channel)` written on join and cleared on manual leave/quit/logout; preserved across updates and PC restarts so the next launch offers a **Reconnect** prompt if the call is still ongoing.
- `dancord.log` — Timestamped status/diagnostic log.

---

## Building, Testing, and Conventions

- **Build & Test (Windows)**:
  - `cargo test --profile quick --lib` — Runs all unit tests (live network/hardware tests are marked `#[ignore]`). The `quick` profile skips LTO and is incremental: use it for day-to-day builds too, never for what ships.
  - `cargo build --release` — Produces `target\release\dancord.exe` (thin LTO, stripped).
  - Note: MSVC `link.exe` is required for linking on Windows; ensure the target `dancord.exe` is not currently running before rebuilding or releasing.
  - Note: `call::tests::video_in_rebuilds_pictures` and `encode::tests::decoder_round_trip` both exercise Windows Media Foundation concurrently; if a rare parallel MF flake occurs, re-running the tests resolves it.
- **Releasing (Windows)**:
  - Commit all changes first (`release.ps1` enforces a clean working tree).
  - Run `.\release.ps1 patch` | `minor` | `major` (requires `gh` CLI authenticated and Inno Setup 6 `ISCC.exe`).
  - **Always add clear release notes** describing what changed in that version (update the GitHub release body via `gh release edit vX.Y.Z --notes "..."` or pass notes directly).
- **UI & Style Conventions**:
  - Use `egui::Id::unique(...)` (not deprecated `Id::new`) for global widget/modal/area IDs.
  - Motion follows iOS: springs (`spring`, `spring_from` in `src/lib.rs`, with the feels `SMOOTH`, `SNAPPY`, `BOUNCY`) rather than fixed-length easing, so anything interrupted turns round smoothly. No bounce by default; `BOUNCY` is for badges and reactions only. Use `glow`, `appear`, `thumb` (sliding tab highlight), `slide_panel`, `reveal`, `faded` (pictures) and `shift`, which move only the picture, never the clickable area. Key a spring by what it shows (channel, message, user id), not by an automatic egui id. Everything stands still when `style.animation_time` is 0 (Windows' animation effects off). List a new popup or dialog in `OVERLAYS` and give it `.fade_in(false)` or `dialog(…)`.
  - Always throttle `ctx.request_repaint()` in background loops (never call it on every socket read chunk).
  - Keep `src/logo.rs` free of external crate imports because `build.rs` includes it directly.
  - Keep changes compatible with both desktop (`#[cfg(windows)]` / `#[cfg(not(target_os = "android"))]`) and Android (`#[cfg(target_os = "android")]`).
