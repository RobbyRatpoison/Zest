# CLAUDE.md

Guidance for Claude Code when working in this repository.

## What this is

Zest is a local game library manager: a native desktop app in Rust (egui drawn into a software buffer, no web view). It is the successor to PlayDate (`~/Projects/PlayDate`, Python/Flask + pywebview), rewritten from scratch. Zest is a **separate app**, not an in-place update: it installs beside PlayDate and, on first start, offers to import a *copy* of the PlayDate library (`pd-filter/src/import_playdate.rs`).

The design history, decisions and per-feature notes live in PlayDate's `NATIVE_UI_PLAN.md` (section 0 = current state, section 16 "CURRENT PLAN" = the move to this repo and the release plan). They are deliberately not in this repository.

## Layout

| Path | Role |
|------|------|
| `grid-own/` | The app (binary `grid-own`, shipped as `zest` / `Zest.exe` / `Zest.app`): window, pages, dialogs, gamepad. `src/main.rs` is the hub; `tutorial_text.rs` is the in-app tutorial |
| `grid-core/` | Cover pipeline: decode off the UI thread, byte-budgeted cache, prefetch |
| `pd-filter/` | Everything that isn't drawing: database schema, filter tree -> SQL, Home shelves, Pick 6, scrapers, store integrations (`src/sources/`), updater, self-update, Wine/sandbox, backup, import |
| `zest-login/` | The sign-in window helper (wry + WebKitGTK 4.1 on Linux); Zest starts it from next to its own program file (`pd-filter/src/weblogin.rs`) |
| `plugin-sdk/` | JSON-RPC protocol and Python SDK for third-party plugins (`PROTOCOL.md`, toy example) |
| `vendor/egui`, `vendor/softbuffer`, `patches/` | Patched egui and softbuffer (see the patch files) |
| `package/ffmpeg/` | Zest's own ffmpeg: build script, pinned source and checksums (see Video below) |
| `assets/` | Embedded at compile time: favicon (`.png`, `.icns`), platform badge PNGs, the default page background, the two PAGYWOSG JSON files |
| `userscript/` | Zest Companion Tampermonkey script |
| `package/` | `build-release.sh` (Linux tarball), `make-macos-app.sh` (universal ad-hoc-signed Zest.app), `zest.iss` (Windows Inno Setup installer), `flatpak/` (app id `io.github.robbyratpoison.Zest`, GNOME 50 runtime) |
| `install.sh` | User installer for Linux (`~/.local/share/zest/app`) and macOS (`~/Applications/Zest.app`); checks the release's `SHA256SUMS`; `ZEST_UNINSTALL=1` removes the program only |
| `.github/workflows/release.yml` | On a `v*` tag: tests, Linux tarball (Ubuntu 22.04 for an older glibc), Flatpak, Windows exe + installer + portable zip, universal Mac app, `SHA256SUMS`; `-beta`/`-rc` tags become prereleases |

## Building and testing

```bash
./build-dev.sh                  # fast profile, installs to ~/.local/share/zest-dev (Rob's "Zest (dev)" shortcut)
cargo test -p pd-filter -p grid-core -p grid-own
cargo build --release -p grid-own -p zest-login
```

Set `CARGO_TARGET_DIR` outside the repo (`build-dev.sh` uses `~/.cache/zest-target`). Release builds use full LTO and are slow (a universal Mac build takes over an hour on the Intel MacBook); CI does real releases.

**Golden tests:** many modules are pinned by golden files generated from the PlayDate Python code. The generators (`gen_*.py`) live in the PlayDate repo, not here. `pd-filter/tests/golden.json` is built from a real library, so it is gitignored; `tests/golden.rs` skips without it (and finds the real database via `ZEST_GOLDEN_DB`, else `../PlayDate/games_*.db`).

**Windows** compiles from Linux with the mingw target (see the `reference_zest_cross_platform_builds` memory); Windows lib tests don't compile there, use `examples/` in the test VM.

## Data and versions

