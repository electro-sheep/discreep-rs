# DISCReep

Rip DVDs you own into a Jellyfin-shaped library, losslessly, from a small desktop app.
The GUI is egui and the backend is Rust.

```
Movies/The Matrix (1999)/The Matrix (1999).mkv
Shows/Life on Mars/Season 02/Life on Mars S02E07.mkv
```

Nothing is re-encoded. The app decrypts the disc's VOBs and concatenates them into the
original MPEG program stream. `ffmpeg -c copy` then wraps that stream in MKV, with chapters
and track languages taken from the disc's IFO files.

## Setup (Windows)

1. Install Rust: `winget install Rustlang.Rustup`.
2. Create a `vendor/` folder next to `Cargo.toml` (or next to the built `.exe`) and put these
   in it. They are not in the repository.
   - `libdvdcss-2.dll` (64-bit)
   - `ffmpeg.exe` and `ffprobe.exe`. These can also go in `vendor/ffmpeg/bin/`, or anywhere
     on `PATH`.

   You can also set any of these paths in the app's **Settings** panel.
3. Run `cargo run --release`.

## Using it

1. Pick the drive and click **Scan**. Every title set on the disc is listed with its size,
   length, aspect ratio, bitrate, audio and subtitle languages, and chapter count. The main
   feature is pre-selected.
2. **Film:** type the real name and year, for example `The Matrix (1999)`. Disc labels are
   truncated, and Jellyfin matches films on the year.
3. **TV:** switch to TV, then enter the show, season and first episode number. Set the number
   of episodes in each title, or use **Guess episodes per title** with a typical episode
   length. TV mode is chosen automatically when the disc has three or more titles of similar
   length.
4. Click **Rip**. Progress, the log and a verification line appear at the bottom. The disc
   ejects when the rip is done, so you can put in the next one.

The options are English-only tracks (on by default), keeping the decrypted stream, and
ejecting when done.

## How it works

| Step | Module |
|---|---|
| Find each VOB's sector address from ISO 9660 | `iso9660.rs` |
| Decrypt through libdvdcss, with a keyed seek at each VOB | `dvdcss.rs`, `disc.rs` |
| Parse IFOs: running time, chapters, languages, aspect ratio | `ifo.rs` |
| Choose the main feature | `disc.rs` |
| Probe streams, choose tracks, remux, detect black frames | `media.rs` |
| Find episode boundaries | `split.rs` |
| Name files and verify running time | `library.rs` |
| Worker-thread workflow | `pipeline.rs` |
| GUI | `main.rs` |

## Lessons baked in from real discs

- **Feature selection.** The longest title wins. Among titles within 2% of each other in
  length, widescreen wins, because old discs carry a cropped 4:3 copy. *Decoy* titles are
  ignored: these are long playlists under 1 Mbit/s that some discs use to confuse rippers.
- **Read errors are CSS, not hardware.** Each VOB needs its own keyed seek. Sectors that
  cannot be read are zero-filled, never skipped, so the timing stays intact. The drive
  often needs a few seconds to spin up, so the scan retries.
- **ffmpeg probe limits of 500 MB / 900 s are load-bearing.** With lower limits, sparse
  subtitle tracks are silently dropped.
- **`-fflags +genpts+igndts`.** Some discs have timestamps that jump by an hour. Without
  `igndts`, the muxer buffers forever.
- **Only video, audio and subtitle streams are mapped.** Matroska rejects the DVD
  navigation stream.
- **Stub audio streams are dropped.** These have 0 channels or no sample rate, and some
  Warner discs carry one that breaks the whole remux.
- **Track languages are matched by DVD stream id.** AC3 0x80, DTS 0x88, LPCM 0xA0 and
  subtitles 0x20 are used rather than discovery order.
- **Episode boundaries.** A boundary is placed at the chapter mark nearest the expected point
  that has a black gap of at least 1 s ending shortly before it. Without such a chapter, the
  longest black gap near the expected point is used, and failing that the nearest chapter,
  then an even split. The tests use timings from real discs: Sherlock, Life on Mars and
  The Ricky Gervais Show.
- **Verification.** Every output is checked against the running time the disc reports.
  *Truncated* is a failure. *Longer than stated* is usually end credits or a timestamp gap,
  and is fine.
- **Failed remuxes keep their stream.** If a remux fails, the decrypted stream is kept in
  `.discreep-staging/`, so a retry doesn't cost another 25 minutes of drive time.

## Development

```
cargo test
cargo clippy --all-targets
cargo build --release
```

The parsing, selection, splitting, naming and verification logic is all tested without a
disc in the drive.

Only use this on discs you own, and where the law where you live allows it.
