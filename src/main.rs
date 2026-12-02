mod audio;
mod enf;
mod matcher;
mod plot;
mod reference;
mod update;

use anyhow::{Context, Result, bail};
use chrono::{DateTime, Duration, TimeZone, Utc};
use chrono_tz::Tz;
use clap::{Args, Parser, Subcommand};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::time::Instant;

#[derive(Parser)]
#[command(name = "humprint", version, about = "Forensic ENF analysis: date a recording to the second from the power grid's hum, and find where it was edited.")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
    /// No colours or box drawing effects.
    #[arg(long, global = true)]
    plain: bool,
}

#[derive(Subcommand)]
enum Cmd {
    /// Find when a recording was made by matching its hum against grid frequency history.
    Match(MatchArgs),
    /// Pull the hum trace out of a recording, without a reference: grid type, quality, sudden jumps.
    Analyze {
        file: PathBuf,
        /// Write the per-second ENF trace to this CSV file.
        #[arg(long)]
        csv: Option<PathBuf>,
        #[command(flatten)]
        ex: ExtractArgs,
    },
    /// Manage grid-frequency reference archives.
    #[command(subcommand)]
    Ref(RefCmd),
    /// Record your own grid's frequency live from an audio input, to build a reference.
    Log {
        /// Name to store the reference under (e.g. us-east).
        #[arg(long)]
        grid: String,
        /// Grid frequency: 50 or 60.
        #[arg(long)]
        nominal: f64,
        /// Command that writes mono 32-bit float little-endian samples at 1000 Hz to stdout.
        /// Default: PipeWire (Linux), AVFoundation input 0 (macOS), or the DirectShow device named by --device (Windows).
        #[arg(long)]
        cmd: Option<String>,
        /// Windows: DirectShow microphone/line-in name (see `ffmpeg -list_devices true -f dshow -i dummy`).
        #[arg(long)]
        device: Option<String>,
    },
    /// Update humprint to the latest GitHub release.
    Update {
        #[arg(long)]
        check: bool,
    },
}

#[derive(Subcommand)]
enum RefCmd {
    /// Show stored reference grids and months.
    List,
    /// Download Great Britain grid frequency (NESO, 1-second, 2014 onward) for a date range.
    Fetch {
        #[arg(long)]
        from: String,
        #[arg(long)]
        to: String,
    },
    /// Import a CSV of time,frequency rows as a reference grid.
    Import {
        csv: PathBuf,
        #[arg(long)]
        grid: String,
        #[arg(long)]
        nominal: f64,
    },
}

#[derive(Args, Clone)]
struct ExtractArgs {
    /// Grid frequency of the recording (50 or 60); detected automatically if left out.
    #[arg(long)]
    nominal: Option<f64>,
    /// Analysis window in seconds: longer averages out more noise (the reference is smoothed to match).
    #[arg(long, default_value_t = 16)]
    window: usize,
    /// Only use these harmonics, e.g. 2,3.
    #[arg(long, value_delimiter = ',')]
    harmonics: Option<Vec<u32>>,
    /// Minimum hum SNR in dB for a second to count.
    #[arg(long, default_value_t = 6.0)]
    min_snr: f64,
}

#[derive(Args)]
struct MatchArgs {
    file: PathBuf,
    /// Reference grid: gb (downloaded automatically) or one you've imported or logged.
    #[arg(long, default_value = "gb")]
    grid: String,
    /// Search from this date/time (UTC unless --tz).
    #[arg(long)]
    from: Option<String>,
    /// Search up to this date/time.
    #[arg(long)]
    to: Option<String>,
    /// Claimed start time of the recording to test. Without --from/--to the search covers ±1 day.
    #[arg(long)]
    claim: Option<String>,
    /// How far the claim may be from the match and still count as supported, in seconds.
    #[arg(long, default_value_t = 120)]
    claim_tolerance: i64,
    /// Time zone for typed and shown times (IANA name). Default: UTC (gb also shows UK time).
    #[arg(long)]
    tz: Option<String>,
    /// Number of runner-up alignments to show.
    #[arg(long, default_value_t = 5)]
    top: usize,
    /// Machine-readable report.
    #[arg(long)]
    json: bool,
    #[command(flatten)]
    ex: ExtractArgs,
}

// ---------- presentation ----------

struct Ui {
    color: bool,
    quiet: bool,
}

