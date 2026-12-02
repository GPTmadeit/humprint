# humprint

**Date an audio or video recording to the second, and find where it was edited, from the hum of the power grid.**

Mains electricity never runs at exactly 50 or 60 Hz. Its frequency wanders by a few hundredths of a hertz from second to second, and every socket on a national grid wanders in step. Microphones near wiring, chargers, lights or amplifiers pick up that wander as a faint hum. Forensic labs (UK police labs have used it in court since the 2000s) call this **Electrical Network Frequency (ENF) analysis**: pull the hum's frequency out of the recording, find where it matches the grid's logged frequency, and you know when it was recorded. Where the match breaks, the recording was cut.

humprint does this as a single command, with the reference data downloaded for you.

```
$ humprint match interview_edited.m4a --claim "2026-10-14 16:20" --tz Europe/London
    ╔══════════════════════════════════════════════════════════════════╗
    ║  HUMPRINT  ·  electrical network frequency forensics  ·  v0.1.0  ║
    ╚══════════════════════════════════════════════════════════════════╝
     [1/6] evidence   interview_edited.m4a · 05:20 audio · sha256 46b08fb9fcac815d…
     [2/6] hum        50 Hz grid detected (50 Hz score 13.1 dB, 60 Hz score 2.3 dB)
            strongest: 3×50 Hz 15.3 dB · 1×50 Hz 12.8 dB · 2×50 Hz 11.2 dB
     [3/6] trace      305 s extracted, 305 usable (100%), harmonics 1,2,3 · 0.5 s
     [4/6] reference  GB grid · 2026-10-13 15:20 → 2026-10-15 15:20 · 173,181 s (100.0% covered)
     [5/6] scan       172,877 alignments scored in 0.07 s
     [6/6] integrity  7 segments of 76 s checked, 2 continuous pieces, 0 abrupt hum jumps
    
      ENF overlay, pieces placed independently  ━ recording   ━ grid reference
        49.971 ┤                                                                             ⢀⣤⣄⡀               ⣰⠯⢷⡀
               │                                                                           ⢠⡼⠋ ⠈⠛⠶⣤⡀           ⢰⠋ ⠈⢻
               │                                                                          ⣸⡟       ⠙⠶⠶⣆⡀      ⢰⠋    
               │                                                                         ⢠⡿           ⠈⢧⡀   ⢀⡴⠋     
               │                                                                         ⣸⠁             ⠻⣦⣤⠾⠛       
               │                                                                ⢀⣀      ⣰⡏                          
               │           ⢀⣀⣀               ⢀⣀     ⢀⣀⣀                        ⡴⠟⠙⠳⣄⡀⢀⣠⣼⠟                           
               │         ⣴⠞⠉⠉⠉⠙⠲⢤⡀        ⣠⡴⠶⠋⠙⢧⡀ ⣠⠾⠋⠈⠙⠳⣄⡀   ⢀⡴⠞⠛⠛⢷⣄         ⣀⡞⠁   ⠉⠛⠛⠋                             
               │     ⢀⣀⣤⠞⠁       ⠙⠲⢤⣄⣤⡶⠶⠚⠛⠁    ⠈⠛⠚⠉      ⠛⠷⣤⡴⠋     ⠘⠷⠶⠚⢳⣀⣀⣠⠴⠛⠁                                      
        49.888 ┤⣠⡤⠞⠋⠉⠉⠉⠁                                               ⠈⢳⡴⠋                                         
                00:00                                                                                          05:20
    
      ┌─ EDITED · 2 PIECES · TIMELINE RECONSTRUCTED ─────────────────────────────────────────┐
      │ recording started   2026-10-14 15:20:00 UTC  (16:20:00 BST)                          │
      │ piece 1  00:00–02:56 of the file  ←  grid 15:20:00–15:22:56   (1.2 mHz, unique 3.1×) │
      │    ✂ cut at 02:56: 40 s of real time missing                                         │
      │ piece 2  02:56–05:20 of the file  ←  grid 15:23:36–15:26:00   (2.3 mHz, unique 3.2×) │
      │ 05:20 of audio covers 06:00 of real time (+40 s)                                     │
      └──────────────────────────────────────────────────────────────────────────────────────┘
    
      integrity  each cell = 38 s of the recording, checked against the matched grid
        ▲▲▲✕███
        █ fits the main placement   ▲ fits a different time (edit)   ✕ fits nowhere near   ░ too little signal
        ✂ the recording is not continuous: see the pieces above
    
      claim  claimed start 2026-10-14 15:20:00 UTC  (16:20:00 BST)
        → SUPPORTED   the hum puts the start exactly at the claimed time (but the recording was edited, see above)
    
      ENF evidence supports or undermines a timeline; it is not proof on its own. Results depend on hum quality,
      the reference's accuracy, and the recording having been made on that grid. Keep the sha256 with any report.
```

Given only the file, it found the true start time, located a 40-second cut to within a few seconds, and placed each piece independently against a month of grid history.

## What it does

- **`humprint match FILE`** extracts the hum, auto-detects 50 Hz or 60 Hz, scans every one-second alignment against the grid record (millions per second, FFT-based) and reports:
  - **when the recording started and ended**, with a confidence level based on how much worse the next-best time fits
  - **integrity**: each part of the recording is checked against the match. Cuts and out-of-order splices show up as pieces that fit the grid at a *different* time. humprint then rebuilds the real timeline: which part of the file is which part of real time, and how much is missing.
  - **claim testing** (`--claim`): SUPPORTED, CONTRADICTED or UNDETERMINED for a stated start time
  - the evidence file's **SHA-256** for your notes, and the container's `creation_time` metadata for comparison
  - `--json` for a machine-readable report
