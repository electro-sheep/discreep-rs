# DISCReep

Rip DVDs and audio CDs you own into a Jellyfin-shaped library, losslessly, from a small
desktop app. Runs on Windows and Linux.
The GUI is egui and the backend is Rust.

```
Movies/The Matrix (1999)/The Matrix (1999).mkv
Shows/Life on Mars/Season 02/Life on Mars S02E07.mkv
Music/The Beatles/1/05 - Can't Buy Me Love.flac
```

Nothing is re-encoded. The app decrypts the disc's VOBs and concatenates them into the
original MPEG program stream. `ffmpeg -c copy` then wraps that stream in MKV, with chapters
and track languages taken from the disc's IFO files.

## Setup

### Windows

1. Install Rust: `winget install Rustlang.Rustup`.
2. Create a `vendor/` folder next to `Cargo.toml` (or next to the built `.exe`) and put these
   in it. They are not in the repository.
   - `libdvdcss-2.dll` (64-bit)
   - `ffmpeg.exe` and `ffprobe.exe`. These can also go in `vendor/ffmpeg/bin/`, or anywhere
     on `PATH`.

   You can also set any of these paths in the app's **Settings** panel.
3. Run `cargo run --release`.

### Linux (written for, not yet tested on hardware)

```
sudo apt install ffmpeg libdvdcss2 eject build-essential   # Debian/Ubuntu; libdvdcss2 via libdvd-pkg
cargo run --release
```

The drive is `/dev/sr0`, and the library defaults to `~/Media`. Your user needs read access
to the drive, which usually means being in the `cdrom` or `optical` group.

## Using it

### Hands-off (Auto-rip, on by default)

Insert a disc and walk away. DISCReep notices the disc and scans it. It decides what the
disc is, rips it, files it, checks it and ejects it, then waits for the next one.

- **Names** come from the disc label: `LITTLE_BRITAIN_SERIES_1_DISC_2` becomes show
  "Little Britain", season 1.
  - If the ISO label is a placeholder (`DVD_VIDEO`), the disc's UDF volume names are
    tried next. If none of them says anything useful, the rip starts anyway and asks for
    the name. Decrypting takes ~25 minutes, and the rip waits for the name only when it
    is ready to file.
  - **Years for films** come from Wikidata (free, no key). Several films can share a
    title, so the disc's running time picks between them, allowing for the 4% PAL
    speed-up. Films released after the disc was mastered are ruled out. If it isn't
    sure, the candidates appear as buttons.
  - **Discs are remembered.** Each disc's IFO files are hashed into a fingerprint and
    stored with its name in `<library>/.discreep-discs.json`. The same disc (or another
    copy of the same pressing) is named automatically next time.
- **Film or TV** is decided from the disc's structure:
  - Three or more titles of similar length are one episode each.
  - A title whose program chains list its episodes is split into those episodes.
  - If the label numbers a series or a disc, the title is ripped first and then split
    wherever the video divides into three or more episodes of matching length.
  - Anything else is a film.
- **Episode numbers** carry on from what is already in the library, so disc 2 of a
  season starts where disc 1 stopped.
- **Extras.** A stretch that isn't episode-length is filed in `Shows/<Show>/extras/`.
  Little Britain S1 disc 1 had 74 minutes of extra sketches run on after its episodes.
- **Recurring titles and credits.** The black-gap pass also fingerprints every frame
  and looks for stretches that recur at least 8 minutes apart. A sequence that first
  appears near the start of the disc is the opening titles, and one that ends just
  before each opening is the credits. Each break goes on the longest black gap between
  one episode's credits and the next episode's titles. A part with neither is an extra.
  Doctor Who (a fast vortex, so only frame-exact matching works) and Peep Show series 3
  (6 episodes, then 20 minutes of clips) both come out exactly right.
- **Reviewing episode breaks.** When every break sits on recurring titles or credits,
  the split is done and the combined video is deleted. Otherwise the video is kept, and
  the review opens when the rip finishes (or, if put off with Later, the next time DISCReep starts):
  - an overview of the whole disc: episodes, titles (green) and credits (purple), and
    each break marked confirmed (green) or black-gap-only (amber ⚠);
  - the selected break up close: drag it (it snaps to black gaps; hold Alt not to),
    with the last frame of one episode beside the first frame of the next;
  - ←/→ nudge (Shift 0.1 s, Ctrl 10 s), ↑/↓ change break, Delete removes one,
    double-click adds one, and the mouse wheel zooms the close-up;
  - **Looks right** deletes the kept video. **Apply and finish** re-cuts the files
    first (about a minute, no disc needed).