impl Ui {
    fn c(&self, code: &str, s: &str) -> String {
        if self.color { format!("\x1b[{code}m{s}\x1b[0m") } else { s.to_string() }
    }
    fn banner(&self, sub: &str) {
        if self.quiet {
            return;
        }
        let title = format!("  HUMPRINT  ·  {sub}  ·  v{}  ", env!("CARGO_PKG_VERSION"));
        let w = title.chars().count();
        eprintln!("{}", self.c("36", &format!("╔{}╗", "═".repeat(w))));
        eprintln!("{}{}{}", self.c("36", "║"), self.c("1;97", &title), self.c("36", "║"));
        eprintln!("{}", self.c("36", &format!("╚{}╝", "═".repeat(w))));
    }
    fn step(&self, n: usize, of: usize, label: &str, text: &str) {
        if !self.quiet {
            eprintln!(" {} {:<11}{}", self.c("2", &format!("[{n}/{of}]")), self.c("1", label), text);
        }
    }
    fn note(&self, text: &str) {
        if !self.quiet {
            eprintln!("        {}", self.c("2", text));
        }
    }
}

fn thousands(n: usize) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, ch) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

fn clock(secs: f64) -> String {
    let s = secs.max(0.0).round() as i64;
    if s >= 3600 { format!("{}:{:02}:{:02}", s / 3600, (s / 60) % 60, s % 60) } else { format!("{:02}:{:02}", s / 60, s % 60) }
}

fn sha256_file(p: &Path) -> Result<String> {
    let mut f = std::fs::File::open(p)?;
    let mut h = Sha256::new();
    std::io::copy(&mut f, &mut h)?;
    Ok(update::hex(&h.finalize()))
}

fn parse_time(s: &str, tz: Option<Tz>) -> Result<DateTime<Utc>> {
    let t = s.trim();
    let explicit = t.ends_with('Z') || t.contains('+') || t.chars().filter(|c| *c == '-').count() > 2 || t.parse::<f64>().is_ok();
    if !explicit && let Some(tz) = tz {
        for f in ["%Y-%m-%d %H:%M:%S", "%Y-%m-%d %H:%M", "%Y-%m-%dT%H:%M:%S", "%Y-%m-%dT%H:%M"] {
            if let Ok(n) = chrono::NaiveDateTime::parse_from_str(t, f) {
                return tz.from_local_datetime(&n).earliest().map(|x| x.with_timezone(&Utc)).context("that local time doesn't exist (DST gap)");
            }
        }
        if let Ok(d) = chrono::NaiveDate::parse_from_str(t, "%Y-%m-%d") {
            return tz.from_local_datetime(&d.and_hms_opt(0, 0, 0).unwrap()).earliest().map(|x| x.with_timezone(&Utc)).context("bad date");
        }
    }
    reference::parse_timestamp(t).with_context(|| format!("can't read {t:?} as a time (use YYYY-MM-DD or \"YYYY-MM-DD HH:MM[:SS]\")"))
}

fn extract_with(samples: &[f32], ex: &ExtractArgs, ui: &Ui, step: (usize, usize)) -> Result<(enf::Trace, enf::Nominal, enf::HumReport)> {
    let rep = enf::detect_nominal(samples);
    let nominal = match ex.nominal {
        Some(f) => enf::Nominal::from_hz(f).context("--nominal must be 50 or 60")?,
        None => rep.nominal,
    };
    let best: Vec<String> = {
        let mut h = rep.per_harmonic.clone();
        h.sort_by(|a, b| b.1.total_cmp(&a.1));
        h.iter().take(3).map(|(k, s)| format!("{}×{:.0} Hz {:.1} dB", k, nominal.hz(), s)).collect()
    };
    let verdict = if ex.nominal.is_some() {
        "set by --nominal".to_string()
    } else if rep.confident() {
        format!("{} Hz grid detected (50 Hz score {:.1} dB, 60 Hz score {:.1} dB)", nominal.hz(), rep.score50, rep.score60)
    } else {
        format!("weak hum: best guess {} Hz (50 Hz {:.1} dB vs 60 Hz {:.1} dB)", nominal.hz(), rep.score50, rep.score60)
    };
    ui.step(step.0, step.1, "hum", &verdict);
    ui.note(&format!("strongest: {}", best.join(" · ")));
    let t0 = Instant::now();
    let opt = enf::Options { window_s: ex.window.clamp(2, 30), min_snr_db: ex.min_snr, harmonics: ex.harmonics.clone() };
    let trace = enf::extract(samples, nominal, &opt);
    Ok((trace, nominal, rep)).inspect(|(t, _, _)| {
        ui.step(
            step.0 + 1,
            step.1,
            "trace",
            &format!(
                "{} s extracted, {} usable ({:.0}%), harmonics {} · {:.1} s",
                t.values.len(),
                t.valid(),
                100.0 * t.valid() as f64 / t.values.len().max(1) as f64,
                t.harmonics.iter().map(|h| h.to_string()).collect::<Vec<_>>().join(","),
                t0.elapsed().as_secs_f64()
            ),
        )
    })
}

