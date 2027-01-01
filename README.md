# <img src="https://raw.githubusercontent.com/SoniruSandes/glimpse/main/icons/app.ico" height="36" align="absmiddle">&nbsp;&nbsp;Glimpse (Quick-look) v1.0.1

Spacebar file previewer for **Windows** and **Linux**. Lightwieght and 300+ file formats support.

| Platform | File | Trigger |
|---|---|---|
| Windows 10 / 11, x64 | `windows-x64` | Space in Explorer and on the desktop (keyboard hook) |
| Windows 10 / 11, ARM64 | `windows-arm64` | same |
| Linux x86-64 (X11 / Wayland) | `linux-x64` | Space in **GNOME Files** (Nautilus), or `quicklook <path>` |
| Linux ARM64 | `linux-arm64` | same |

Not supported: Windows 7 / 8 (current Rust, WebView2 and the Windows PDF renderer all need Windows 10+),

## New in 1.0

**Video**

- **Audio waveform:** sound files (and `.webm` / `.mkv` / `.mp4` files that hold only sound) show the **real waveform**
  of the file in the audio player, in the empty space under the title. click or drag the waveform to seek.
  Files that would need more than 256 MiB of temporary data (about 9 hours) get no waveform.
- **Subtitle selection:** a **Subtitles** menu in the status bar of a video (left of *Full screen*): **Off**, every
  embedded subtitle track (named by language, title and format), or **Load subtitle file...** for an external
  `.srt`, `.ass`, `.ssa`, `.vtt` or `.sub`. A subtitle file dropped onto the video loads too. ASS / SSA styling is
  drawn by libass. Key **J** cycles through off and the tracks.
- **Audio track selection:** when a file has more than one audio track (languages, commentary) an **Audio** menu appears
  next to Subtitles. Key **A** switches to the next track.
- **Full screen:** **F11**, or the **Full screen** button at the right end of the status bar. Entering it **pins the
  window**, hides the title bar, status bar and margins and fills the screen; Esc or F11 leave it (the window stays
  pinned). Use J / A there, since the status bar is hidden.

**Windows**

- **Stays on Top:** right-click the title bar of a **pinned** window and tick *Stays on Top* to keep that window above
  every other window (handy for following a tutorial video). It applies to that one window only and is never saved:
  close and reopen it and it is a normal window again. Unpinning clears it.
- **Window size follows the file:** pictures, videos, animated pictures and slides open in a window with their own
  shape (no black bars). A **PDF keeps the normal window size.**
- **Archive card:** `.zip`, `.7z`, `.rar`, `.cbz`, `.cbr`, `.jar`, `.war` and `.apk` open as a card first, like folders,
  with a zipped-folder icon (a folder with a zipper), name, type, file count, unpacked and compressed size and last
  modified. Click the icon to browse the archive and preview its entries. The tray option *Folders: open in folder
  view* skips the card. Archives inside a folder or another archive open straight in the list.

**New file types**

- **Fonts (`.ttf`, `.otf`, `.ttc`):** a type specimen drawn with the font itself, with a box where you **type your own
  sentence or phrase**, a size slider (12 to 200 px), the same text at 12 / 16 / 24 / 36 px, upper / lower case letters and
  digits, and the font's details (family, style, full name, version, designer, glyph count, copyright). Characters the
  font doesn't have are counted and shown as empty boxes. The file is checked first, so a damaged font shows a message.
  (`.woff` / `.woff2` are not supported yet.)

**Pictures**

- **Phone photos open upright:** the EXIF orientation tag of a photo is applied, so a picture taken sideways no longer
  opens rotated.

**Memory and stability**

- **Lower memory use:** the big CJK fallback fonts (tens of MB) are loaded only when a plain-text file really contains
  Chinese / Japanese / Korean characters (other file types load them in the background, as before), and every font is
  held in memory once instead of 3-4 times. A big opaque picture in *No memory limit* mode reuses its decoded buffer
  instead of making a second copy.
- **No memory limit now resets:** it is switched off again every time the app starts (app restart or device restart).
  It is a risky mode on purpose, so the choice is never kept between runs.
