# J2E — live Japanese ↔ English captions and translation

<img src="j2e/assets/j2e-256.png" width="120" align="right" alt="J2E icon: a speech bubble with white and cyan caption lines">

J2E is a keyboard-first Windows terminal app that listens to **system playback** through
WASAPI loopback, captions mixed Japanese and English speech locally, translates whichever source
language does not match the selected output language, and saves the finished lines in a searchable
history.

Everything runs on your PC. No account, cloud service, API key, or network connection is used
while capturing.

## Download and run

Download **`J2E.exe`** from this repository or the
[latest release](https://github.com/niu-hatu/J2E/releases/latest), save it anywhere, and double-click it.
The executable is a deflate-compressed single-file build (~209 MiB): it contains the ASR,
language-ID, VAD, speaker, and translation models plus ONNX Runtime.

```powershell
# Optional: run from a terminal
.\J2E.exe

# See all commands
.\J2E.exe --help
```

**First launch** extracts the bundled assets (~262 MB) to `%LOCALAPPDATA%\J2E\models\` and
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
| Language selection | Strict binary ja/en detection throughout capture via tinylid, using only fresh speech since the last confirmed decision; no third-language Auto mode |
| Translation | Local ZeroPoint-MT ja→en and en→ja int8 ONNX models with ONNX Runtime; the active mode (`JA→EN` or `EN→JA`) decides the translation direction and which source passes through |
| Modes | **JA→EN**: JA translated → EN, EN passed through · **EN→JA**: EN translated → JA, JA passed through |
| Live display | Revisable draft in a three-row ticker; final text moves into the transcript once |
| Speakers | CAM++ embedding clusters with Pokémon display names and distinct colour badges/gutters (up to six); overlapping speakers cannot be separated from one loopback channel |
| History | SQLite WAL database, newest 500 rows loaded, substring filter, copy and text export |

### Live vs finished text

The ticker is a **replaceable draft**. Each new recognition result replaces it, and its fast
output preview is greedy (beam 1). Displayed drafts are not saved as history.

A finalized recognition commit is authoritative: it becomes one Transcript line immediately,
is translated with beam 4 when appropriate, and is written once to SQLite. If a draft remains
open for about six seconds of input, or no audio arrives for about 1.25 seconds, J2E finishes the
current recognizer session so text does not remain stuck in the ticker. This bounded finalization
can occasionally split a continuous thought; a natural recognition commit is still preferred.

When the binary detector confirms a language change, only audio after the last finalized
commit is replayed through the new recognizer, so saved lines are not duplicated or rewritten.
The speaker tracker keeps its capture-wide state.

### Modes

Both modes recognize mixed English and Japanese speech utterance by utterance. The mode is the
translation direction; it does not force a single recognizer or require an ASR restart.

| Mode | Japanese speech | English speech |
|---|---|---|
| **JA→EN** (default) | Translated to English | Passed through as English |
| **EN→JA** | Passed through as Japanese | Translated to Japanese |

Press **`l`** or use **Settings → Mode** to toggle `JA→EN ↔ EN→JA`. A change made while
listening keeps capture running, updates the ticker preview direction, and applies to newly
finished lines; already settled lines and history are not rewritten.

`t` toggles translation **ON/OFF** without changing the mode: with translation off, captions in
the translating direction stay as spoken source text; a pass-through caption is unchanged.
*Settings → Mode* sets the direction; *Settings → Translation (t)* is the temporary on/off switch.

Language detection is deliberately constrained to Japanese and English: tinylid probabilities are
renormalised between `ja` and `en`, only VAD-gated fresh speech since the last decision is
classified, active-language evidence resets the window so an old utterance cannot drown out a new
one, and a change needs either one strong verdict or two consistent moderate verdicts.

## Tabs

| Tab | Contents |
|---|---|
| **1 Live** | Speaker header with filled colour badge, coloured row gutters, fixed-width language tag, aligned source/output columns (one full-width column below 100 columns), fixed three-row live ticker, follow/pause status |
| **2 History** | Saved source/output pairs, time, colour speaker badge, source language, filter, copy, export |
| **3 Settings** | Editable options followed by the combined **Device & models** summary: loopback endpoint/format, capture state, ASR/language-ID models, speaker model, MT model/state, and local ONNX Runtime notice |

## Keyboard reference

| Key | Action |
|---|---|
| `Space` | Start/stop listening (Setup must have finished model loading) |
| `1`–`3`, `Tab`, `Shift+Tab` | Switch tabs (`Live` · `History` · `Settings`) |
| `j` / `k`, `↓` / `↑` | Scroll Live by one wrapped row, or move History/Settings selection |
| `PgUp` / `PgDn` | Page through Live, or move ten History rows |
| `g` / `G`, `Home` / `End` | Go to top/bottom; `G`/`End` resumes Live follow mode |
| `t` | Toggle translation ON/OFF; the translation direction still follows the active `JA→EN` / `EN→JA` mode; saved immediately |
| `l` | Toggle mode `JA→EN ↔ EN→JA` |
| `y` | Copy visible transcript on Live, or the selected line on History |
| `c` | Clear the Live **view** only; saved history and in-flight translations are preserved |
| `/` | Open the History filter prompt (Enter applies, Esc clears; terminal paste is supported) |
| `Enter`, `←` / `→` | Change the selected editable Settings row |
| `s` | In the narrow Live layout, show spoken source instead of the translated output |
| `b` | Toggle translation beam width `4 ↔ 1` for newly finished translations |
| `E` | Export visible transcript or filtered History to a text file |
| `r` | Show the loopback device notice on Settings |
| `q` / `Ctrl+C` | Quit; stops capture and drains the final caption within a bounded deadline |
| `?` | Open/close the context help overlay |

Mouse support: click tabs (three tabs: Live, History, Settings), click a History row to select
it, click an editable Settings row to change it, scroll Live/History, and click the `? keys`
footer link to open help. Hover fills mark clickable rows and tabs.

## Settings

Settings are saved immediately in `state.db` under `%LOCALAPPDATA%\J2E\`. The same tab also
shows the compact **Device & models** block (capture loopback/format/state, ASR + language-ID,
speaker model, MT model/state):

| Row | Setting | Choices / effect |
|---|---|---|
| 1 | **Translation (`t`)** | `ON` / `OFF`. Off leaves translated-direction captions as source; the mode direction is unchanged. Persisted as `translate`. |
| 2 | **Mode** | `JA→EN` or `EN→JA`. Persisted as `output_mode` (`ja-en` / `en-ja`); `JA→EN` is the default. |
| 3 | **Mode rule** | Read-only summary of the active pass-through/translation direction. |
| 4 | **Beam width** | `4` for quality or `1` for speed. Persisted as `beam`; affects translations started after the change. |
| 5 | **ASR model** | Read-only: tinyasr `ja.tzf` and `en-es-it-pt.tzf`. |
| 6 | **MT model** | Read-only: paired ZeroPoint-MT 0.06B int8 models (`ja→en` and `en→ja`). |
| 7 | **Speakers** | Read-only: CAM++ clusters with Pokémon names and matching speaker colours. |
| 8 | **Threads** | Read-only automatic thread count. |
| 9 | **Data folder** | Read-only explanation of portable vs `%LOCALAPPDATA%` storage. |

Additional state stored in `settings`: `last_lang` remembers the last active recognizer language.
The database also records sessions and lines (source, output, source language, speaker ID,
timestamp). Speaker IDs are numeric in SQLite; Pokémon names and colours are display labels only.

## History, copying, and exports

- **`y`** copies either the visible Live transcript or the selected History line using the
  Windows `clip` command. Failures are shown in the status line.
- **`E`** writes a UTF-8 text file under `%LOCALAPPDATA%\J2E\exports\` (or the portable folder).
  Names use local time and add a numeric suffix rather than overwrite an existing same-second
  export.
- **`c`** does not delete database rows. It only moves the Live view cutoff; hidden lines still
  receive their translation and save it to SQLite.
- History filtering is a case-insensitive substring match over source and output, limited to
  the newest 500 rows. **There is no delete/detail view yet.**

## Command-line tools

Run these with `J2E.exe <command>` (any console window is fine; the GUI TUI is the default when
no command is supplied):

| Command | Purpose |
|---|---|
| `J2E.exe --help` | Print the built-in usage text |
| `J2E.exe mt [ja\|en] "<text>"` | Translate one sentence with the local MT model (`ja` default ja→en; `en` gives en→ja) |
| `J2E.exe tok [ja\|en] "<text>"` | Print source tokenizer IDs for the chosen direction |
| `J2E.exe listen-file <wav> [ja\|en]` | Run a 16 kHz mono WAV through LID, ASR, and MT without capture |
| `J2E.exe listen <seconds> [ja-en\|en-ja]` | Timed live loopback smoke test with drafts, commits, and mode translation timings |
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
| [j2e/src/ui.rs](j2e/src/ui.rs) | ratatui renderer: header, aligned Live transcript with speaker headers/badges/coloured gutters, ticker, History table, combined Settings + Device & models tab, footer, help, filter modal, mouse hit regions and hover |
| [j2e/src/theme.rs](j2e/src/theme.rs) | Dark monochrome palette, Tol bright accents, truecolor→xterm-256 fallback, semantic styles, speaker colour palette, filled badges and row gutters |
| [j2e/src/asr.rs](j2e/src/asr.rs) | ASR worker: tinyasr sessions, draft/finalization handoff, strict binary ja/en fresh-speech probing, unfinalized replay, speaker slicing, level meter |
| [j2e/src/audio.rs](j2e/src/audio.rs) | WASAPI loopback capture, mix-format conversion/resampling, short-tail flush, bounded audio queue and stop/join handling |
| [j2e/src/mt.rs](j2e/src/mt.rs) | Paired ja→en/en→ja ZeroPoint models, Unigram tokenizer, target detokenizer, ONNX encoder/decoder beam search, admissible early-stop bound, bounded finals-first MT queue and worker |
| [j2e/src/ort.rs](j2e/src/ort.rs) | Minimal ONNX Runtime C API loader (`onnxruntime.dll`) and tensor helpers |
| [j2e/src/speaker.rs](j2e/src/speaker.rs) | Kaldi-style 80-bin fbank, CAM++ embedding via ONNX Runtime, cosine speaker clustering, Pokémon display names (identity clustering; no gender classifier) |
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
      → tinylid strict binary ja/en on fresh speech (every 0.5 s)
      → committed captions → speaker slice (speaker.rs) → Transcript + SQLite
      → replaceable draft → Live ticker → greedy output preview
  → ZeroPoint-MT ja→en or en→ja chosen by mode (mt.rs, ort.rs)
      → final beam-4 output text → Transcript + SQLite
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
  separated from one channel. CAM++ is a speaker-identity model with no male/female head, so
  Pokémon names are not assigned by inferred gender; each cluster gets a stable name and colour.
- **First-run disk use.** The single-file build unpacks roughly 262 MB raw (~208 MiB packed) into the data directory; unpacking reads and writes the models once.
  Updating to a new bundle version replaces bundled assets while keeping `state.db` and exports.
- **Not a signed installer.** Windows may show a SmartScreen warning. The per-user Start Menu shortcut is created on first launch; Windows does not auto-run the app at boot.
- **History limits.** Only the newest 500 rows are loaded; there is no History detail or delete UI.
- **Japanese and English only** in this version.

## Third-party components

J2E uses local third-party models and runtime libraries. See
[THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md) for names, licenses, and links.