// ---------- commands ----------

fn analyze(file: &Path, csv: Option<&Path>, ex: &ExtractArgs, ui: &Ui) -> Result<()> {
    ui.banner("ENF trace analysis");
    let samples = audio::decode(file)?;
    ui.step(1, 3, "evidence", &format!("{} · {:.1} s audio · sha256 {}…", file.display(), samples.len() as f64 / enf::SAMPLE_RATE as f64, &sha256_file(file)?[..16]));
    let (trace, nominal, _) = extract_with(&samples, ex, ui, (2, 3))?;
    if trace.valid() < 10 {
        bail!("no usable hum in this recording");
    }
    println!();
    let w = 100.min(trace.values.len().max(20));
    for l in plot::braille(&[plot::Series { values: &trace.values, color: "96" }], w, 10, ui.color) {
        println!("{l}");
    }
    println!("{}", ui.c("2", &format!("          0:00{:>width$}", clock(trace.values.len() as f64 + trace.lead), width = w.saturating_sub(4))));
    let v: Vec<f64> = trace.values.iter().cloned().filter(|x| x.is_finite()).collect();
    let mean = v.iter().sum::<f64>() / v.len() as f64;
    let (lo, hi) = v.iter().fold((f64::INFINITY, f64::NEG_INFINITY), |(a, b), &x| (a.min(x), b.max(x)));
    println!();
    println!("  mean {mean:.4} Hz · range {lo:.4} – {hi:.4} Hz · span {:.1} mHz · nominal {} Hz", (hi - lo) * 1000.0, nominal.hz());
    let jumps = enf::discontinuities(&trace);
    if jumps.is_empty() {
        println!("  {} no abrupt jumps in the hum (no sign of splicing from the trace alone)", ui.c("32", "✔"));
    } else {
        for (i, j) in &jumps {
            println!("  {} abrupt hum jump of {:+.1} mHz at {} in the recording: possible splice", ui.c("33", "⚠"), j * 1000.0, clock(*i as f64 + trace.lead));
        }
    }
    if let Some(path) = csv {
        let mut s = String::from("seconds_from_start,frequency_hz,snr_db\n");
        for (i, v) in trace.values.iter().enumerate() {
            if v.is_finite() {
                s.push_str(&format!("{:.1},{v:.5},{:.1}\n", i as f64 + trace.lead, trace.snr_db[i]));
            }
        }
        std::fs::write(path, s)?;
        println!("  trace written to {}", path.display());
    }
    Ok(())
}

#[derive(PartialEq)]
enum Confidence {
    Strong,
    Probable,
    Inconclusive,
}

