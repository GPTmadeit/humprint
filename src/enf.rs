//! Electrical Network Frequency extraction.
//!
//! Mains hum leaks into recordings through microphones near wiring, transformers, lights and
//! ground loops, usually at the grid frequency and its harmonics. Each second, we take an
//! 8-second Hann window, zero-pad it heavily, find the hum peak in every usable harmonic,
//! refine it with Gaussian interpolation, and combine the harmonics weighted by their SNR.

use rustfft::{FftPlanner, num_complex::Complex};
use std::sync::Arc;

pub const SAMPLE_RATE: usize = 1000;
const NFFT: usize = 1 << 17; // 0.0076 Hz bins at 1 kHz
const MAX_HARMONIC_HZ: f64 = 480.0;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Nominal {
    Hz50,
    Hz60,
}

impl Nominal {
    pub fn hz(self) -> f64 {
        match self {
            Nominal::Hz50 => 50.0,
            Nominal::Hz60 => 60.0,
        }
    }
    pub fn from_hz(f: f64) -> Option<Self> {
        if (f - 50.0).abs() < 0.5 {
            Some(Nominal::Hz50)
        } else if (f - 60.0).abs() < 0.5 {
            Some(Nominal::Hz60)
        } else {
            None
        }
    }
}

pub struct HumReport {
    pub nominal: Nominal,
    /// Mean hum-peak prominence (dB above the local noise floor) for each harmonic, both grids.
    pub score50: f64,
    pub score60: f64,
    pub per_harmonic: Vec<(u32, f64)>,
}

impl HumReport {
    pub fn confident(&self) -> bool {
        (self.score50 - self.score60).abs() >= 3.0 && self.score50.max(self.score60) >= 6.0
    }
}

pub struct Trace {
    /// Grid frequency in Hz, one value per second; NaN where the hum was too weak.
    pub values: Vec<f64>,
    /// Seconds from the start of the recording to the centre of the first window.
    pub lead: f64,
    pub harmonics: Vec<u32>,
    pub snr_db: Vec<f64>,
}

impl Trace {
    pub fn valid(&self) -> usize {
        self.values.iter().filter(|v| v.is_finite()).count()
    }
}

fn hann(n: usize) -> Vec<f64> {
    (0..n).map(|i| 0.5 - 0.5 * (2.0 * std::f64::consts::PI * i as f64 / (n - 1) as f64).cos()).collect()
}

fn median(v: &mut [f64]) -> f64 {
    if v.is_empty() {
        return f64::NAN;
    }
    v.sort_by(|a, b| a.total_cmp(b));
    v[v.len() / 2]
}

/// Power spectrum of one zero-padded window.
fn spectrum(fft: &Arc<dyn rustfft::Fft<f64>>, frame: &[f32], win: &[f64], buf: &mut Vec<Complex<f64>>, scratch: &mut Vec<Complex<f64>>) -> Vec<f64> {
    let nfft = fft.len();
    buf.clear();
    let mean = frame.iter().map(|&x| x as f64).sum::<f64>() / frame.len() as f64;
    buf.extend(frame.iter().zip(win).map(|(&x, w)| Complex::new((x as f64 - mean) * w, 0.0)));
    buf.resize(nfft, Complex::new(0.0, 0.0));
    scratch.resize(fft.get_inplace_scratch_len(), Complex::new(0.0, 0.0));
    fft.process_with_scratch(buf, scratch);
    buf[..nfft / 2].iter().map(|c| c.norm_sqr()).collect()
}

/// Peak in `[lo, hi]` Hz, refined by Gaussian (log-parabolic) interpolation.
/// Returns (frequency, SNR in dB against the median of `[lo - pad, hi + pad]`).
fn peak(p: &[f64], df: f64, lo: f64, hi: f64, pad: f64) -> Option<(f64, f64)> {
    let a = (lo / df).ceil() as usize;
    let b = ((hi / df).floor() as usize).min(p.len() - 2);
    if a < 1 || a >= b {
        return None;
    }
    let (mut k, mut best) = (a, 0.0);
    for (i, &v) in p.iter().enumerate().take(b + 1).skip(a) {
        if v > best {
            best = v;
            k = i;
        }
    }
    if best <= 0.0 {
        return None;
    }
    let (y0, y1, y2) = (p[k - 1].max(1e-300).ln(), best.ln(), p[k + 1].max(1e-300).ln());
    let denom = y0 - 2.0 * y1 + y2;
    let delta = if denom.abs() > 1e-12 { (0.5 * (y0 - y2) / denom).clamp(-0.5, 0.5) } else { 0.0 };
    let na = (((lo - pad) / df).max(1.0)) as usize;
    let nb = (((hi + pad) / df) as usize).min(p.len() - 1);
    // Noise floor excludes the main lobe (a Hann window over 8 s spreads ~0.25 Hz).
    let guard = (0.3 / df) as usize;
    let mut floor: Vec<f64> = (na..=nb).filter(|&i| i + guard < k || i > k + guard).map(|i| p[i]).collect();
    let noise = median(&mut floor).max(1e-300);
    Some(((k as f64 + delta) * df, 10.0 * (best / noise).log10()))
}