- Data folder: `ZEST_DATA`, else Windows = next to `Zest.exe`, macOS = `~/Library/Application Support/Zest`, Linux = `~/.local/share/zest`, Flatpak = `~/.var/app/io.github.robbyratpoison.Zest/data/zest` (`default_data_dir` in `grid-own/src/main.rs`).
- Version: `ZEST_BUILD_VERSION` at compile time (CI sets it from the tag), else a dev placeholder (`pd-filter/src/updater.rs`). Calendar versions `YYYY.M.N`; the first release is **2026.11.1**. A release build's Linux window id is `zest`, a dev build's `zest-dev`.
- Updates (`updater.rs`, `selfupdate.rs`): Flatpak reinstalls the bundle; Linux/macOS/portable Windows swap the program file with a rollback watchdog; a Windows copy installed by `Zest-Setup.exe` (detected by `unins000.exe` beside the exe) runs the new installer silently (no rollback for that path yet).
- `CHANGELOG.md` feeds the in-app What's New (`pd-filter/src/whats_new.rs`) and each GitHub release's notes (a beta uses its base version's section). One section per release, written for users: what changed since the previous release, not dev-build churn (v2026.11.1's section compares with the last Python PlayDate).

## Feature notes (current behavior; keep these up to date)

- **Menu** (`MENU`, `LIBRARY_TOOLS` in `main.rs`): POPULATE ZEST, Game Sources (one window, tabs STORES / EMULATORS / MANUAL = the Plugins, Emulators and Add Game dialogs sharing id `game_sources` and a tab row, `ui_kit::source_tabs`; Steam is pinned first in STORES), Library Tools (a list opening Duplicates, Blacklist & Junk Finder, HowLongToBeat Matches), Community Tools, Backup & Data, Settings, Tutorial, Check for Updates, Discord. Menu keys (`plugins`, `add_game`, `emulators`, `duplicates`, ...) still open each dialog directly; the tutorial's `[[open:key|...]]` links rely on them. Nothing goes on the Home page itself (Rob: keep it clean).
- **Settings groups** (`settings_dialog.rs` `Group`): Account, Appearance, Game Cards (badges, outlines, edit button, mouse actions, tooltip), Startup (page Zest opens on, startup intro and its sound), Sound (sound effects on/off, off by default, and volume: `state.json` `sfx`, `sfx_volume`), Library (completion sync, artwork), Gamepad, Updates, Tuning, and a Send Log button under the list. The five status card outlines are built in (marked `builtin`, `enabled: false` when off; `with_builtins` brings back deleted ones switched off); a rule color of `none` leaves its matches bare and still claims them (`color_square` is the picker). Edit Home Page is a main menu entry shown only while on Home. Duplicate hiding and platform priority live in the Duplicates dialog (PRIORITY & HIDING tab), not Settings.
- **Job queue** (`sync::JobQueue`): one job runs at a time. An install asked for while a job runs waits first in line (`push_front_install`); a job identical to one waiting (same kind, store and games) is never queued again, and an install already running is not queued.
- **Startup intro** (`grid-own/src/intro/`, opt-in: `state.json` `intro`, `intro_sound`, Settings > Startup): picture (`scene.rs`, CPU) and sound (`sound.rs`) are computed while it runs; `assets/intro_logo.png` is the only file. It draws instead of the page, input skips it and never reaches the page, then it dissolves over the first page. Test hooks: `--intro` (play on this start), `--intro-at SECONDS` and `--intro-fade 0..1` with `--screenshot`. Settings > Startup and the "What's new" of `intro::SINCE` have PLAY INTRO (`Own::play_intro`, started at the next frame). Linux builds need `libasound2-dev`. A theme can replace the built-in intro with a video or a picture (`--intro-kind`, `--intro-file` in the theme; files in `static/img/themes`, chosen in the Theme Editor under STARTUP INTRO, exported with the theme as a zip, included in backups); the setting that switches the intro on stays the same.
- **Sound effects** (`grid-own/src/sfx.rs`): five of Kenney's CC0 sounds in `assets/sounds` (move, press, back, launch, error; see its README), picked by Rob. `pad_take` and the two page frames report input, `sound_tick` after each frame plays at most one (the most important). A direction is heard only when the cursor then moves; a click only when it lands on a focusable control (not text or a backdrop). Closing by an X, a click outside, Esc or B asks for Back. Code that launches asks with `sfx::want`; a failed start uses `fail` instead of `toast`. Each can be switched off (`state.json` `sfx_off`) or replaced: the chosen file is converted by ffmpeg to `static/sounds/<key>.wav` (5 seconds at most, in backups; RESET deletes it). Themes do not carry sounds (Rob: a regular setting). `ZEST_SOUND_DEBUG` prints each one; screenshot runs are silent.
- **Video** (`grid-own/src/video.rs`, `pd-filter/src/ffmpeg.rs`): ffmpeg runs as a separate program, one for pictures and one for sound, with `-protocol_whitelist file,pipe` so a file can never reach the network. Zest ships its own decode-only LGPL build as `zest-ffmpeg` beside the program (`package/ffmpeg`: `build-ffmpeg.sh`, `source.env`, `pinned.txt`, `fetch.sh` used by every package). It is built by `.github/workflows/ffmpeg.yml` only when `source.env` changes (tag `ffmpeg-<version>-<build>`, then copy that release's SHA256SUMS into `pinned.txt`). It updates and rolls back with the program (`selfupdate::companions`); a release build that finds none beside itself downloads the pinned one into the data folder's `bin`. A build run from source uses the system's ffmpeg. A new input format needs its decoder or demuxer added to `build-ffmpeg.sh`.
- **Steam trailers** (`pd-filter/src/trailers.rs`, `grid-own/src/trailer_view.rs`): Trailers in a Steam game's card menu lists the store's `movies`, each HD or SD. They are HLS (H.264 and AAC in fragmented MP4); Zest downloads the pieces itself and pipes them to ffmpeg, so seeking restarts at a piece. The trailer screen draws instead of the page.
- **macOS display** (`patches/softbuffer-macos-display.patch`, `vendor/softbuffer`): pictures are tagged with the screen's own color space (unless it is wide gamut) so the system does not convert them on the CPU, and a surface smaller than the window is stretched by the system (used by the intro and trailers).
- **Cover packs** (`grid-core`): the pack builder runs as a child process (`--update-packs`, `--build-tier`, `--build-pack`) and is told the view (`--horizontal` / `--vertical`); it starts before `state.json` is read, so without that flag it only ever refreshed the vertical packs. Horizontal covers have a second fit, FILL CARD (`state.json` `horizontal_fill`, Settings > Game Cards, `--fill` for the builder): center cropped at pack build and decode time, files untouched, own packs in `static/img/library/hf`. A view or fit whose packs are missing is built in the background and switched to when ready (`shape_tick`, `fill_tick`).
- **Epic native install** (opt-in: `config.json` `epic_games.native_install`; `pd-filter/src/sources/epic_install.rs` + `epic.rs`): manifest lookup through the launcher's assets v2 API, binary/JSON manifests, chunks checked by SHA-1, files written under a temp name and renamed, a rerun keeps finished files. A downloaded game's folder holds `.zest-epic.json` (app, namespace, catalog id, platform, build, launch exe/command, ownership token flag, prerequisites done) and `.zest-epic.manifest` (for updates: files the new build drops are removed, nothing else). Launch on such a game checks for a newer build first (worker thread, "Update available" dialog), then starts the exe with an exchange code (and the ownership token file for DRM games); on Linux in the game's prefix through umu-run/Proton. macOS installs Epic's Mac build when there is one (`native_platforms`), else the Windows build through Wine (DirectX 11 games mostly fail on Intel Macs; a DXVK-macOS trial ran with broken text, not adopted). Windows runs the Visual C++ runtime (aka.ms vc_redist.x64) and the manifest's prerequisites as admin during the install job. Epic's store GraphQL is behind a Cloudflare check that refuses Zest's HTTP client (HTTP 403 since late November 2026): after 5 refusals in a row it is skipped for 10 minutes and the catalog's description is used.

## Conventions

- Never use em dashes in code comments, UI text or docs. American spelling (color, not colour).
- User-facing text is plain and short; buttons in dialogs are uppercase like the rest of the UI.
- Every new clickable in a dialog must be reachable by gamepad.
- Never commit personal data: `config.json`, `state.json`, `games*.db`, logs and `static/` are gitignored for that reason.
- Commit by logical unit; flag untracked files before committing.