fn run_match(a: MatchArgs, ui: &Ui) -> Result<()> {
    reference::valid_grid_name(&a.grid)?;
    let tz: Option<Tz> = a.tz.as_deref().map(|t| t.parse().map_err(|_| anyhow::anyhow!("unknown time zone {t:?}"))).transpose()?;
    let claim = a.claim.as_deref().map(|c| parse_time(c, tz)).transpose()?;
    let (from, to) = match (&a.from, &a.to, claim) {
        (Some(f), Some(t), _) => (parse_time(f, tz)?, {
            let t2 = parse_time(t, tz)?;
            if t.trim().len() == 10 { t2 + Duration::days(1) - Duration::seconds(1) } else { t2 }
        }),
        (Some(f), None, _) => {
            let f = parse_time(f, tz)?;
            (f, f + Duration::days(1) - Duration::seconds(1))
        }
        (None, None, Some(c)) => (c - Duration::days(1), c + Duration::days(1)),
        _ => bail!("give a search window (--from, --to) or a --claim"),
    };
    if to <= from {
        bail!("--to must be after --from");
    }
    if to - from > Duration::days(366 * 2) {
        bail!("search window is over two years; narrow it");
    }
    let show_tz: Option<Tz> = tz.or(if a.grid == "gb" { Some(chrono_tz::Europe::London) } else { None });
    let fmt = |t: DateTime<Utc>| -> String {
        let u = t.format("%Y-%m-%d %H:%M:%S UTC").to_string();
        match show_tz {
            Some(z) => format!("{u}  ({})", t.with_timezone(&z).format("%H:%M:%S %Z")),
            None => u,
        }
    };

    ui.banner("electrical network frequency forensics");
    let digest = sha256_file(&a.file)?;
    let samples = audio::decode(&a.file)?;
    let dur = samples.len() as f64 / enf::SAMPLE_RATE as f64;
    ui.step(1, 6, "evidence", &format!("{} · {} audio · sha256 {}…", a.file.display(), clock(dur), &digest[..16]));
    if let Some(ct) = audio::metadata_creation_time(&a.file) {
        ui.note(&format!("container says created {ct} (metadata is easy to fake; shown for comparison)"));
    }
    let (trace, nominal, _) = extract_with(&samples, &a.ex, ui, (2, 6))?;
    if trace.valid() < 60 {
        bail!("only {} seconds of usable hum; at least a minute is needed to match (two or more is better)", trace.valid());
    }

    // Reference
    let mut say = |s: &str| ui.note(s);
    if a.grid == "gb" {
        let unavailable = reference::ensure_gb(from, to + Duration::seconds(dur as i64 + 60), &mut say)?;
        if !unavailable.is_empty() {
            ui.note(&format!("NESO hasn't published {} yet (months appear a few weeks after they end)", unavailable.iter().map(|m| m.to_string()).collect::<Vec<_>>().join(", ")));
        }
    } else if !reference::grid_exists(&a.grid) {
        bail!("no reference called {:?}; import one (`humprint ref import`) or log one (`humprint log`)", a.grid);
    }
    let (series, missing) = reference::load_range(&a.grid, from, to + Duration::seconds(dur as i64 + 60))?;
    let have = series.values.iter().filter(|v| v.is_finite()).count();
    if have == 0 {
        bail!("no reference data for {} in that window", a.grid);
    }
    if (series.nominal - nominal.hz()).abs() > 1.0 {
        bail!("the recording carries {} Hz hum but the {} reference is a {} Hz grid: it can't have been recorded there", nominal.hz(), a.grid, series.nominal);
    }
    ui.step(4, 6, "reference", &format!("{} grid · {} → {} · {} s ({:.1}% covered)", a.grid.to_uppercase(), series.start.format("%Y-%m-%d %H:%M"), to.format("%Y-%m-%d %H:%M"), thousands(series.values.len()), 100.0 * have as f64 / series.values.len() as f64));
    if !missing.is_empty() {
        ui.note(&format!("no data at all for {}", missing.iter().map(|m| m.to_string()).collect::<Vec<_>>().join(", ")));
    }

    let t0 = Instant::now();
    let series = reference::Series { values: matcher::smooth_like_extractor(&series.values, a.ex.window.clamp(2, 30)), ..series };
    let res = matcher::scan(&trace.values, &series.values, a.top.max(2) + 1);
    ui.step(5, 6, "scan", &format!("{} alignments scored in {:.2} s", thousands(res.scanned), t0.elapsed().as_secs_f64()));
    let Some(best) = res.candidates.first().cloned() else { bail!("the recording is longer than the searchable reference") };
    // How many times worse the runner-up fits: the key number for uniqueness.
    let margin = res.candidates.get(1).map(|c| c.rmse / best.rmse.max(1e-5)).unwrap_or(f64::INFINITY);
    let z = if res.std > 0.0 { (best.corr - res.mean) / res.std } else { 0.0 };
    let conf = if best.corr >= 0.9 && margin >= 2.5 && best.rmse <= 0.005 && trace.valid() >= 120 {
        Confidence::Strong
    } else if best.corr >= 0.8 && margin >= 1.6 && best.rmse <= 0.008 {
        Confidence::Probable
    } else {
        Confidence::Inconclusive
    };
    let lead = Duration::milliseconds((trace.lead * 1000.0) as i64);
    let start_at = |offset: i64| series.start + Duration::seconds(offset) - lead;

    // Edit check against the best alignment, then rebuild the recording piece by piece.
    let seg = if trace.values.len() >= 360 { 60 } else { (trace.values.len() / 4).max(30) };
    let segs = matcher::segments(&trace.values, &series.values, best.offset, seg, 240);
    let jumps = enf::discontinuities(&trace);
    let pieces = matcher::reconstruct(&trace.values, &series.values, best.offset, &segs);
    let edited = pieces.len() > 1;
    ui.step(6, 6, "integrity", &format!("{} segments of {seg} s checked, {} continuous piece{}, {} abrupt hum jumps", segs.len(), pieces.len(), if pieces.len() == 1 { "" } else { "s" }, jumps.len()));
    // With edits, each piece is judged on its own placement.
    let conf = if edited {
        let u = pieces.iter().filter(|p| p.to - p.from >= 60).map(|p| p.uniqueness).filter(|u| u.is_finite()).fold(f64::INFINITY, f64::min);
        if u.is_finite() && u >= 2.5 { Confidence::Strong } else if u.is_finite() && u >= 1.6 { Confidence::Probable } else { Confidence::Inconclusive }
    } else {
        conf
    };
    let start = start_at(pieces[0].align);
    let n_trace = trace.values.len();
    // Trace index → seconds into the recording; the first and last pieces run to the file's ends.
    let rec_s = |i: usize| if i == 0 { 0.0 } else if i >= n_trace { dur } else { i as f64 + trace.lead };
    let rec_time = |i: usize| clock(rec_s(i));
    let grid_time = |p: &matcher::Piece, i: usize| start_at(p.align) + Duration::milliseconds((rec_s(i) * 1000.0) as i64);

    // Claim
    let claim_eval = claim.map(|c| {
        let off = (c + lead - series.start).num_seconds();
        let at_claim = if off >= 0 { Some(matcher::rmse_at(&trace.values, &series.values, off as usize)) } else { None };
        let corr_claim = if off >= 0 && (off as usize) + trace.values.len() <= series.values.len() {
            let r = matcher::scan(&trace.values, &series.values[off as usize..off as usize + trace.values.len()], 1);
            r.candidates.first().map(|c| c.corr)
        } else {
            None
        };
        (c, (start - c).num_seconds(), corr_claim, at_claim)
    });

    if a.json {
        let report = json!({
            "tool": format!("humprint {}", env!("CARGO_PKG_VERSION")),
            "evidence": { "file": a.file.display().to_string(), "sha256": digest, "duration_s": dur },
            "hum": { "nominal_hz": nominal.hz(), "harmonics": trace.harmonics, "seconds": trace.values.len(), "usable_seconds": trace.valid(), "window_s": a.ex.window },
            "reference": { "grid": a.grid, "from": series.start.to_rfc3339(), "seconds": series.values.len(), "coverage": have as f64 / series.values.len() as f64 },
            "match": {
                "recording_start_utc": start.to_rfc3339(),
                "edited": edited,
                "correlation": best.corr, "residual_hz": best.rmse, "clock_bias_hz": best.bias,
                "runner_up_residual_ratio": if margin.is_finite() { json!(margin) } else { json!(null) }, "z": z,
                "confidence": match conf { Confidence::Strong => "strong", Confidence::Probable => "probable", Confidence::Inconclusive => "inconclusive" },
            },
            "pieces": pieces.iter().map(|p| json!({
                "recording_from_s": rec_s(p.from), "recording_to_s": rec_s(p.to),
                "grid_from_utc": grid_time(p, p.from).to_rfc3339(), "grid_to_utc": grid_time(p, p.to).to_rfc3339(),
                "residual_hz": p.rmse, "uniqueness": if p.uniqueness.is_finite() { json!(p.uniqueness) } else { json!(null) },
            })).collect::<Vec<_>>(),
            "runners_up": res.candidates.iter().skip(1).map(|c| json!({ "recording_start_utc": start_at(c.offset as i64).to_rfc3339(), "correlation": c.corr, "residual_hz": c.rmse })).collect::<Vec<_>>(),
            "segments": segs.iter().map(|s| json!({ "start_s": s.start as f64 + trace.lead, "len_s": s.len, "state": format!("{:?}", s.state), "correlation": s.corr, "residual_hz": s.rmse })).collect::<Vec<_>>(),
            "hum_jumps": jumps.iter().map(|(i, j)| json!({ "at_s": *i as f64 + trace.lead, "jump_hz": j })).collect::<Vec<_>>(),
            "claim": claim_eval.map(|(c, d, cc, _)| json!({ "claimed_start_utc": c.to_rfc3339(), "match_minus_claim_s": d, "correlation_at_claim": cc })),
        });
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(());
    }

    // ---- overlay plot (the reference follows each piece's own placement) ----
    println!();
    let n = trace.values.len();
    let mut reference_piece = vec![f64::NAN; n];
    for p in &pieces {
        let bias = matcher::rmse_at(&trace.values[p.from..p.to], &series.values, (p.align + p.from as i64).max(0) as usize).1;
        for (i, slot) in reference_piece.iter_mut().enumerate().take(p.to).skip(p.from) {
            let j = p.align + i as i64;
            if j >= 0 && (j as usize) < series.values.len() {
                *slot = series.values[j as usize] - if bias.is_finite() { bias } else { 0.0 };
            }
        }
    }
    let w = 100.min(n.max(20));
    println!("  {}  {}   {}", ui.c("1", if edited { "ENF overlay, pieces placed independently" } else { "ENF overlay at best alignment" }), ui.c("96", "━ recording"), ui.c("95", "━ grid reference"));
    for l in plot::braille(&[plot::Series { values: &trace.values, color: "96" }, plot::Series { values: &reference_piece, color: "95" }], w, 10, ui.color) {
        println!("  {l}");
    }
    println!("  {}", ui.c("2", &format!("          {}{:>width$}", rec_time(0), rec_time(n), width = w.saturating_sub(5))));
    println!();

    // ---- verdict box ----
    let (label, code) = match (edited, &conf) {
        (true, Confidence::Inconclusive) => ("EDITED · PLACEMENT UNCERTAIN".to_string(), "1;31"),
        (true, _) => (format!("EDITED · {} PIECES · TIMELINE RECONSTRUCTED", pieces.len()), "1;31"),
        (false, Confidence::Strong) => ("MATCH · STRONG".to_string(), "1;32"),
        (false, Confidence::Probable) => ("MATCH · PROBABLE".to_string(), "1;33"),
        (false, Confidence::Inconclusive) => ("INCONCLUSIVE".to_string(), "1;31"),
    };
    let mut lines = vec![if conf == Confidence::Inconclusive { format!("best guess (weak)   {}", fmt(start)) } else { format!("recording started   {}", fmt(start)) }];
    if edited {
        let mut removed = 0i64;
        for (k, p) in pieces.iter().enumerate() {
            lines.push(format!(
                "piece {}  {}–{} of the file  ←  grid {}–{}   ({:.1} mHz, {})",
                k + 1,
                rec_time(p.from),
                rec_time(p.to),
                grid_time(p, p.from).format("%H:%M:%S"),
                grid_time(p, p.to).format("%H:%M:%S"),
                p.rmse * 1000.0,
                if p.uniqueness.is_finite() { if p.uniqueness == 0.0 { "fits better elsewhere".to_string() } else { format!("unique {:.1}×", p.uniqueness) } } else { "too short to place alone".into() }
            ));
            if let Some(nx) = pieces.get(k + 1) {
                let gap = nx.align - p.align;
                removed += gap;
                lines.push(if gap > 0 { format!("   ✂ cut at {}: {gap} s of real time missing", rec_time(p.to)) } else { format!("   ✂ splice at {}: {} s of material repeated or out of order", rec_time(p.to), -gap) });
            }
        }
        lines.push(format!("{} of audio covers {} of real time ({removed:+} s)", clock(dur), clock(dur + removed as f64)));
    } else {
        lines.push(format!("ended               {}", fmt(start + Duration::milliseconds((dur * 1000.0) as i64))));
        lines.push(format!("correlation {:.4} · residual {:.2} mHz · next best fits {:.1}× worse", best.corr, best.rmse * 1000.0, margin));
        lines.push(format!("best of {} alignments tested · audio clock bias {:+.1} mHz", thousands(res.scanned), -best.bias * 1000.0));
    }
    let width = lines.iter().map(|l| l.chars().count()).max().unwrap_or(40).max(label.chars().count() + 4) + 2;
    println!("  {}", ui.c(code, &format!("┌─ {label} {}┐", "─".repeat(width.saturating_sub(label.chars().count() + 3)))));
    for l in &lines {
        let pad = (width - 2).saturating_sub(l.chars().count());
        println!("  {} {l}{} {}", ui.c(code, "│"), " ".repeat(pad), ui.c(code, "│"));
    }
    println!("  {}", ui.c(code, &format!("└{}┘", "─".repeat(width))));
    if conf == Confidence::Inconclusive {
        println!("  {}", ui.c("33", "No placement stands out clearly. Longer audio, --window 20, or --harmonics can help; or the recording wasn't made on this grid."));
    }
    println!();

    if res.candidates.len() > 1 && !edited {
        println!("  {}", ui.c("1", "runners-up"));
        for c in res.candidates.iter().skip(1).take(a.top) {
            println!("    {}   r={:.4}  residual {:.2} mHz", fmt(start_at(c.offset as i64)), c.corr, c.rmse * 1000.0);
        }
        println!();
    }

    // ---- integrity ----
    println!("  {}  each cell = {} s of the recording, checked against the matched grid", ui.c("1", "integrity"), (seg / 2).max(10));
    let bar: String = segs
        .iter()
        .map(|s| match s.state {
            matcher::SegmentState::Aligned => ui.c("32", "█"),
            matcher::SegmentState::Shifted(_) => ui.c("1;31", "▲"),
            matcher::SegmentState::Mismatch => ui.c("31", "✕"),
            matcher::SegmentState::Unclear => ui.c("2", "░"),
        })
        .collect();
    println!("    {bar}");
    println!("    {}", ui.c("2", "█ fits the main placement   ▲ fits a different time (edit)   ✕ fits nowhere near   ░ too little signal"));
    let mut reported = edited;
    if edited {
        println!("    {} the recording is not continuous: see the pieces above", ui.c("1;31", "✂"));
    }
    for sg in &segs {
        let inside_cut = pieces.windows(2).any(|w| sg.start < w[0].to && sg.start + sg.len > w[0].to);
        if sg.state == matcher::SegmentState::Mismatch && !inside_cut {
            reported = true;
            println!("    {} at {}: this part doesn't match the grid near here (r={:.2}) → possibly foreign audio", ui.c("31", "✕"), rec_time(sg.start), sg.corr);
        }
    }
    for (i, j) in &jumps {
        reported = true;
        println!("    {} abrupt hum jump of {:+.1} mHz at {}: a possible splice point", ui.c("33", "⚠"), j * 1000.0, rec_time(*i));
    }
    if !reported {
        println!("    {} no sign of cuts or inserts: the whole recording follows the grid continuously", ui.c("32", "✔"));
    }
    println!();

    // ---- claim ----
    if let Some((c, d, corr_claim, at_claim)) = claim_eval {
        let rm = at_claim.map(|x| x.0 * 1000.0).unwrap_or(f64::NAN);
        let (verdict, code) = if conf != Confidence::Inconclusive && d.abs() <= a.claim_tolerance {
            ("SUPPORTED", "1;32")
        } else if conf == Confidence::Strong || corr_claim.is_some_and(|x| x < 0.5) {
            ("CONTRADICTED", "1;31")
        } else {
            ("UNDETERMINED", "1;33")
        };
        println!("  {}  claimed start {}", ui.c("1", "claim"), fmt(c));
        let rel = if d == 0 { "exactly at the claimed time".to_string() } else { format!("{} {} the claim", if d.abs() >= 60 { clock(d.abs() as f64) } else { format!("{} s", d.abs()) }, if d > 0 { "after" } else { "before" }) };
        println!("    → {}   the hum puts the start {rel}{}", ui.c(code, verdict), if edited { " (but the recording was edited, see above)" } else { "" });
        if let Some(cc) = corr_claim.filter(|_| !edited) {
            println!("    {}", ui.c("2", &format!("at the claimed time: r={cc:.3}, residual {rm:.2} mHz")));
        }
        println!();
    }

    println!("{}", ui.c("2", "  ENF evidence supports or undermines a timeline; it is not proof on its own. Results depend on hum quality,\n  the reference's accuracy, and the recording having been made on that grid. Keep the sha256 with any report."));
    Ok(())
}