- **Logs.** Every rip writes a log to `<library>/.discreep-logs/`, including bad
  sectors, dropped tracks, where each episode was cut, and each check result.

### Audio CDs

Insert a CD. The app reads its track layout and looks it up on MusicBrainz, sending only
the disc ID and track offsets. It fills in the artist, album, year and every track title,
and all of them can be edited. **Rip CD** then writes:

- **Files:** one **FLAC** per track, which is lossless and bit-for-bit the disc's audio.
- **Tags:** title, artist, album artist, album, year, track and disc numbers, and the
  MusicBrainz album ID, which Jellyfin uses to match.
- **Cover:** `folder.jpg` from the Cover Art Archive.

**Accuracy, the way EAC and dBpoweramp do it:**

- **AccurateRip.** Every track is checked against checksums submitted by other people who
  ripped the same CD. A match means the track is bit-for-bit identical to theirs: proof,
  not a guess. The log and the FLAC's `ACCURATERIP` tag record the result and the number
  of matching rips.
- **Drive offset.** Every drive model reads audio a few samples early or late. The offset
  is found automatically, by sliding the checksum until it matches AccurateRip, then
  remembered and applied. It's shown under Settings, with a Re-detect button. The hp
  SN-208FB measured 0.
- **Re-reads.** A track that doesn't match, that had read errors, or that AccurateRip
  doesn't know (in secure mode, on by default) is read a second time. Where the two
  reads differ, those sectors are read again until a value repeats.
- **Damage is flagged, not hidden.** A track that never reads reliably is reported as
  DAMAGED and the rip ends as failed, so nothing silently ships with gaps.
- **Lost disc.** If the drive stops reading the disc, the rip stops with a clear message
  instead of writing minutes of silence.
- **Resume.** Tracks already ripped and verified (or read twice identically) are skipped,
  so after cleaning a scratched disc only the bad tracks are read again.

The **Disc** selector in the top bar is Auto-detect by default, which tells a CD from a DVD
by its table of contents. Choose DVD or Audio CD to override it.

### By hand

1. Click **Scan**. Every title set on the disc is listed with its size, length, aspect
   ratio, bitrate, languages and chapter count. The main feature is pre-selected.
2. Choose **Film** and give the title and year, choose **TV** and give the show, season,
   first episode and episodes per title (`auto` works them out), or choose **Decide after
   ripping**.
3. Click **Rip**.

The options are English-only, keeping the decrypted stream, and ejecting when done.
English-only keeps one English audio track to watch with: commentary and audio
description are dropped, and so is any extra English track that isn't flagged. It keeps
English subtitles, including forced ones.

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
| Audio CD: table of contents, raw reads, disc ID (Windows + Linux) | `cd.rs` |
| Disc names (ISO/UDF/provider) and fingerprint | `identity.rs` |
| Film years from Wikidata | `films.rs` |
| Episode-break plans for review, and the editing rules | `review.rs` |
| Episode-break timeline editor | `review_ui.rs` |
| Recurring titles/credits: frame fingerprints and the breaks they imply | `repeats.rs` |
| CD names and cover art | `musicbrainz.rs` |
| CD verification and drive offset | `accuraterip.rs` |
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
- **Episodes without a count.** A black gap of 3 s or more, at least 15 min from the
  next one, is a break; real breaks measured 4-13 s. Parts within 20% of the median
  length are episodes, and odd-length neighbours are merged into one extra. Each episode
  gets its own chapters, because ffmpeg drops the chapters of every cut after the first.
- **Commentary.** It is detected from the IFO's audio code extension (3/4 = director's
  comments). Unflagged ones (Little Britain) are caught because English-only keeps a
  single English track, the one with the most channels, listed first.
- **Verification.** Every output is checked against the running time the disc reports,
  and every episode against the length it was cut to.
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
