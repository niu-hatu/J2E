# J2E — live Japanese captions and English translation

<img src="j2e/assets/j2e-256.png" width="120" align="right" alt="J2E icon: a speech bubble with white and cyan caption lines">

J2E is a keyboard-first Windows terminal app that listens to **system playback** through
WASAPI loopback, captions Japanese or English speech locally, translates Japanese captions into
English locally, and saves the finished lines in a searchable history.

Everything runs on your PC. No account, cloud service, API key, or network connection is used
while capturing.

## Download and run

Download **`J2E.exe`** from this repository or the
[latest release](https://github.com/niu-hatu/J2E/releases/latest), save it anywhere, and double-click it.
The executable is a single-file build: it contains the ASR, language-ID, VAD, speaker, and
translation models plus ONNX Runtime.

```powershell
# Optional: run from a terminal
.\J2E.exe

# See all commands
.\J2E.exe --help
```

**First launch** extracts the bundled assets (~195 MB) to `%LOCALAPPDATA%\J2E\models\` and
`%LOCALAPPDATA%\J2E\bin\`. Later launches reuse them. Runtime state, history, exports, and the
single-instance lock stay under `%LOCALAPPDATA%\J2E\`.

- On first launch the single-file build also registers a per-user J2E shortcut in the Windows Start Menu. Set `J2E_NO_START_MENU=1` to skip it.
- No installer, administrator rights, or VC++ redistributable are required.
- This registers the app in the Start Menu; it does not launch J2E automatically at Windows sign-in/boot.
- The build is not code-signed, so Windows SmartScreen may show an “unknown publisher” prompt.
- Windows 10/11 x64 is required. A recent x64 CPU is recommended for live speech recognition.

### Portable-folder mode

If a `models\` folder sits beside the executable, J2E treats that folder as portable data: models,
history, exports, and lock stay beside the exe instead of under `%LOCALAPPDATA%\J2E`. A bundle
loaded from such a folder extracts its assets there.

## What it does

| Area | Behaviour |
|---|---|
| Capture | Default Windows playback endpoint through WASAPI loopback; microphone input is not captured |
| Capture format | 16 kHz mono float32 requested from WASAPI, with a downmix/resample fallback for the endpoint mix format |
| Speech recognition | Local tinyasr streaming session (`ja` and `en` models) with Silero VAD |
| Language selection | Auto detection throughout capture via tinylid, or manually forced Japanese/English |
| Translation | Local ZeroPoint-MT ja→en int8 ONNX model with ONNX Runtime; English captions pass through unchanged |
| Live display | Revisable draft in a three-row ticker; final text moves into the transcript once |
| Speakers | CAM++ embedding clusters with Pokémon display names (up to six); overlapping speakers cannot be separated from one loopback channel |
| History | SQLite WAL database, newest 500 rows loaded, substring filter, copy and text export |

### Live vs finished text

The ticker is a **replaceable draft**. Each new recognition result replaces it, and its fast
English preview is greedy (beam 1). Displayed drafts are not saved as history.

A finalized recognition commit is authoritative: it becomes one Transcript line immediately,
is translated with beam 4 when appropriate, and is written once to SQLite. If a draft remains
open for about six seconds of input, or no audio arrives for about 1.25 seconds, J2E finishes the
current recognizer session so text does not remain stuck in the ticker. This bounded finalization
can occasionally split a continuous thought; a natural recognition commit is still preferred.

When Auto detects a language change, only audio after the last finalized commit is replayed
through the new recognizer, so saved lines are not duplicated or rewritten. The speaker tracker
keeps its capture-wide state. Returning to Auto waits for fresh speech instead of reusing old
evidence.

### Language modes

| Mode | Behaviour |
|---|---|
| **Auto** | Starts from the remembered language, checks recent VAD-gated speech roughly every second, and switches on one strong or two consistent alternate verdicts |
| **JA** | Forced Japanese recognizer; Japanese captions are translated to English when translation is on |
| **EN** | Forced English recognizer; English captions are displayed as source without translation |

Press **`l`** or use **Settings → Language mode** to cycle `AUTO → JA → EN`. A change made while
listening is sent to the recognizer worker. A change made while idle applies to the next capture.

## Tabs

| Tab | Contents |
|---|---|
| **1 Live** | Transcript lines with source and English columns, or one full-width column below 100 columns; fixed three-row live ticker; follow/pause status |
| **2 History** | Saved source/translation pairs, time, speaker name, language, filter, copy, export |
| **3 Devices** | Capture mode, model names, language-ID status, speaker model, translation state, local ONNX Runtime notice |
| **4 Settings** | Editable options and read-only model/runtime information |

## Keyboard reference

| Key | Action |
|---|---|
| `Space` | Start/stop listening (Setup must have finished model loading) |
| `1`–`4`, `Tab`, `Shift+Tab` | Switch tabs |
| `t` | Toggle Japanese→English translation; saved immediately |
| `l` | Cycle live language mode `Auto → JA → EN` |
| `b` | Toggle translation beam width `4 ↔ 1` for newly finished translations |
| `s` | In the narrow Live layout, show spoken source instead of English |
| `j` / `k`, `↓` / `↑` | Scroll Live by one wrapped row, or move History/Settings selection |
| `PgUp` / `PgDn` | Page through Live, or move ten History rows |
| `g` / `G`, `Home` / `End` | Go to top/bottom; `G`/`End` resumes Live follow mode |
| `y` | Copy visible transcript on Live, or the selected line on History |
| `E` | Export visible transcript or filtered History to a text file |
| `c` | Clear the Live **view** only; saved history and in-flight translations are preserved |
| `/` | Open the History filter prompt (Enter applies, Esc clears; terminal paste is supported) |
| `Enter`, `←` / `→` | Change the selected editable Settings row |
| `r` | Show the loopback device notice on Devices |
| `?` | Open/close the context help overlay |
| `q` / `Ctrl+C` | Quit; stops capture and drains the final caption within a bounded deadline |

Mouse support: click tabs, click a History row to select it, click an editable Settings row to
change it, scroll Live/History, and click the `? keys` footer link to open help. Hover fills mark
clickable rows and tabs.

## Settings

Settings are saved immediately in `state.db` under `%LOCALAPPDATA%\J2E\`:

| Row | Setting | Choices / effect |
|---|---|---|
| 1 | **Translate ja→en** | `ON` / `OFF`. Off leaves Japanese captions as source. Displayed immediately and persisted as `translate`. |
| 2 | **Language mode** | `AUTO` / `JA` / `EN`. Persisted as `lang_mode`; Auto is the default. |
| 3 | **Beam width** | `4` for quality or `1` for speed. Persisted as `beam`; affects translations started after the change. |
| 4 | **ASR model** | Read-only: tinyasr `ja.tzf` and `en-es-it-pt.tzf`. |
| 5 | **MT model** | Read-only: ZeroPoint-MT-ja-en-0.06B int8 ONNX. |
| 6 | **Speakers** | Read-only: CAM++ embeddings with Pokémon display names. |
| 7 | **Threads** | Read-only automatic thread count. |
| 8 | **Data folder** | Read-only explanation of portable vs `%LOCALAPPDATA%` storage. |

Additional state stored in `settings`: `last_lang` remembers the last active recognizer language.
The database also records sessions and lines (source, translation, language, speaker ID,
timestamp). Speaker IDs are numeric in SQLite; Pokémon names are display labels only.

## History, copying, and exports

- **`y`** copies either the visible Live transcript or the selected History line using the
  Windows `clip` command. Failures are shown in the status line.
- **`E`** writes a UTF-8 text file under `%LOCALAPPDATA%\J2E\exports\` (or the portable folder).
  Names use local time and add a numeric suffix rather than overwrite an existing same-second
  export.
- **`c`** does not delete database rows. It only moves the Live view cutoff; hidden lines still
  receive their translation and save it to SQLite.
- History filtering is a case-insensitive substring match over source and English, limited to
  the newest 500 rows. **There is no delete/detail view yet.**

## Command-line tools

Run these with `J2E.exe <command>` (any console window is fine; the GUI TUI is the default when
no command is supplied):

| Command | Purpose |
|---|---|
| `J2E.exe --help` | Print the built-in usage text |
| `J2E.exe mt "<Japanese>"` | Translate one sentence with the local MT model |
| `J2E.exe tok "<Japanese>"` | Print source tokenizer IDs |
| `J2E.exe listen-file <wav> [ja\|en]` | Run a 16 kHz mono WAV through LID, ASR, and MT without capture |
| `J2E.exe listen <seconds> [ja\|en]` | Timed live loopback smoke test with drafts, commits, and translation timings |
| `J2E.exe vol [0-100] [mute\|unmute]` | Inspect or set the default output endpoint volume |
| `J2E.exe spk <wav>...` | Speaker-model calibration on WAV files |

Only the TUI and one CLI operation should use the same `%LOCALAPPDATA%\J2E\state.db` at a time;
the TUI holds the single-instance lock.

## Source map

The repository contains the full Rust source and vendored tinyasr engine. Each module has a
single responsibility:

| Module | Responsibility |
|---|---|
| [j2e/src/main.rs](j2e/src/main.rs) | App state, key/mouse handling, tabs, settings persistence, worker message routing, history/export/copy, CLI entry points, single-instance lock, tests |
| [j2e/src/ui.rs](j2e/src/ui.rs) | ratatui renderer: header, Live transcript/ticker, History table, Devices, Settings, footer, help, filter modal, mouse hit regions and hover |
| [j2e/src/theme.rs](j2e/src/theme.rs) | Dark monochrome palette, Tol bright accents, truecolor→xterm-256 fallback, semantic styles, speaker chips |
| [j2e/src/asr.rs](j2e/src/asr.rs) | ASR worker: tinyasr sessions, draft/finalization handoff, ongoing Auto language probing, unfinalized replay, speaker slicing, level meter |
| [j2e/src/audio.rs](j2e/src/audio.rs) | WASAPI loopback capture, mix-format conversion/resampling, short-tail flush, bounded audio queue and stop/join handling |
| [j2e/src/mt.rs](j2e/src/mt.rs) | Unigram tokenizer, target detokenizer, ONNX encoder/decoder beam search, admissible early-stop bound, bounded finals-first MT queue and worker |
| [j2e/src/ort.rs](j2e/src/ort.rs) | Minimal ONNX Runtime C API loader (`onnxruntime.dll`) and tensor helpers |
| [j2e/src/speaker.rs](j2e/src/speaker.rs) | Kaldi-style 80-bin fbank, CAM++ embedding via ONNX Runtime, cosine speaker clustering, Pokémon display names |
| [j2e/src/store.rs](j2e/src/store.rs) | SQLite schema, sessions, lines, settings, history filter, local-time formatting |
| [j2e/src/bundle.rs](j2e/src/bundle.rs) | Single-file support: extracts embedded assets atomically to the data directory and checks the version marker |
| [j2e/build.rs](j2e/build.rs) | Optional `bundle` feature: embeds model files and `onnxruntime.dll` into the executable |
| [vendor/tinyasr/README.md](vendor/tinyasr/README.md) | Vendored tinyasr engine documentation and model/license information |
| [vendor/tinyasr/src/session.rs](vendor/tinyasr/src/session.rs) | Streaming tinyasr session, commit/partial/Eou events |
| [vendor/tinyasr/src/lid/mod.rs](vendor/tinyasr/src/lid/mod.rs) | tinylid language identification |
| [scripts/package.ps1](scripts/package.ps1) | Existing portable-folder/ZIP packaging helper for asset builds |

### Pipeline

```text
WASAPI loopback
  → 16 kHz mono f32 (audio.rs)
  → Silero VAD + tinyasr session (asr.rs, vendor/tinyasr)
      → tinylid probes on 4 s speech windows (Auto only)
      → committed captions → speaker slice (speaker.rs) → Transcript + SQLite
      → replaceable draft → Live ticker → greedy English preview
  → ZeroPoint-MT ja→en (mt.rs, ort.rs)
      → final beam-4 English → Transcript + SQLite
```

## Build from source

Requirements: Windows x64, Rust toolchain with the MSVC target and linker, and the model assets.

```powershell
git clone https://github.com/niu-hatu/J2E.git
cd J2E\j2e
cargo test --locked
cargo build --release --locked
```

The default build produces a small `j2e.exe` that loads assets from `models\`/`bin\` beside
it or from `%LOCALAPPDATA%\J2E`. To build the single-file executable, model files must be
available under `%LOCALAPPDATA%\J2E` or a directory named by `J2E_BUNDLE_DIR`, then run:

```powershell
cargo build --release --locked --features bundle
# target\release\j2e.exe is now the self-contained single file
```

Model binaries are large and are not stored as normal source blobs in this repository. Running
the release executable once extracts them into `%LOCALAPPDATA%\J2E`; alternatively place the
listed files there manually before a local bundle build.

The bundle list is declared in [j2e/build.rs](j2e/build.rs); non-bundled builds compile without
model files. The release profile uses static MSVC CRT, optimization, thin LTO, and strip.

## Limitations and privacy

- **Audio stays local.** No raw audio is stored on disk and nothing is uploaded. Captions and
  translations are stored in `%LOCALAPPDATA%\J2E\state.db` (WAL).
- **Loopback only.** J2E captures the default Windows playback endpoint; there is no microphone
  path or per-application capture.
- **Machine translation and ASR are approximate.** Verify important names, numbers, legal, and
  safety-critical content yourself.
- **Speaker labels are approximate.** They are clustered from voice embeddings and named for
  convenience; similar voices may merge, one voice may split, and overlapping speakers cannot be
  separated from one channel.
- **First-run disk use.** The single-file build extracts roughly 195 MB into the data directory.
  Updating to a new bundle version replaces bundled assets while keeping `state.db` and exports.
- **Not a signed installer.** Windows may show a SmartScreen warning. The per-user Start Menu shortcut is created on first launch; Windows does not auto-run the app at boot.
- **History limits.** Only the newest 500 rows are loaded; there is no History detail or delete UI.
- **Japanese and English only** in this version.

## Third-party components

J2E uses local third-party models and runtime libraries. See
[THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md) for names, licenses, and links.