fn ref_cmd(c: RefCmd, ui: &Ui) -> Result<()> {
    match c {
        RefCmd::List => {
            let all = reference::list()?;
            if all.is_empty() {
                println!("no references yet. `humprint ref fetch --from 2026-10-01 --to 2026-10-31` gets GB data; `humprint log` records your own.");
            }
            for (g, months) in all {
                println!("{}  ({} Hz)", ui.c("1", &g), months.first().map(|m| m.1).unwrap_or(f64::NAN));
                for (m, _, cov) in months {
                    println!("  {m}  {:>5.1}% covered ({} s)", cov * 100.0, thousands((cov * m.seconds() as f64).round() as usize));
                }
            }
            println!("stored in {}", reference::data_dir().display());
        }
        RefCmd::Fetch { from, to } => {
            let (f, t) = (parse_time(&from, None)?, parse_time(&to, None)?);
            let un = reference::ensure_gb(f, t, &mut |s| println!("{s}"))?;
            for m in un {
                println!("{m}: not published by NESO (yet)");
            }
            println!("done.");
        }
        RefCmd::Import { csv, grid, nominal } => {
            reference::valid_grid_name(&grid)?;
            if enf::Nominal::from_hz(nominal).is_none() {
                bail!("--nominal must be 50 or 60");
            }
            let f = std::fs::File::open(&csv).with_context(|| format!("opening {}", csv.display()))?;
            let mut months = std::collections::BTreeMap::new();
            let (ok, bad) = reference::ingest_csv(std::io::BufReader::new(f), nominal, &mut months)?;
            if ok == 0 {
                bail!("no time,frequency rows found");
            }
            for (m, cov) in reference::merge_save(&grid, months)? {
                println!("{grid} {m}: {:.1}% covered", cov * 100.0);
            }
            println!("imported {ok} rows ({bad} skipped)");
        }
    }
    Ok(())
}