- **`humprint analyze FILE`** works without a reference: hum detection, the ENF trace plotted in the terminal, abrupt jumps (possible splices), and `--csv` export.
- **`humprint ref fetch`** downloads Great Britain grid frequency (1-second, January 2014 onward, from NESO open data). `match` does this automatically for `--grid gb`.
- **`humprint ref import`** loads any grid's `time,frequency` CSV.
- **`humprint log`** records your own grid's frequency live from a microphone or line input, building a reference you can match against later.

Any format ffmpeg reads works: WAV, MP3, AAC/M4A, FLAC, OGG, and the audio track of MP4, MOV, MKV and WebM video.

## Install

Download the binary for your platform from the [latest release](https://github.com/GPTmadeit/humprint/releases/latest), make it executable and put it on your PATH. **ffmpeg must be installed** (it decodes the recordings).

```sh
chmod +x humprint-x86_64-unknown-linux-gnu && mv humprint-x86_64-unknown-linux-gnu ~/.local/bin/humprint
```

`humprint update` replaces itself with the newest release after checking it against the published SHA-256 sums. `humprint update --check` only reports.

## Reference data: which grids

| Grid | Source | How |
|---|---|---|
| Great Britain (50 Hz) | NESO, 1-second, 2014 onward | automatic: `--grid gb` (default). New months appear a few weeks after they end. |
| Anywhere else | your own CSV of `time,frequency` | `humprint ref import data.csv --grid NAME --nominal 50` |
| Your own grid, from now on | live logging | `humprint log --grid NAME --nominal 60` |

Continental Europe, the Nordic grid and the US interconnections publish frequency at coarser resolution or not at all, so for them the practical route is to log your own. Logging needs hum in the input. Any microphone near a mains-powered device picks some up. A cleaner source is a **commercial low-voltage AC wall adapter** (a "wall wart" that outputs AC, e.g. 9 V AC) feeding line-in through a resistor divider. Never connect anything to mains directly. One logger serves a whole interconnection: the frequency is the same everywhere on it.

Data lives in `~/.local/share/humprint` (`HUMPRINT_DATA` overrides). A month of one grid is about 5 MB.

## How it works

1. **Decode** to mono at 1 kHz (ffmpeg).
2. **Detect the grid** from the average spectrum: the hum's harmonic comb at 50 Hz vs 60 Hz.
3. **Extract ENF** every second from a 16-second Hann window, zero-padded to 131,072 points, with Gaussian peak interpolation. Each harmonic is tested against a noise-only control band halfway to the next harmonic; only those that clearly beat it are used, combined by inverse variance (k²·SNR).
4. **Smooth the reference** with the same window, so both sides measure the same 16-second average.
5. **Scan** every alignment with masked Pearson correlation via FFT, shortlist the best 300 peaks, and **rank by residual error** after removing a constant offset (audio clocks run slightly fast or slow). Residual separates true from false matches far better than correlation does on a slowly wandering signal.
6. **Integrity**: the recording is checked in overlapping pieces. A piece that fits much better at a different offset marks an edit. Cut points are placed by minimising the total error on either side, and each piece is re-matched alone against the whole reference to confirm it.

## Testing and limits

What has been verified:
- Extraction is accurate to about a millihertz on synthetic hum, and the time alignment is checked against the window geometry.
- Matching, gap handling, cut detection and timeline rebuilding are tested against **six hours of real GB grid data** bundled in `tests/data`.
- End to end, a 6-minute AAC "interview" with hum 26 dB below speech and noise, following the real grid on 14 October 2026: humprint found the exact second across the whole month, and rebuilt the 40-second cut in the edited copy.
- **False positives**: with the true time left out of the search window, both files come back INCONCLUSIVE, not as a confident wrong answer.

Still unverified:
- It **has not yet been tested on a field recording with known ground truth.** Hum levels and noise in real recordings vary a lot.

What can stop it working:
- **The hum must be in the recording.** Battery-powered recorders far from mains, and phones with aggressive noise suppression, often capture none. `analyze` tells you quickly.
- **The grid must be right.** A UK recording only matches GB data. A 60 Hz recording can't match a 50 Hz grid, and humprint will say so.
- **Short recordings are weak evidence.** Below about 2 minutes the grid often hasn't moved enough to be unique. The confidence label reflects this.
- **Steady periods are unclear.** When the grid holds steady, nothing distinguishes one time from another; those parts show as `░`.
- **ENF evidence supports or undermines a timeline. It is not proof on its own.** Report the method, the reference, the residuals and the uniqueness ratio, and keep the file hash.

Use it on recordings you have the right to examine.

## Credits

- GB system frequency: [NESO Data Portal](https://www.neso.energy/data-portal/system-frequency-data), National Energy System Operator, under the NESO Open Data Licence.
- The ENF technique: C. Grigoras (2005) and the forensic literature since.
- FFTs by [rustfft](https://github.com/ejmahler/RustFFT). Decoding by [ffmpeg](https://ffmpeg.org).

MIT licensed.