/// Which grid's hum is present, from the average spectrum of up to the first two minutes.
pub fn detect_nominal(samples: &[f32]) -> HumReport {
    let n = 8 * SAMPLE_RATE;
    let nfft = 1 << 14;
    let mut planner = FftPlanner::new();
    let fft = planner.plan_fft_forward(nfft);
    let win = hann(n);
    let (mut buf, mut scratch) = (Vec::new(), Vec::new());
    let mut avg = vec![0.0; nfft / 2];
    let mut frames = 0;
    let limit = samples.len().min(120 * SAMPLE_RATE);
    let mut start = 0;
    while start + n <= limit {
        for (a, v) in avg.iter_mut().zip(spectrum(&fft, &samples[start..start + n], &win, &mut buf, &mut scratch)) {
            *a += v;
        }
        frames += 1;
        start += n / 2;
    }
    let df = SAMPLE_RATE as f64 / nfft as f64;
    let score = |f0: f64| -> (f64, Vec<(u32, f64)>) {
        if frames == 0 {
            return (0.0, vec![]);
        }
        let mut per = Vec::new();
        let mut k = 1;
        while f0 * k as f64 <= MAX_HARMONIC_HZ {
            let c = f0 * k as f64;
            if let Some((_, snr)) = peak(&avg, df, c - 0.2 * k as f64, c + 0.2 * k as f64, 1.5) {
                per.push((k, snr));
            }
            k += 1;
        }
        // The best three harmonics; hum rarely shows in all of them.
        let mut s: Vec<f64> = per.iter().map(|p| p.1).collect();
        s.sort_by(|a, b| b.total_cmp(a));
        (s.iter().take(3).sum::<f64>() / 3.0, per)
    };
    let (s50, p50) = score(50.0);
    let (s60, p60) = score(60.0);
    if s60 > s50 {
        HumReport { nominal: Nominal::Hz60, score50: s50, score60: s60, per_harmonic: p60 }
    } else {
        HumReport { nominal: Nominal::Hz50, score50: s50, score60: s60, per_harmonic: p50 }
    }
}

pub struct Options {
    pub window_s: usize,
    /// Minimum per-frame SNR (dB) for a harmonic to count.
    pub min_snr_db: f64,
    /// Force these harmonics instead of choosing automatically.
    pub harmonics: Option<Vec<u32>>,
}

impl Default for Options {
    fn default() -> Self {
        Options { window_s: 8, min_snr_db: 6.0, harmonics: None }
    }
}

/// Per-frame peak estimates for every harmonic: `out[frame][h] = (freq/k, snr_db)`.
fn raw_peaks(samples: &[f32], bands: &[(f64, f64)], window_s: usize) -> Vec<Vec<Option<(f64, f64)>>> {
    let n = window_s * SAMPLE_RATE;
    if samples.len() < n {
        return vec![];
    }
    let frames = (samples.len() - n) / SAMPLE_RATE + 1;
    let threads = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4).min(16);
    let fft = FftPlanner::new().plan_fft_forward(NFFT);
    let win = hann(n);
    let df = SAMPLE_RATE as f64 / NFFT as f64;
    let mut out = vec![Vec::new(); frames];
    let chunk = frames.div_ceil(threads);
    std::thread::scope(|sc| {
        for (ci, slot) in out.chunks_mut(chunk.max(1)).enumerate() {
            let (fft, win) = (fft.clone(), &win);
            sc.spawn(move || {
                let (mut buf, mut scratch) = (Vec::new(), Vec::new());
                for (j, o) in slot.iter_mut().enumerate() {
                    let start = (ci * chunk + j) * SAMPLE_RATE;
                    let p = spectrum(&fft, &samples[start..start + n], win, &mut buf, &mut scratch);
                    *o = bands.iter().map(|&(c, k)| peak(&p, df, c - 0.25 * k, c + 0.25 * k, 1.0).map(|(f, s)| (f / k, s))).collect();
                }
            });
        }
    });
    out
}