- **Markdown shows pictures from the web:** internrt images (README logos, badges, `.svg`, `.png`, `.ico` ...) are 
  downloaded in the background after the document appears (up to 24 pictures of 12 MB each, 10 s each; a GitHub `/blob/` link is
  turned into the raw file). A picture at the start of a heading, such as the app logo before this title, is drawn left of the
  title text at the height of the text. While a picture is loading, or when there is no network, its alt text is shown.
- **Torrent files:** long values such as the magnet link now wrap inside the window, so the copy button and the file
  sizes in the file list are never pushed outside it.
- **Inspector divider:** the line between the content and the Inspector no longer makes the cursor and the line
  flicker next to a scroll bar.
- **Build:** the Windows `PostThreadMessageW` call now spells out its arguments, so it builds with `windows` 0.58.

 **SQLite databases**

`.db`, `.sqlite`, `.sqlite3`, `.db3`, `.s3db`, `.sl3`, `.sqlitedb`, `.gpkg`, `.mbtiles` and `.vscdb` files open in a
read-only database browser. It reads the SQLite file format itself: no library, the file is never
opened for writing or locked, and a `-wal` file next to a live database is applied. Tables and views on the left,
a virtual grid that copes with millions of rows, a Structure tab (columns, keys, indexes, triggers, CREATE statement), 
a detail pane for the selected cell (full text, hex dump, picture preview of image blobs), date hints on timestamp columns,
and Find (Ctrl+F) over the table. A `.db` file that is not SQLite is handled as before.
Not shown: contents of views and virtual tables (needs an SQL engine) and encrypted (SQLCipher) databases.

 **New in 1.0 - Adobe support**

