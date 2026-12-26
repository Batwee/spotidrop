# SpotiDrop

**Windows:** [**download the latest SpotiDrop.exe**](https://github.com/Batwee/spotidrop/releases/latest/download/SpotiDrop.exe) — one click, no build required.

SpotiDrop is a small desktop app (Rust, single binary). Give it a **Spotify playlist
URL** — or an [Exportify](https://exportify.net) **CSV export** — and it builds a
clean audio folder: normalized file names, ID3v2 / Vorbis tags, embedded cover art
and a JSON run report.

> **No DRM circumvention.** Spotify encrypts its streams. SpotiDrop never touches
> that stream: it only reads public **metadata** (official API or CSV export), then
> delegates audio retrieval to configurable *providers* (local library, `yt-dlp`, or
> an external tool you supply).

> The crate and binary are named `playlist-to-mp3`.

## Availability

| Platform | Status | Download |
| --- | --- | --- |
| **Windows** (x64) | ✅ Available | [SpotiDrop.exe](https://github.com/Batwee/spotidrop/releases/latest/download/SpotiDrop.exe) |
| **Windows** (ARM64) | ✅ Available | [SpotiDrop-arm64.exe](https://github.com/Batwee/spotidrop/releases/latest/download/SpotiDrop-arm64.exe) |
| **macOS** (Apple Silicon) | ✅ Available | [SpotiDrop-macos-universal.zip](https://github.com/Batwee/spotidrop/releases/latest/download/SpotiDrop-macos-universal.zip) |
| **Linux** | ⏳ Not released yet | — |

The links above always point to the latest release, so a single click downloads the
right build for your platform. The macOS build is a universal binary (Apple Silicon
+ Intel), but only **Apple Silicon** is confirmed — **Intel is not confirmed**. The
macOS download is a `.zip` containing **SpotiDrop.app**: unzip it and drag the app
into *Applications*. The app is not notarized, so macOS blocks the first launch: try
to open it, click **Done** on the warning, then go to **System Settings → Privacy &
Security**, scroll all the way down and click **Open Anyway**. You can also build
from source on any platform (see [Build](#build)).

## How it works

1. **Metadata** (`spotify.rs`, `csv_source.rs`) — two input paths:
   * the **official Spotify API** (*Client Credentials*): title, artists, album,
     track number, duration, ISRC, cover art (with a fallback to the public page —
     Open Graph tags + `__NEXT_DATA__` — when no credentials are set);
   * an **Exportify CSV export** (`--csv`), which needs no credentials and doubles
     as the test path: columns `Track Name`, `Artist Name(s)`, `Album Name`,
     `Duration (ms)`, `ISRC`, `Track URI`…
2. **Audio resolution** (`provider/`, `matcher.rs`, `query.rs`) — the
   `AudioSourceProvider` trait makes sources interchangeable. Candidates are ranked
   by a **match score** (title, artists, duration) that penalizes `remix`, `live`,
   `edit`, etc. Queries are tried in three passes: **title + artist as-is**, then
   **without parentheses** (`feat.`, `remastered`…), then **title only**. A pulled
   file whose source is not official (clip, live, cover…) is written but marked
   **uncertain**.
3. **Tags** (`tagger.rs`, `fs_organizer.rs`) — normalized renaming, ID3v2 / Vorbis
   tags, cover art, then a `report.json`.

Everything runs on a bounded pool (`tokio`) with rate limiting, exponential-backoff
retries and clean cancellation.

## Requirements

- Rust stable (≥ 1.82) — to build from source.
- Spotify application credentials (*Client Credentials*) for the official API:
  <https://developer.spotify.com/dashboard> — **optional** if you use an Exportify
  CSV export.
- **`yt-dlp`** and **`ffmpeg`** on the `PATH` to download audio from the internet
  (`yt-dlp` provider). YouTube also needs a **JavaScript runtime** — **Deno** is
  enabled by default — otherwise extraction fails (`HTTP 403`).
- **At least one audio source configured** (see
  [Environment variables](#environment-variables)): without a provider, the
  pipeline stops with an explicit message.

## Build

```bash
cargo build --release
# binary: target/release/playlist-to-mp3(.exe)
```

## GUI

Launch the binary **without** `--url` or `--csv`:

```bash
playlist-to-mp3
```

The dark, minimalist interface lets you enter a URL *or* pick an Exportify CSV file,
then set the output folder, format, naming, layout, concurrency and the minimum
score, follow live progress and cancel at any time. A demo playlist lets you try the
UI without a network connection.

## CLI

Passing `--url` **or** `--csv` switches to automated (headless) mode:

```bash
# Try it with an Exportify CSV export (no Spotify credentials required)
playlist-to-mp3 --csv "C:/Users/Admin/Desktop/guitar_live.csv" --out ./out --format wav

# From a Spotify URL
playlist-to-mp3 --url "https://open.spotify.com/playlist/37i9dQZF1DXcBWIGoYBM5M" --out ./out

# Full control
playlist-to-mp3 \
  --csv "playlist.csv" \
  --out "D:/Music" \
  --format flac \
  --concurrency 4 \
  --naming index \
  --layout artist-album \
  --ascii
```

| Option | Default | Description |
| --- | --- | --- |
| `-u, --url <URL>` | — | URL, `spotify:playlist:…` URI or ID. |
| `--csv <FILE>` | — | Exportify CSV export providing the metadata (takes priority over `--url`). |
| `-o, --out <DIR>` | `./out` | Root folder; the playlist folder is created inside. |
| `-f, --format <FORMAT>` | `mp3` | `mp3`, `flac`, `wav` or `original` (no transcoding: the extension follows the source). |
| `-c, --concurrency <N>` | `4` | Tracks processed at the same time (bounded to `1..=8`). |
| `--naming <SCHEME>` | `index` | `index` (`01 - Artist - Title`) or `date` (`YYYYMMDD - Artist - Title`). |
| `--layout <LAYOUT>` | `flat` | `flat`, `artist`, `album` or `artist-album`. |
| `--ascii` | off | Transliterate file names to ASCII. |
| `--no-cover` | off | Do not embed cover art. |
| `--overwrite` | off | Overwrite existing files (otherwise they are skipped). |
| `--min-score <SCORE>` | `0.75` | Score below which a match is reported as uncertain. |
| `--reject-uncertain` | off | Reject uncertain matches instead of downloading them. |

Exit codes: `0` success, `1` at least one track failed, `2` missing arguments,
other codes on blocking errors.

## Environment variables

| Variable | Role |
| --- | --- |
| `SPOTIFY_CLIENT_ID` | Spotify application ID (official API). |
| `SPOTIFY_CLIENT_SECRET` | Spotify application secret. |
| `P2M_YTDLP` | `yt-dlp` binary (name or path). Default `yt-dlp`; an **empty** value disables the provider. |
| `P2M_LOCAL_INDEX` | Folder of a local audio library to index (`local-index` provider). |
| `P2M_EXTERNAL_SEARCH_CMD` | Search command for an external tool. |
| `P2M_EXTERNAL_FETCH_CMD` | Fetch command for an external tool. |
| `RUST_LOG` | Log level (e.g. `RUST_LOG=debug`). Default: `info`. |

Without `SPOTIFY_CLIENT_ID` / `SPOTIFY_CLIENT_SECRET`, the app falls back to public
metadata (less reliable) or to an Exportify CSV. The `yt-dlp`, `local-index` and
`external-cli` providers can be combined; the local index takes priority, then
`yt-dlp`, then the external tool.

## Audio sources (providers)

All sources implement the `AudioSourceProvider` trait (`resolve`, then `fetch`) and
are **interchangeable**.

### `yt-dlp` — Internet download (enabled by default)

Fetches audio at **maximum quality** through `yt-dlp` (YouTube Music search, then
audio extraction with `ffmpeg`). The provider is registered automatically when the
`yt-dlp` binary responds; otherwise it is simply ignored.

```bash
# Requirements: yt-dlp + ffmpeg on the PATH, plus a JS runtime (Deno) for YouTube
pip install -U yt-dlp        # or winget install yt-dlp ; brew install yt-dlp ffmpeg
winget install DenoLand.Deno # JS runtime required by yt-dlp for YouTube

# Custom binary, or disabled provider:
set P2M_YTDLP=C:\tools\yt-dlp.exe   # Windows
set P2M_YTDLP=                      # disables the provider
```

### `local-index` — local library

```bash
set P2M_LOCAL_INDEX=D:\Music          # Windows (cmd)
export P2M_LOCAL_INDEX=~/Music        # macOS / Linux
```

The folder is scanned recursively; existing tags build the candidates. Files are
**copied** (never moved).

### `external-cli` — external tool

You provide two command templates, run through the system shell (`cmd /C` on
Windows, `sh -c` elsewhere).

**Search** — must print one candidate per line, tab-separated:

```
title<TAB>artist<TAB>duration_in_ms_or_s<TAB>locator
```

**Fetch** — must produce a file at `{out}` from the `{locator}`.

Placeholders: `{title}`, `{artist}`, `{album}`, `{index}`, `{query}`, `{isrc}`
(search); `{locator}`, `{out}`, `{ext}` (fetch).

```bash
export P2M_EXTERNAL_SEARCH_CMD='my-tool search --q "{query}"'
export P2M_EXTERNAL_FETCH_CMD='my-tool get --id {locator} --out {out}'
```

## Output layout

```
<Chosen folder>/
└── <Playlist name>/
    ├── 01 - Artist - Title.mp3
    ├── 02 - Artist - Title.mp3
    └── report.json
```

- Normalized file names: forbidden characters (Windows/macOS) removed, reserved
  Windows names (`CON`, `NUL`, `LPT1`…) neutralized, lengths capped.
- Optional sub-folders: `Artist/`, `Album/` or `Artist/Album`.
- `report.json` lists each track with its status (`success`, `uncertain` or
  `failed`), the chosen source, the match score and, if relevant, a failure reason
  (`no_source`, `below_threshold`, `fetch_failed`, `tagging_failed`, `low_bitrate`,
  `unsupported_format`, `cancelled`, `provider_unavailable`).

## Tests

```bash
cargo test
```

The suite covers path sanitization, match scoring (`matcher`), tag writing
(`tagger`), Exportify CSV parsing (`csv_source`), query fallbacks (`query`), the
`yt-dlp` provider, pipeline orchestration and CLI argument parsing.

## Disclaimer

This software is provided for **personal use**, on content you have the right to
use. You are responsible for how you use it, for complying with the laws that
apply to you and with the terms of service of any website or service you access
with it. SpotiDrop ships without any content and does not endorse or encourage any
use that breaks those terms or infringes third-party rights.

## Licence

GPL-3.0-or-later — see the project notice.

---

## Résumé (français)

SpotiDrop est une petite application de bureau (Rust, un seul exécutable) : donnez
l'**URL d'une playlist Spotify** — ou un **export CSV Exportify** — et elle construit
un dossier audio propre : fichiers renommés, taggés (ID3v2 / Vorbis), pochette
intégrée et rapport `report.json`.

Aucun contournement de DRM : l'outil ne lit que des **métadonnées** publiques (API
officielle Spotify ou export CSV) et délègue la récupération audio à des *providers*
configurables (`yt-dlp`, bibliothèque locale, ou outil externe que vous fournissez).
Il faut `yt-dlp` + `ffmpeg` sur le `PATH` (et un runtime JS, Deno, pour YouTube) et au
moins une source audio configurée. Si la source retenue n'est pas officielle (clip,
live, reprise…), la piste est écrite mais marquée **incertaine**.

Interfaces : graphique (sans `--url` ni `--csv`) ou ligne de commande. Sortie :
un dossier par playlist, des pistes nommées `01 - Artiste - Titre.ext` et un
`report.json`. Licence GPL-3.0-or-later. Le crate et l'exécutable s'appellent
`playlist-to-mp3`.

Disponibilité : les exécutables Windows `.exe` et macOS (Apple Silicon) sont
téléchargeables en un clic depuis la page **Releases** (voir le tableau
« Availability ») ; **Apple Silicon** est confirmé, **Intel** non confirmé ; Linux
pas encore publié (compilation depuis les sources possible).

L'usage est de votre responsabilité : respectez les lois applicables et les
conditions d'utilisation des services que vous interrogez, sur des contenus que
vous êtes en droit d'utiliser.

---

Développé par Baptiste Garay (Montpellier — enseignant en informatique, développeur, maintenance informatique).