pub fn extract(samples: &[f32], nominal: Nominal, opt: &Options) -> Trace {
    let f0 = nominal.hz();
    let all: Vec<u32> = (1..).take_while(|k| f0 * *k as f64 <= MAX_HARMONIC_HZ).collect();
    let ks = opt.harmonics.clone().unwrap_or(all);
    // Each harmonic band, plus a control band of the same width halfway to the next harmonic,
    // where only noise lives. The loudest bin of pure noise still sits several dB above the
    // median, so a harmonic only counts when it beats its control band.
    let mut bands: Vec<(f64, f64)> = ks.iter().map(|&k| (f0 * k as f64, k as f64)).collect();
    bands.extend(ks.iter().map(|&k| (f0 * (k as f64 + 0.5), k as f64)));
    let all_peaks = raw_peaks(samples, &bands, opt.window_s);
    let lead = opt.window_s as f64 / 2.0;
    if all_peaks.is_empty() {
        return Trace { values: vec![], lead, harmonics: vec![], snr_db: vec![] };
    }
    let nk = ks.len();
    let col_median = |h: usize| {
        let mut s: Vec<f64> = all_peaks.iter().filter_map(|f| f[h].map(|x| x.1)).collect();
        median(&mut s)
    };
    let floor: Vec<f64> = (0..nk).map(|h| col_median(nk + h)).map(|v| if v.is_finite() { v } else { 8.0 }).collect();
    let excess: Vec<f64> = (0..nk).map(|h| col_median(h) - floor[h]).collect();
    if std::env::var("HUMPRINT_DEBUG").is_ok() {
        for h in 0..nk {
            eprintln!("k={} snr={:.1} floor={:.1} excess={:.1}", ks[h], col_median(h), floor[h], excess[h]);
        }
    }
    let peaks: Vec<Vec<Option<(f64, f64)>>> = all_peaks.into_iter().map(|mut f| {
        f.truncate(nk);
        f
    }).collect();
    let best = excess.iter().cloned().filter(|v| v.is_finite()).fold(f64::NEG_INFINITY, f64::max);
    let chosen: Vec<usize> = if opt.harmonics.is_some() {
        (0..nk).collect()
    } else {
        (0..nk).filter(|&h| excess[h] >= 2.0 && excess[h] >= best - 12.0).collect()
    };

    let mut values = Vec::with_capacity(peaks.len());
    let mut snrs = Vec::with_capacity(peaks.len());
    for f in &peaks {
        let present: Vec<(usize, f64, f64)> = chosen.iter().filter_map(|&h| f[h].filter(|x| x.1 >= opt.min_snr_db.max(floor[h] + 2.0)).map(|(fr, s)| (h, fr, s - floor[h]))).collect();
        // Harmonics must agree with each other; drop any that strays from their median.
        let mid = {
            let mut v: Vec<f64> = present.iter().map(|p| p.1).collect();
            median(&mut v)
        };
        let (mut wsum, mut fsum, mut smax) = (0.0, 0.0, f64::NEG_INFINITY);
        for &(h, fr, s) in &present {
            if present.len() >= 2 && (fr - mid).abs() > 0.01 {
                continue;
            }
            // Inverse-variance weighting: harmonic k resolves f/k k times finer, so variance ∝ 1/(k²·SNR).
            let w = 10f64.powf(s / 10.0) * (ks[h] * ks[h]) as f64;
            wsum += w;
            fsum += w * fr;
            smax = smax.max(s);
        }
        values.push(if wsum > 0.0 { fsum / wsum } else { f64::NAN });
        snrs.push(smax);
    }

    // Drop isolated glitches: points far from the median of their neighbourhood.
    let raw = values.clone();
    for i in 0..values.len() {
        let lo = i.saturating_sub(5);
        let hi = (i + 6).min(raw.len());
        let mut nb: Vec<f64> = raw[lo..hi].iter().cloned().filter(|v| v.is_finite()).collect();
        if nb.len() >= 3 {
            let m = median(&mut nb);
            if (raw[i] - m).abs() > 0.02 {
                values[i] = f64::NAN;
            }
        }
        if (values[i] - f0).abs() > 0.5 {
            values[i] = f64::NAN;
        }
    }
    Trace { values, lead, harmonics: chosen.iter().map(|&h| ks[h]).collect(), snr_db: snrs }
}

