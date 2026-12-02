# Glimpse (Quick-look) Pre-Release v0.9

Spacebar file preview, like macOS Quick Look, for **Windows** and **Linux**. A tray icon, no dashboard.

| Platform | Built by CI | Trigger |
|---|---|---|
| Windows 10 / 11, x64 | `windows-x64` | Space in Explorer and on the desktop (keyboard hook) |
| Windows 10 / 11, ARM64 | `windows-arm64` | same |
| Linux x86-64 (X11 / Wayland) | `linux-x64` | Space in **GNOME Files** (Nautilus), or `quicklook <path>` |
| Linux ARM64 | `linux-arm64` | same |

Not supported: Windows 7 / 8 (current Rust, WebView2 and the Windows PDF renderer all need Windows 10+),
macOS. 32-bit Windows would build with the `i686-pc-windows-msvc` target but isn't in CI.

## New in 0.9

- **Find (Ctrl+F):** a small box in the top right corner (like VS Code's), no replace. Works in code and text files,
  Markdown, HTML source, **PDF**, Word, Excel / CSV and PowerPoint; never in pictures, audio, video or 3D.
  Enter / Shift+Enter = next / previous, **Aa** = match case, Esc closes the box (a second Esc closes the preview).
  In a PDF, Linux highlights every word; Windows marks the page that holds the match (its built-in renderer can't
  give word positions) and can't search password-protected PDFs.
- **Mini player for audio:** sound files get a small icon in the title bar. It turns the window into a tiny pinned
  player in the bottom right corner of the screen with just the file name, seek bar, play / pause, mute and volume.
  The arrows button inside it goes back to the full player.
- **Audio or video is now decided from the file's tracks:** Glimpse waits until mpv has listed the tracks and looks
  for a real video track (cover art and still pictures don't count; a frame rate confirms moving pictures). Before,
  a video could occasionally open in the audio player until you reopened it.
- **50 code languages** coloured in the file view, each with its own keywords: the 25 before plus Dart, Scala,
  Groovy, R, MATLAB, Perl, Objective-C, Haskell, Elixir, Julia, Visual Basic, F#, Clojure, Erlang, Zig, Solidity,
  Fortran, Pascal, Assembly, OCaml, Lisp / Scheme / Racket, GraphQL, Protocol Buffers, Terraform / HCL and CMake;
  C and C++, and JavaScript and TypeScript, now have separate keyword sets.
- **Smoother scrolling:** PDF pages reach the graphics card one per frame, and the window keeps drawing for a moment
  after any scroll input, so a touchpad glide no longer stops half-way.
- **Folders:** switching files no longer flashes the preview (the old one stays until the next is ready), and the
  list only scrolls when the chosen row is out of view.
- **Tray menu:** *Enable on desktop* and *Enable in File Explorer* are separate switches (both on by default),
  plus *Always pin previews*, **Hide status bar** (only the title bar, a thin border and no data line), *Start at
  login* and **Add to PATH**.
- **Taskbar:** a preview only has a taskbar button while it is pinned (Windows).
- **Portable setup:** on the first start Glimpse adds its own folder to your user PATH (switch it off in the tray
  menu), so `quicklook "<file>"` works from any new terminal.
- **Other programs can ask Glimpse for a preview:** `quicklook "C:\path\file.pdf"` hands the file to the running
  Glimpse (starting it if needed) instead of opening a second copy. Rust apps use the `previewer` crate, Node.js
  apps the JavaScript client, and any other language a small local protocol (see `doc.md`).

## New in 0.8

- **Programs (`.exe`) and shortcuts (`.lnk`):** a small 650 x 300 info card with the program's icon, name, CPU type
  (x64 / x86 / ARM64), real location, file and product version, company and size. A `.lnk` shows its **target's**
  card (a link marker sits next to the location). Read in pure Rust, so nothing is run or loaded, and it also
  works on Linux.
- **After Effects projects (`.aep`):** AE version that saved it, every composition (size, frame rate, duration)
  and named footage. An .aep stores no preview picture, so this is a summary of what's inside. Only the small
  parts of the file are read, so multi-GB projects open instantly. (`.aepx` opens as XML source.)
- **Markdown:** table columns sized to their content, with `:---:` alignment; collapsible `<details>` /
  `<summary>`; footnotes (click the marker to jump); links for bare URLs; `:emoji:` shortcodes; local `.svg`
  images; the Source view is syntax-coloured.
- **Code colours:** new highlighter with distinct colours for keywords, control flow, types, built-in types,
  functions, macros, attributes / decorators, constants, numbers, strings and their escapes, and comments (doc
  comments differ). Used in Markdown code blocks **and** now in the plain file view for Rust, JS / TS, Python,
  C / C++, C#, Java, Kotlin, Go, Swift, PHP, Ruby, Lua, Shell, PowerShell, Batch, SQL, JSON, YAML, TOML / INI,
  CSS / SCSS, HTML / XML / SVG / Vue (with embedded `<script>` / `<style>`), Diff, Dockerfile, Makefile and
  Markdown itself.
- **CI:** `build.yml` now runs **only when a `v*` tag is pushed** (and then publishes the release); the new
  `check.yml` runs `cargo check` on Windows for every pushed commit.

## New in 0.7

- **Player:** the played part of the seek and volume bars is coloured; video controls appear over the picture
  while the mouse moves (or when paused) and fade out; the window takes the video's shape (no black bars);
  audio opens a compact 630 x 380 player.
- **Touchpad gestures over the player:** two-finger swipe up / down = volume, left / right = seek (a swipe across
  the seek bar moves half the track). Directions follow your system's touchpad scroll setting.
- **Markdown:** syntax-highlighted code with a copy button, an outline panel with section tracking, Find (Ctrl+F),
  `#anchor` links, front matter shown as a card, text size (Ctrl/Alt +/-, Ctrl+wheel).
- **Icons:** `icons/tray.ico`, `icons/app.ico`, `icons/window.png` (see `icons/README.txt`).

## Run-time pieces that aren't in the executable

| Need | Windows | Linux |
|---|---|---|
| Audio / video | `libmpv-2.dll` next to `quicklook.exe` (a "libmpv" / mpv-dev build from mpv.io) | `libmpv2` (or `libmpv1`) from your package manager |
| PDF | built in (Windows.Data.Pdf) | `libpdfium.so` next to the executable (CI adds it to the Linux packages) |
| Tray icon | built in | GTK 3 + `libayatana-appindicator3` |
| HTML web view | WebView2 (included with Windows 11 and current Windows 10) | not available; code view + "Open in browser" |

Without libmpv / libpdfium everything else works; those file types show a message saying what is missing.

## Using it

- **Windows:** run `quicklook.exe`, select a file or folder in Explorer or on the desktop and press **Space**.
  A `.lnk` shortcut previews its real target and the status bar shows the real path.
- **Linux (GNOME Files):** run `quicklook`; Files calls our previewer when you press Space
  (the same D-Bus interface as GNOME Sushi; if Sushi is installed it owns that name, so remove or stop it).
  Any other file manager: bind `quicklook %f` to a custom action / shortcut. `quicklook <path>` also works on Windows.
- **Tray menu:** Enable on desktop, Enable in File Explorer (Linux: one *Enabled* switch), **Always pin previews**,
  Hide status bar, Start at login, Add to PATH, Quit.
- **Always pin previews:** previews stay open when you click away, like Quick Look; **Space / Esc / X** close them,
  and Space on a file in the file manager replaces or closes the preview.

## Controls

| Where | Keys / mouse |
|---|---|
| Any preview | **P** or the pin button: keep this window open as a normal window (min / max / close, resize). Space / Esc close an unpinned preview. |
| Images | **Left / Right** browse the images of the folder (wraps around; sorted "img2" before "img10"); pinch or Ctrl+scroll, **Alt+scroll**, **Alt +/-** zoom; Alt+0 fit; double-click 100%; drag to pan |
| SVG | shown rendered (pure Rust, resvg) and browsable with the other images |
| PDF | wheel scrolls all pages; page pill or PgUp/PgDn/Left/Right/Home/End; password prompt with recent passwords |
| Word / PowerPoint | wheel; page pill (Word pages are approximate) |
| Folders / archives | Up/Down, double-click or Enter to open folders, Backspace = up |
| Audio / video | Play/Pause, seek bar, Mute, volume; click the picture to play/pause. Enter or K play/pause (Space too in a hand-pinned window), Left/Right 5 s, +/- volume, M mute, Home restart. Audio: the title-bar icon opens the **mini player** |
| Find | **Ctrl+F** in text, code, Markdown, PDF, Word, Excel and PowerPoint: Enter / Shift+Enter or F3 next / previous, Esc closes |
| HTML | eye = web view (Windows), `</>` = code, arrow = open in browser |

## Notes

- Audio or video comes from the file's tracks, not its extension: a `.webm` / `.mkv` / `.mp4` with only audio is
  shown as audio, and cover art doesn't count as video.
- Video is software-rendered by mpv (same on every platform) with a small read-ahead cache to keep memory low.
- Remembered PDF passwords: Windows encrypts them with DPAPI; on Linux they're in a mode-0600 file and **not encrypted**
  ("Remember" starts unticked there).
- Icons: Phosphor (MIT), `assets/`.
