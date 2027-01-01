# J2E — live Japanese ↔ English captions and translation

<img src="j2e/assets/j2e-256.png" width="120" align="right" alt="J2E icon">

J2E is a keyboard-first Windows terminal app that captures **system audio** through WASAPI
loopback, transcribes mixed Japanese and English speech locally, translates by the active mode,
and saves finished lines to searchable history.

Everything runs on your PC. No account, cloud service, API key, or network connection is used
during capture.

## Download and run

Download **`J2E.exe`** from the [latest release](https://github.com/niu-hatu/J2E/releases/latest),
save it anywhere, and double-click it.

```powershell
.\J2E.exe          # open the TUI
.\J2E.exe --help   # CLI usage
```

- Single-file build: **~209 MiB**, with deflate-compressed models and ONNX Runtime embedded.
- **First launch** unpacks ~262 MB raw into `%LOCALAPPDATA%\J2E\models\` and `%LOCALAPPDATA%\J2E\bin\`
  (about 2 s). Later launches reuse them.
- First launch also adds a per-user **J2E** shortcut to the Start Menu. Set `J2E_NO_START_MENU=1`
  to skip it. It does not auto-start at Windows sign-in.
- No installer, administrator rights, or VC++ redistributable is required.
- Windows 10/11 x64 is required. The build is unsigned, so SmartScreen may warn.
- State, history, exports, and the single-instance lock stay in `%LOCALAPPDATA%\J2E`.
- If a `models\` folder sits beside the exe, that folder becomes the portable data folder instead.

## Modes

Both modes recognize Japanese and English utterance by utterance. The mode sets the translation
direction; it does not force one recognizer or restart capture.

| Mode | Japanese speech | English speech |
|---|---|---|
| **JA→EN** (default) | Translated to English | Passes through as English |
| **EN→JA** | Passes through as Japanese | Translated to Japanese |

- **`l`** toggles `JA→EN ↔ EN→JA`. Settled lines and history are not rewritten.
- **`t`** toggles translation **ON/OFF** without changing the mode. With it off, captions in the
  translating direction stay as spoken source text.
- Language detection is strictly binary `ja`/`en` via tinylid, restricted to fresh VAD-gated speech
  since the last decision. A confirmed change replays only audio after the last finalized commit.

Drafts appear in a replaceable three-row ticker with a greedy preview; finalized commits become
transcript lines once, are translated with beam 4, and are written to SQLite. If speech remains
open for ~6 seconds, or no audio arrives for ~1.25 seconds, J2E finalizes the current recognizer.

## Tabs

| Tab | Contents |
|---|---|
| **1 Live** | Speaker badges and coloured gutters, aligned source/output columns (single column below 100 cols), live ticker |
| **2 History** | Saved source/output pairs, time, speaker badge, language, filter, copy, export |
| **3 Settings** | Editable options plus a compact **Device & models** summary |

## Controls

| Key | Action |
|---|---|
| `Space` | Start / stop listening |
| `1`–`3`, `Tab`, `Shift+Tab` | Switch tabs |
| `j` / `k`, `↓` / `↑` | Scroll Live / move History or Settings selection |
| `PgUp` / `PgDn` | Page Live / move ten History rows |
| `g` / `G`, `Home` / `End` | Top / bottom; `G` / `End` resumes Live follow |
| `t` | Toggle translation ON/OFF |
| `l` | Toggle mode `JA→EN ↔ EN→JA` |
| `y` | Copy visible Live transcript or selected History line |
| `c` | Clear Live view only (saved history and in-flight translations remain) |
| `/` | Filter History (Enter applies, Esc clears; paste supported) |
| `Enter`, `←` / `→` | Change selected editable Settings row |
| `s` | Narrow Live: show spoken source instead of output |
| `b` | Toggle translation beam width `4 ↔ 1` for new translations |
| `E` | Export visible transcript or filtered History |
| `r` | Show loopback device notice on Settings |
| `q` / `Ctrl+C` | Quit; drains the final caption within a bounded deadline |
| `?` | Toggle help overlay |

Mouse: click tabs, select History rows, change editable Settings rows, scroll Live/History, and
click the `? keys` footer link for help. Hover marks clickable targets.

## Settings

Settings save immediately to `state.db`:

| Row | Setting | Effect |
|---|---|---|
| 1 | **Translation (`t`)** | `ON` / `OFF` (`translate`) |
| 2 | **Mode** | `JA→EN` / `EN→JA` (`output_mode`: `ja-en` / `en-ja`) |
| 3 | **Mode rule** | Read-only direction/pass-through summary |
| 4 | **Beam width** | `4` quality / `1` speed (`beam`) |
| 5 | **ASR model** | Read-only tinyasr `ja` + `en` models |
| 6 | **MT model** | Read-only ZeroPoint-MT 0.06B int8 `JA↔EN` |
| 7 | **Speakers** | Read-only CAM++ clusters, Pokémon names, colours |
| 8 | **Threads** | Read-only automatic thread count |
| 9 | **Data folder** | Read-only portable vs `%LOCALAPPDATA%` storage |

Below the setting rows, the same tab shows a read-only **Device & models** block: capture
device/format/state, ASR/language-ID, speaker model, and MT state.

`last_lang` remembers the last source language. Speaker IDs are numeric in SQLite; Pokémon names
and colours are display labels only.

## History, copying, and exports

- `y` copies the visible transcript or selected History line through Windows `clip`.
- `E` writes UTF-8 text under `%LOCALAPPDATA%\J2E\exports\` (or the portable folder) and adds a
  numeric suffix instead of overwriting.
- `c` only changes the Live view cutoff; hidden lines still receive translations and save them.
- History keeps the newest 500 rows; filtering is a case-insensitive substring match over source
  and output. There is no delete or detail view yet.

## Command-line tools

| Command | Purpose |
|---|---|
| `J2E.exe --help` | Show usage |
| `J2E.exe mt [ja\|en] "<text>"` | Translate one sentence (`ja` default ja→en; `en` gives en→ja) |
| `J2E.exe tok [ja\|en] "<text>"` | Print source tokenizer IDs |
| `J2E.exe listen-file <wav> [ja\|en]` | Run a 16 kHz mono WAV through LID, ASR, and MT |
| `J2E.exe listen <seconds> [ja-en\|en-ja]` | Timed live loopback smoke test |
| `J2E.exe vol [0-100] [mute\|unmute]` | Inspect or set output endpoint volume |
| `J2E.exe spk <wav>...` | Speaker-model calibration |

The TUI holds the single-instance lock; avoid using another CLI command against the same
`state.db` at the same time.

## Source map

| Module | Responsibility |
|---|---|
| [j2e/src/main.rs](j2e/src/main.rs) | App state, input/tabs, settings, worker routing, history/export/copy, CLI, lock, tests |
| [j2e/src/ui.rs](j2e/src/ui.rs) | ratatui renderer: Live, History, combined Settings + Device & models, footer, help, mouse hits |
| [j2e/src/theme.rs](j2e/src/theme.rs) | Palette, truecolor/xterm-256 fallback, semantic styles, speaker colours |
| [j2e/src/asr.rs](j2e/src/asr.rs) | tinyasr sessions, finalization, binary ja/en probing, replay, speaker slices |
| [j2e/src/audio.rs](j2e/src/audio.rs) | WASAPI loopback capture, mix-format conversion/resampling, bounded audio queue |
| [j2e/src/mt.rs](j2e/src/mt.rs) | Paired ZeroPoint-MT models, tokenizer, beam search, bounded finals-first worker |
| [j2e/src/ort.rs](j2e/src/ort.rs) | ONNX Runtime C API loader and tensor helpers |
| [j2e/src/speaker.rs](j2e/src/speaker.rs) | Kaldi fbank, CAM++ embedding, cosine clustering, Pokémon display names |
| [j2e/src/store.rs](j2e/src/store.rs) | SQLite schema, sessions, lines, settings, history filter, local time |
| [j2e/src/bundle.rs](j2e/src/bundle.rs) | Atomic asset unpacking, bundle version marker, Start Menu shortcut |
| [j2e/build.rs](j2e/build.rs) | `bundle` feature: deflate and embed model files + `onnxruntime.dll` |
| [vendor/tinyasr/README.md](vendor/tinyasr/README.md) | Vendored tinyasr engine and model/license information |
| [scripts/package.ps1](scripts/package.ps1) | Portable-folder/ZIP packaging helper |

### Pipeline

```text
WASAPI loopback → 16 kHz mono f32
  → Silero VAD + tinyasr (ja/en) + binary ja/en tinylid probe on fresh speech
  → speaker slice (CAM++) → transcript + SQLite; draft → live ticker
  → ZeroPoint-MT ja→en or en→ja by mode → beam-4 output → transcript + SQLite
```

## Build from source

Requirements: Windows x64, Rust with MSVC linker/toolchain, and model assets.

```powershell
git clone https://github.com/niu-hatu/J2E.git
cd J2E\j2e
cargo test --locked
cargo build --release --locked
```

The default build produces a small `j2e.exe` that loads assets from `models\` / `bin\` beside it
or from `%LOCALAPPDATA%\J2E`. To build the single-file executable, put the asset files under
`%LOCALAPPDATA%\J2E` or a directory named by `J2E_BUNDLE_DIR`, then run:

```powershell
cargo build --release --locked --features bundle
# target\release\j2e.exe is the self-contained single file
```

The bundle list is in [j2e/build.rs](j2e/build.rs); model binaries are not normal Git source blobs.
Running the release executable once unpacks them for local builds. The release profile uses static
MSVC CRT, optimization, thin LTO, and strip; flate2/miniz_oxide compress embedded assets.

## Limitations and privacy

- **Local only:** no raw audio is saved or uploaded; captions and translations stay in `state.db`.
- **Loopback only:** default playback endpoint, no microphone or per-application capture.
- **Approximate models:** verify names, numbers, legal, and safety-critical content yourself.
- **Speakers are approximate:** CAM++ clusters voices and assigns Pokémon names/colours; similar
  voices may merge, one voice may split, and overlapping speakers cannot be separated from one
  loopback channel. CAM++ has no male/female head, so names are not assigned by inferred gender.
- **Disk use:** first unpack uses ~262 MB raw; bundle updates replace assets while preserving
  `state.db` and exports. Unpacking adds roughly 2 s only on first run or bundle change.
- **History limit:** newest 500 rows, no detail/delete UI.
- **Japanese and English only** in this version.

## Third-party components

See [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md) for bundled models, licenses, and links.