fn log_cmd(grid: &str, nominal: f64, cmd: &str, ui: &Ui) -> Result<()> {
    use std::io::Read;
    reference::valid_grid_name(grid)?;
    let nom = enf::Nominal::from_hz(nominal).context("--nominal must be 50 or 60")?;
    let mut child = if cfg!(windows) { std::process::Command::new("cmd").args(["/C", cmd]).stdout(std::process::Stdio::piped()).spawn() } else { std::process::Command::new("sh").args(["-c", cmd]).stdout(std::process::Stdio::piped()).spawn() }.context("starting the capture command")?;
    let mut out = child.stdout.take().unwrap();
    ui.banner("live grid frequency logger");
    eprintln!("  logging {} Hz hum into reference {grid:?}; Ctrl-C to stop (saved every 10 s)", nom.hz());
    let win = 8 * enf::SAMPLE_RATE;
    let mut ring: Vec<f32> = Vec::with_capacity(win * 2);
    let mut buf = vec![0u8; 4 * enf::SAMPLE_RATE];
    let mut month: Option<reference::MonthData> = None;
    let mut since_save = 0;
    let opt = enf::Options::default();
    loop {
        out.read_exact(&mut buf).context("capture stream ended")?;
        ring.extend(buf.chunks_exact(4).map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]])));
        if ring.len() > win {
            ring.drain(..ring.len() - win);
        }
        if ring.len() < win {
            continue;
        }
        let t = Utc::now() - Duration::seconds(4);
        let tr = enf::extract(&ring, nom, &opt);
        let v = tr.values.first().copied().unwrap_or(f64::NAN);
        let snr = tr.snr_db.first().copied().unwrap_or(f64::NAN);
        let m = reference::Month::of(t);
        if month.as_ref().is_none_or(|d| d.month != m) {
            if let Some(d) = &month {
                d.save(grid)?;
            }
            month = Some(reference::MonthData::load(grid, m)?.unwrap_or_else(|| reference::MonthData::empty(m, nom.hz())));
        }
        if v.is_finite() {
            month.as_mut().unwrap().set(t, v);
        }
        since_save += 1;
        if since_save >= 10 {
            month.as_ref().unwrap().save(grid)?;
            since_save = 0;
        }
        let status = if v.is_finite() { format!("{v:.4} Hz  SNR {snr:>5.1} dB") } else { "  no hum   ".to_string() };
        eprint!("\r  {}  {}   ", t.format("%H:%M:%S UTC"), ui.c(if v.is_finite() { "96" } else { "33" }, &status));
    }
}

