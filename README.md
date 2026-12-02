<p align="center">
  <img src="resources/icon.svg" alt="Now Playing Applet Icon" width="88" height="88">
</p>

<h1 align="center">COSMIC Media Now Playing Applet</h1>

<p align="center">
  <strong>A sleek <a href="https://github.com/pop-os/cosmic-epoch">COSMIC™ Desktop</a> panel applet with feathered album-art tinting, real-time word-by-word &amp; phrase synced lyrics, YouTube captions/transcription, and a compact glass media popup.</strong>
</p>

<p align="center">
  <img src="resources/screenshot-pill-closeup.png" alt="Close-up of the COSMIC Now Playing pill showing feathered album art melting into a color-matched gradient, live karaoke lyrics, progress line, and compact scrolling Title · Artist strip" width="540">
</p>

<p align="center">
  <img src="resources/screenshot-panel-live.png" alt="Now Playing applet centered in a live COSMIC Desktop top panel" width="820">
</p>

---

## Highlights

- **Seamless Feathered Album-Art Pill** — Full-height left-rounded artwork dissolves softly into an album-color-matched frosted gradient with a matching bottom progress hairline.
- **Live Synced Lyrics & YouTube Captions (Built-In, Zero Extra Tools Required)** — Works automatically with **Spotify, Firefox, Chromium/Brave/Vivaldi, YouTube, YouTube Music, VLC, Rhythmbox, Amberol, mpv, SawStream**, and any MPRIS2 player:
  - **6+ Sources Queried in Parallel:** Apple Music word/line TTML (*BetterLyrics* & *LRC.red / Binimum*), *NetEase Cloud Music* (word-by-word YRC + studio LRC), *LRCLIB*, *KuGou*, and *YouTube TimedText captions (`srv3`)*.
  - **YouTube Transcription & Cross-Source Alignment:** Automatically displays synced YouTube captions/transcriptions for YouTube videos, podcasts, lectures, and live covers — and auto-aligns studio word-synced lyrics onto music-video timelines when intros differ.
  - **Exact-Deadline Zero-Jitter Sync:** Uses half-RTT MPRIS clock stamping and exact millisecond wake-up deadlines (`~0%` idle CPU between words) with source-aware display lead compensation.
  - **Two Panel Modes (plus Off):**
    - **Short Phrases** *(default)* — Smart balanced short sentences with live karaoke word highlighting.
    - **Word by Word** — Crisp beat-synced single-word focus.
  - **Readable Track & Artist Strip:** Compact vertically centered `Title · Artist` strip behind a subtle vertical divider that glides smoothly when longer titles overflow.
  - **Offline Disk Cache:** Synced lyrics cache locally under `~/.cache/cosmic-media-now-playing-applet/lyrics/` for instant repeat playback.
- **Compact Glass Dropdown Popup** — Horizontal album art + metadata hero, inline seek bar, sleek transport controls, quick-action header pills (Pause after track, Sleep timer, Settings), and a live synced lyrics preview with `-0.1s` / `+0.1s` sync nudges.
- **Full Panel Ergonomics** — Hover playback controls, scroll-wheel volume/track skip, middle-click play/pause, player hiding & auto-switching, customizable width (`100–640px`), and podcast speed/skip controls.

---

## Install (Multi-Distro Linux)

Prebuilt packages for **`x86_64`** and **`aarch64`** are automatically built by GitHub Actions and published on the [**Latest Release**](https://github.com/5ivesaw/cosmic-media-now-playing-applet/releases/latest) page:

### Debian / Ubuntu / Pop!_OS (`.deb`)
Download the `.deb` for your architecture from [Releases](https://github.com/5ivesaw/cosmic-media-now-playing-applet/releases/latest) and run:
```bash
sudo apt install ./cosmic-media-now-playing-applet_*.deb
```

### Fedora / openSUSE / RHEL (`.rpm`)
Download the `.rpm` for your architecture from [Releases](https://github.com/5ivesaw/cosmic-media-now-playing-applet/releases/latest) and run:
```bash
sudo dnf install ./cosmic-media-now-playing-applet-*.rpm
```

### Arch / NixOS / Universal Linux (`.tar.gz`)
Download the `.tar.gz` tarball from [Releases](https://github.com/5ivesaw/cosmic-media-now-playing-applet/releases/latest), extract it, and run the bundled installer:
```bash
tar -xf cosmic-media-now-playing-applet-*.tar.gz
cd cosmic-media-now-playing-applet-*
./install.sh install-local   # installs to ~/.local/bin (no sudo required)
# or: sudo ./install.sh install
```

### Build from Source
```bash
git clone https://github.com/5ivesaw/cosmic-media-now-playing-applet.git
cd cosmic-media-now-playing-applet
./install.sh install-local
```

Then add **Now Playing** to your panel via **COSMIC Settings → Desktop → Panel → Configure panel applets** and restart the panel (`pkill -x cosmic-panel`) if needed.

---

## Optional Companion: SawStream (`yt`)

You do **not** need SawStream to get multi-source synced lyrics or YouTube captions — everything above is built directly into the Rust applet for any MPRIS player.

If you also want a lightweight terminal YouTube / YouTube Music audio player (`yt` / `yt --lite`) with direct `mpv` microsecond clock sync, local `.lrc` / embedded tag reading, YouTube Music `TimedLyrics`, and automatic next-track lyric prefetching, check out [**SawStream**](https://github.com/5ivesaw/SawStream):

```bash
# SawStream Lite mode (audio-only terminal player with native applet sync):
yt --lite "song or youtube url"
```

When SawStream is running, the applet automatically reads SawStream's `sawstream:lyricsFile` and supports per-track persistent sync offset nudging (`-0.1s` / `+0.1s` in the popup, or `,` / `.` in SawStream).

---

## Settings & Tips

Click the pill on your panel and hit the **gear icon** to configure:
- **Panel Lyrics:** `Short Phrases`, `Word by Word`, or `Off`
- **Lyrics Sync Offset:** `-2.0s` to `+2.0s` (or use `-0.1s` / `+0.1s` right inside the media popup)
- **Widget Width:** `100px` – `640px`
- **Panel Icon, Margins, Progress Line, Hover Controls, Scroll Wheel, and Hidden Players**

---

## Credits & License

- **Forked from & built upon** [**cosmic-media-now-playing-applet**](https://github.com/stldave314/cosmic-media-now-playing-applet) by **Dave (`stldave314`)** — huge credit for the original COSMIC applet architecture, MPRIS client, backdrop renderer, and packaging scripts.
- **License:** GNU General Public License v3.0 ([LICENSE](LICENSE)).
- Built with [COSMIC Desktop](https://github.com/pop-os/cosmic-epoch), [libcosmic](https://github.com/pop-os/libcosmic), and [zbus](https://crates.io/crates/zbus).