/// Sudden steps in the trace that ordinary grid behaviour doesn't produce (possible splices).
/// Returns (second index, jump in Hz).
pub fn discontinuities(t: &Trace) -> Vec<(usize, f64)> {
    let v = &t.values;
    let d: Vec<f64> = v.windows(2).map(|w| w[1] - w[0]).filter(|x| x.is_finite()).collect();
    if d.len() < 30 {
        return vec![];
    }
    let mut abs: Vec<f64> = d.iter().map(|x| x.abs()).collect();
    let mad = median(&mut abs).max(0.0005);
    let mut out: Vec<(usize, f64)> = Vec::new();
    for i in 1..v.len() {
        let j = v[i] - v[i - 1];
        // Grid frequency moves at most a few mHz per second outside major faults.
        if j.is_finite() && j.abs() > (12.0 * mad).max(0.012) && out.last().is_none_or(|&(p, _)| i > p + 8) {
            out.push((i, j));
        }
    }
    out
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// Synthesizes mains hum that follows `freq` (Hz, one value per second), with harmonics and noise.
    pub fn synth(freq: &[f64], amp: f64, noise: f64, seed: u64) -> Vec<f32> {
        let mut rng = seed;
        let mut rnd = || {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            (rng as f64 / u64::MAX as f64) * 2.0 - 1.0
        };
        let n = freq.len() * SAMPLE_RATE;
        let mut phase = 0.0;
        let mut out = Vec::with_capacity(n);
        for i in 0..n {
            let t = i as f64 / SAMPLE_RATE as f64;
            let a = (t.floor() as usize).min(freq.len() - 1);
            let b = (a + 1).min(freq.len() - 1);
            let f = freq[a] + (freq[b] - freq[a]) * (t - t.floor());
            phase += 2.0 * std::f64::consts::PI * f / SAMPLE_RATE as f64;
            let s = amp * (phase.sin() + 0.6 * (2.0 * phase).sin() + 0.8 * (3.0 * phase).sin()) + noise * rnd();
            out.push(s as f32);
        }
        out
    }

    #[test]
    fn recovers_a_wandering_frequency_to_a_millihertz() {
        let truth: Vec<f64> = (0..120).map(|i| 50.0 + 0.04 * (i as f64 / 17.0).sin() + 0.01 * (i as f64 / 5.0).cos()).collect();
        let s = synth(&truth, 0.05, 0.2, 7);
        let rep = detect_nominal(&s);
        assert_eq!(rep.nominal, Nominal::Hz50);
        assert!(rep.confident(), "50 {} 60 {}", rep.score50, rep.score60);
        let t = extract(&s, Nominal::Hz50, &Options::default());
        assert!(t.valid() > 105, "valid {}", t.valid());
        let mut err = Vec::new();
        for (i, v) in t.values.iter().enumerate() {
            if v.is_finite() {
                // Window i is centred at second i + 4.
                let tc = i as f64 + t.lead;
                let a = tc.floor() as usize;
                let want = truth[a] + (truth[(a + 1).min(119)] - truth[a]) * (tc - tc.floor());
                err.push((v - want).abs());
            }
        }
        let m = median(&mut err);
        assert!(m < 0.0015, "median error {m} Hz");
    }

    #[test]
    fn weak_hum_still_tracks_roughly() {
        let truth: Vec<f64> = (0..120).map(|i| 50.0 + 0.04 * (i as f64 / 17.0).sin()).collect();
        let s = synth(&truth, 0.01, 0.2, 5);
        let t = extract(&s, Nominal::Hz50, &Options::default());
        let mut err: Vec<f64> = t.values.iter().enumerate().filter(|(_, v)| v.is_finite()).map(|(i, v)| (v - truth[((i as f64 + t.lead) as usize).min(119)]).abs()).collect();
        assert!(err.len() > 60);
        assert!(median(&mut err) < 0.015);
    }

    #[test]
    fn sixty_hertz_is_told_apart() {
        let truth = vec![60.01; 60];
        let s = synth(&truth, 0.02, 0.2, 3);
        assert_eq!(detect_nominal(&s).nominal, Nominal::Hz60);
    }

    #[test]
    fn pure_noise_is_not_mistaken_for_hum() {
        let s = synth(&vec![50.0; 60], 0.0, 0.3, 11);
        assert!(!detect_nominal(&s).confident());
    }
}