fn default_capture(cmd: Option<String>, device: Option<String>) -> Result<String> {
    if let Some(c) = cmd {
        return Ok(c);
    }
    let ff = "ffmpeg -nostdin -loglevel error";
    let tail = "-ac 1 -ar 1000 -f f32le -";
    Ok(if cfg!(target_os = "macos") {
        format!("{ff} -f avfoundation -i :0 {tail}")
    } else if cfg!(windows) {
        let d = device.context("on Windows, name the input with --device (list them: ffmpeg -list_devices true -f dshow -i dummy)")?;
        format!("{ff} -f dshow -i audio=\"{d}\" {tail}")
    } else if std::process::Command::new("pw-record").arg("--version").output().is_ok() {
        "pw-record --rate 1000 --channels 1 --format f32 -".to_string()
    } else {
        format!("{ff} -f pulse -i default {tail}")
    })
}

fn run_update(check_only: bool) -> Result<()> {
    let current = env!("CARGO_PKG_VERSION");
    match update::check()? {
        None => println!("humprint {current} is the latest."),
        Some(u) if check_only => println!("humprint {} is available (you have {current}). Run `humprint update`.", u.version),
        Some(u) => {
            println!("downloading humprint {}…", u.version);
            update::install(&u)?;
            println!("updated {current} → {}.", u.version);
        }
    }
    Ok(())
}

fn main() {
    let cli = Cli::parse();
    let json_mode = matches!(&cli.cmd, Cmd::Match(m) if m.json);
    let ui = Ui { color: !cli.plain && std::io::stdout().is_terminal(), quiet: json_mode };
    let r = match cli.cmd {
        Cmd::Match(a) => run_match(a, &ui),
        Cmd::Analyze { file, csv, ex } => analyze(&file, csv.as_deref(), &ex, &ui),
        Cmd::Ref(c) => ref_cmd(c, &ui),
        Cmd::Log { grid, nominal, cmd, device } => default_capture(cmd, device).and_then(|c| log_cmd(&grid, nominal, &c, &ui)),
        Cmd::Update { check } => run_update(check),
    };
    if let Err(e) = r {
        eprintln!("error: {e:#}");
        std::process::exit(1);
    }
}