Everything is read by our own small parsers (no Adobe software needed), and only the headers / needed parts of a
file are read, so multi-GB files open at once. The side panel is called the **Inspector**: hidden at first, shown with the button in the title bar (or **L**); the picture moves over to make room. In a Photoshop file the eye icons really show / hide layers (re-composited; effects and adjustment layers aren't re-rendered). With Photoshop installed, an **Open with Photoshop 20xx** button appears. Premiere sequences play with the sound muted while you scrub. After Effects projects can't be rendered, so they stay a summary card.

**Folders** open as a card (icon, items, size, last modified); click the folder to browse it. Tray option *Folders: open in folder view* skips the card.

- **Photoshop (`.psd`, `.psb`, `.psdt`):** new reader instead of the `psd` crate alone. PSB (large documents), CMYK,
  Lab, indexed, bitmap, grayscale, 8 / 16 / 32-bit, RAW / RLE / ZIP. The picture is decoded **straight to a
  reduced size**, so a 30000 px PSB never needs its full pixels in memory. Side panel: size, mode, ppi, print
  size, ICC profile, **layer tree** (groups, visibility, opacity, blend mode, clipping, fx, adjustment type,
  smart objects), **text layer contents**, fonts, linked / embedded smart objects, who saved it. Files saved
  without "Maximize Compatibility" fall back to flattening the layers, then to the stored thumbnail.
- **Illustrator (`.ai`, `.ait`, `.eps`):** PDF-compatible files as before, now with a side panel from the file's
  XMP: artboard size and count, colour mode, **swatches** (with colours), **fonts**, spot-colour plates, save
  history. Files saved *without* PDF compatibility show their embedded thumbnail instead of an error; EPS files
  show their embedded preview (DOS-EPS TIFF or XMP thumbnail).
- **InDesign (`.indd`, `.indt`):** the embedded thumbnail plus the same side panel (pages, fonts, swatches).
- **Premiere Pro (`.prproj`):** sequences with a **timeline drawn from the real clips** (tracks, clips, offline
  media in red) and a media list that says what is online, offline, or **found next to the project** (smart
  relink by file name). **Play sequence** plays the edit as one video: the topmost clip at every moment is cut
  together as an mpv EDL and played by the built-in player, sound included; click the timeline to seek, the
  red playhead follows. Not rendered: effects, transitions, speed changes, stills, titles, nested sequences,
  multi-track audio mixing (the preview lists what was left out).
- **After Effects (`.aep`):** now also the **layers of every composition** (click a comp: name, type, source,
  in / out bar), **footage link check** (found / found next to the project / missing), and the thumbnail After
  Effects stores in the project's XMP when there is one.
- **Packages:** Motion Graphics Templates (`.mogrt`), `.aegraphic`, Adobe XD (`.xd`) and `.idml` show their
  preview image when they contain one, else the archive listing.


## Run-time pieces that aren't in the executable

| Need | Windows | Linux |
|---|---|---|
| Audio / video (also the waveform, subtitles and audio tracks) | `libmpv-2.dll` next to `quicklook.exe` (a "libmpv" / mpv-dev build from mpv.io) | `libmpv2` (or `libmpv1`) from your package manager |
| PDF | built in (Windows.Data.Pdf) | `libpdfium.so` next to the executable (CI adds it to the Linux packages) |
| Tray icon | built in | GTK 3 + `libayatana-appindicator3` |
| HTML web view | WebView2 (included with Windows 11 and current Windows 10) | not available; code view + "Open in browser" |

Without libmpv / libpdfium everything else works; those file types show a message saying what is missing.

## Using it

- **Windows:** run `quicklook.exe`, select a file or folder in Explorer or on the desktop and press **Space**.
- **Linux (GNOME Files):** run `quicklook`; Files calls our previewer when you press Space
  (the same D-Bus interface as GNOME Sushi; if Sushi is installed it owns that name, so remove or stop it).
  Any other file manager: bind `quicklook %f` to a custom action / shortcut. `quicklook <path>` also works on Windows.
- **Tray menu:** Enable on desktop, Enable in File Explorer (Linux: one *Enabled* switch), **Always pin previews**,
  Hide status bar, **Folders: open in folder view** (skips the folder and archive cards), **No memory limit: Enable /
  Disable** (switched off again at every start), Start at login, Add to PATH, Quit.
- **Always pin previews:** previews stay open when you click away, like Quick Look; **Space / Esc / X** close them,
  and Space on a file in the file manager replaces or closes the preview.

## Controls

| Where | Keys / mouse |
|---|---|
| Text and code | Drag to select (scrolls at the edges); double-click word, **Ctrl+click** sentence, triple-click paragraph, **Shift+click** extends; **Ctrl+A** all, **Ctrl+C** copy |
| Any preview | **F1** shows the shortcuts for the open file. **F2** hides / shows the status bar (remembered). **P** or the pin button: keep this window open as a normal window. Space / Esc close an unpinned preview. **Right-click the title bar of a pinned window:** *Stays on Top*. |
| Images | Phone photos open upright (EXIF orientation). **Left / Right** browse the images of the folder (wraps around), **in the order the file manager shows them** (Explorer's current sort; GNOME Files' setting for the folder; else newest first); pinch or Ctrl+scroll, **Alt+scroll**, **Alt +/-** zoom; Alt+0 fit; double-click 100%; drag to pan |
| SVG | shown rendered (pure Rust, resvg) and browsable with the other images |
| PDF | wheel scrolls all pages; page pill or PgUp/PgDn/Left/Right/Home/End; password prompt with recent passwords. And D to change the page theme |
| Word / PowerPoint | wheel; page pill (Word pages are approximate) |
| Folders / archives | Click the card's icon to browse. Up/Down, double-click or Enter to open folders, Backspace = up |
| Audio / video | Play/Pause, seek bar, Mute, volume; click the picture to play/pause. Enter or K play/pause (Space too in a hand-pinned window), Left/Right 5 s, +/- volume, M mute, Home restart. **F11** full screen, **J** cycle subtitles, **A** next audio track (menus in the status bar). Audio: live seven-band music bars; the title-bar icon opens the **mini player** |
| Fonts | Type in the box to try your own text; typing never closes the preview |
| Find | **Ctrl+F** in text, code, Markdown, PDF, Word, Excel and PowerPoint: Enter / Shift+Enter or F3 next / previous, Esc closes |
| HTML | eye = web view (Windows), `</>` = code, arrow = open in browser |
| 3D | **F1** or **H** shows the keyboard controls |

## Memory limits

Previews have size caps so one huge file cannot use up your memory. The tray switch **No memory limit** lifts the caps marked *Yes* below. It switches itself off again every time the app starts (app restart or device restart), so it has to be turned on each time. The graphics card's texture size is never lifted. The full table, with every format, is on the website → [Formats](https://glimpse.freedev.app/#formats).

| Kind | Normal limit | Lifted? |
|---|---|---|
| Pictures (PNG, JPEG, GIF, WebP, BMP, TIFF, ICO) | Shown at up to 4096 px on the longest side; decoder working memory 512 MiB | Yes |
| HEIC / AVIF, JPEG XL, PSD / PSB | HEIC / AVIF 240 MP; JPEG XL 256 MiB and 120 MP; PSD / PSB 512 MiB and 120 MP | Yes |
| Photoshop / Illustrator / InDesign | Composite reduced to 4096 px; Photoshop layers at up to 2048 px with a 700 MiB budget | Yes |
| Text and code | 1 MiB and 20,000 lines | Yes |
| Excel / CSV | 5,000 rows and 60 columns per sheet | Yes |
| Word / PowerPoint | Word 5,000 blocks; PowerPoint 300 slides | Yes |
| Markdown pictures | 24 per document; web pictures also 12 MB and 10 seconds each | Yes (web limits stay) |
| Archives and folders | 50,000 archive entries listed; 256 MiB per previewed entry; 20,000 folder entries | Yes |
| 3D models | 1 GB hard limit; files above 256 MB ask for confirmation | Yes |
| Fixed in the code | SQLite cells 2 MiB (grid) / 32 MiB (detail); fonts 96 MiB; video up to 1920 px wide; audio waveform skipped above 256 MiB of temporary data (about 9 hours); Find 20,000 hits (PDF 5,000); After Effects projects; FBX unpacked data 300 MiB | No |

## Notes

- Full support format list availble on the website → [Formats](https://glimpse.freedev.app/#formats)
- Audio or video comes from the file's tracks, not its extension: a `.webm` / `.mkv` / `.mp4` with only audio is
  shown as audio, and cover art doesn't count as video.
- The audio waveform needs libmpv too
- Video is software-rendered by mpv (same on every platform) with a small read-ahead cache to keep memory low.
- Remembered PDF passwords: Windows encrypts them with DPAPI; on Linux they're in a mode-0600 file and **not encrypted**
  ("Remember" starts unticked there).
- Memory: pictures are shown at up to 4096 px by default; with integrated graphics (shared video memory) texture memory counts
  as normal RAM, so that cap is the lighter choice.
- **Colour handling (pictures):** Pictures are decoded to 8 bits per channel (RGB, or RGBA when there is transparency) and treated as sRGB. Embedded colour profiles (ICC) are not applied, so a wide-gamut photo (Adobe RGB, Display P3) can look a little duller than in a colour-managed viewer. 16-bit pictures are reduced to 8 bits, and CMYK JPEGs are converted to RGB by the decoder. JPEG XL asks its decoder for sRGB. The phone's EXIF orientation tag is applied. Reduced pictures use a bilinear (triangle) filter.
- Icons: Phosphor (MIT), `assets/`.

## Torrent files (.torrent)

`.torrent` files open as a metadata preview. Nothing is downloaded and no tracker or peer is contacted. It shows name, file count and total size, the info hash (SHA-1, computed in the app), v1 / v2 / hybrid version, piece count and size, private flag, creation date, creator, comment, a copyable magnet link, trackers by tier, web seeds, DHT nodes and a filterable file list. v2-only torrents list their files but show no info hash or magnet link.

## Previous Release Notes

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

## New in 0.7

- **Player:** the played part of the seek and volume bars is coloured; video controls appear over the picture
  while the mouse moves (or when paused) and fade out; the window takes the video's shape (no black bars);
  audio opens a compact 630 x 380 player.
- **Touchpad gestures over the player:** two-finger swipe up / down = volume, left / right = seek (a swipe across
  the seek bar moves half the track). Directions follow your system's touchpad scroll setting.
- **Markdown:** syntax-highlighted code with a copy button, an outline panel with section tracking, Find (Ctrl+F),
  `#anchor` links, front matter shown as a card, text size (Ctrl/Alt +/-, Ctrl+wheel).
- **Icons:** `icons/tray.ico`, `icons/app.ico`, `icons/window.png` (see `icons/README.txt`).