//! Grid-frequency reference archives: one file per grid per UTC month, one value per second.
//!
//! Built-in source: Great Britain, from NESO (National Energy System Operator) open data,
//! 1-second system frequency since January 2014. Any other grid can be imported from CSV
//! or logged live with `humprint log`.

use anyhow::{Context, Result, bail};
use chrono::{DateTime, Datelike, NaiveDate, NaiveDateTime, TimeZone, Utc};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

const MAGIC: &[u8; 6] = b"HPREF1";
/// Stored as i16 in units of 0.1 mHz from nominal; this marks a missing second.
const MISSING: i16 = i16::MIN;
const NESO_INDEX: &str = "https://api.neso.energy/api/3/action/datapackage_show?id=system-frequency-data";

pub fn data_dir() -> PathBuf {
    if let Some(d) = std::env::var_os("HUMPRINT_DATA") {
        return PathBuf::from(d);
    }
    let base = std::env::var_os("XDG_DATA_HOME").map(PathBuf::from).or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share"))).unwrap_or_else(|| PathBuf::from("."));
    base.join("humprint")
}

fn grid_dir(grid: &str) -> PathBuf {
    data_dir().join("refs").join(grid)
}

pub fn valid_grid_name(g: &str) -> Result<()> {
    if g.is_empty() || g.len() > 40 || !g.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
        bail!("grid names are letters, digits, - and _ (got {g:?})");
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Month {
    pub year: i32,
    pub month: u32,
}

impl Month {
    pub fn of(t: DateTime<Utc>) -> Self {
        Month { year: t.year(), month: t.month() }
    }
    pub fn start(self) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(self.year, self.month, 1, 0, 0, 0).unwrap()
    }
    pub fn next(self) -> Self {
        if self.month == 12 { Month { year: self.year + 1, month: 1 } } else { Month { year: self.year, month: self.month + 1 } }
    }
    pub fn seconds(self) -> usize {
        (self.next().start() - self.start()).num_seconds() as usize
    }
    fn file(self, grid: &str) -> PathBuf {
        grid_dir(grid).join(format!("{:04}-{:02}.bin", self.year, self.month))
    }
}

impl std::fmt::Display for Month {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "{:04}-{:02}", self.year, self.month)
    }
}

pub fn months_between(from: DateTime<Utc>, to: DateTime<Utc>) -> Vec<Month> {
    let mut m = Month::of(from);
    let end = Month::of(to);
    let mut out = vec![];
    while m <= end {
        out.push(m);
        m = m.next();
    }
    out
}

/// One month of one grid in memory.
pub struct MonthData {
    pub month: Month,
    pub nominal: f64,
    pub values: Vec<i16>,
}

impl MonthData {
    pub fn empty(month: Month, nominal: f64) -> Self {
        MonthData { month, nominal, values: vec![MISSING; month.seconds()] }
    }
    pub fn set(&mut self, t: DateTime<Utc>, hz: f64) {
        let i = (t - self.month.start()).num_seconds();
        if i >= 0 && (i as usize) < self.values.len() && hz.is_finite() {
            let q = ((hz - self.nominal) * 10_000.0).round();
            if q.abs() < 32_000.0 {
                self.values[i as usize] = q as i16;
            }
        }
    }
    pub fn get(&self, i: usize) -> f64 {
        match self.values.get(i) {
            Some(&v) if v != MISSING => self.nominal + v as f64 / 10_000.0,
            _ => f64::NAN,
        }
    }
    pub fn coverage(&self) -> f64 {
        self.values.iter().filter(|&&v| v != MISSING).count() as f64 / self.values.len() as f64
    }
    pub fn save(&self, grid: &str) -> Result<()> {
        let path = self.month.file(grid);
        std::fs::create_dir_all(path.parent().unwrap())?;
        let mut bytes = Vec::with_capacity(self.values.len() * 2 + 32);
        bytes.extend_from_slice(MAGIC);
        bytes.extend_from_slice(&self.month.year.to_le_bytes());
        bytes.extend_from_slice(&self.month.month.to_le_bytes());
        bytes.extend_from_slice(&self.nominal.to_le_bytes());
        bytes.extend_from_slice(&(self.values.len() as u32).to_le_bytes());
        for v in &self.values {
            bytes.extend_from_slice(&v.to_le_bytes());
        }
        let mut tmp = tempfile::NamedTempFile::new_in(path.parent().unwrap())?;
        tmp.write_all(&bytes)?;
        tmp.persist(&path).map_err(|e| e.error)?;
        Ok(())
    }
    pub fn load(grid: &str, month: Month) -> Result<Option<Self>> {
        let path = month.file(grid);
        let bytes = match std::fs::read(&path) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        if bytes.len() < 26 || &bytes[..6] != MAGIC {
            bail!("{} is not a humprint reference file", path.display());
        }
        let nominal = f64::from_le_bytes(bytes[14..22].try_into().unwrap());
        let n = u32::from_le_bytes(bytes[22..26].try_into().unwrap()) as usize;
        if bytes.len() != 26 + 2 * n || n != month.seconds() {
            bail!("{} is truncated or corrupt; delete it and fetch again", path.display());
        }
        let values = bytes[26..].chunks_exact(2).map(|c| i16::from_le_bytes([c[0], c[1]])).collect();
        Ok(Some(MonthData { month, nominal, values }))
    }
}

/// A continuous run of reference values (NaN = missing) starting at `start`.
pub struct Series {
    pub start: DateTime<Utc>,
    pub values: Vec<f64>,
    pub nominal: f64,
}

pub fn load_range(grid: &str, from: DateTime<Utc>, to: DateTime<Utc>) -> Result<(Series, Vec<Month>)> {
    let mut values = Vec::new();
    let mut nominal = None;
    let mut missing = Vec::new();
    for m in months_between(from, to) {
        match MonthData::load(grid, m)? {
            Some(d) => {
                nominal.get_or_insert(d.nominal);
                values.extend((0..d.values.len()).map(|i| d.get(i)));
            }
            None => {
                missing.push(m);
                values.extend(std::iter::repeat_n(f64::NAN, m.seconds()));
            }
        }
    }
    let start = Month::of(from).start();
    let a = (from - start).num_seconds().max(0) as usize;
    let b = ((to - start).num_seconds().max(0) as usize + 1).min(values.len());
    Ok((Series { start: start + chrono::Duration::seconds(a as i64), values: values[a.min(b)..b].to_vec(), nominal: nominal.unwrap_or(f64::NAN) }, missing))
}

pub fn list() -> Result<Vec<(String, Vec<(Month, f64, f64)>)>> {
    let dir = data_dir().join("refs");
    let mut out = vec![];
    let Ok(rd) = std::fs::read_dir(&dir) else { return Ok(out) };
    let mut grids: Vec<_> = rd.filter_map(|e| e.ok()).filter(|e| e.path().is_dir()).map(|e| e.file_name().to_string_lossy().to_string()).collect();
    grids.sort();
    for g in grids {
        let mut months = vec![];
        for e in std::fs::read_dir(grid_dir(&g))?.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if let Some(stem) = name.strip_suffix(".bin")
                && let Some((y, m)) = stem.split_once('-')
                && let (Ok(y), Ok(m)) = (y.parse(), m.parse())
            {
                let month = Month { year: y, month: m };
                if let Ok(Some(d)) = MonthData::load(&g, month) {
                    months.push((month, d.nominal, d.coverage()));
                }
            }
        }
        months.sort_by_key(|x| x.0);
        out.push((g, months));
    }
    Ok(out)
}

// ---------- parsing CSV time series ----------

/// Accepts unix seconds, ISO 8601 with Z or an offset, "YYYY-MM-DD HH:MM:SS[.fff]" (UTC),
/// "YYYY-MM-DD HH:MM:SS +0100", a bare date (midnight UTC) and "DD/MM/YYYY HH:MM:SS".
pub fn parse_timestamp(s: &str) -> Option<DateTime<Utc>> {
    let s = s.trim().trim_matches('"');
    if let Ok(x) = s.parse::<f64>()
        && x > 1e8
    {
        return DateTime::from_timestamp(x.floor() as i64, 0);
    }
    if let Ok(t) = DateTime::parse_from_rfc3339(s) {
        return Some(t.with_timezone(&Utc));
    }
    for f in ["%Y-%m-%d %H:%M:%S %z", "%Y-%m-%d %H:%M:%S%.f %z", "%Y-%m-%dT%H:%M:%S%z"] {
        if let Ok(t) = DateTime::parse_from_str(s, f) {
            return Some(t.with_timezone(&Utc));
        }
    }
    for f in ["%Y-%m-%d %H:%M:%S", "%Y-%m-%d %H:%M:%S%.f", "%Y-%m-%dT%H:%M:%S", "%Y-%m-%dT%H:%M:%S%.f", "%d/%m/%Y %H:%M:%S", "%d/%m/%Y %H:%M"] {
        if let Ok(t) = NaiveDateTime::parse_from_str(s, f) {
            return Some(t.and_utc());
        }
    }
    NaiveDate::parse_from_str(s, "%Y-%m-%d").ok().map(|d| d.and_hms_opt(0, 0, 0).unwrap().and_utc())
}

/// Reads `time,frequency` rows (header optional, extra columns ignored) into month buffers.
pub fn ingest_csv<R: std::io::BufRead>(reader: R, nominal: f64, months: &mut std::collections::BTreeMap<Month, MonthData>) -> Result<(usize, usize)> {
    let (mut ok, mut bad) = (0, 0);
    for line in reader.lines() {
        let line = line?;
        let mut cols = line.split([',', ';', '\t']);
        let (Some(t), Some(f)) = (cols.next(), cols.next()) else { continue };
        let (Some(t), Ok(f)) = (parse_timestamp(t), f.trim().trim_matches('"').parse::<f64>()) else {
            bad += 1;
            continue;
        };
        if (f - nominal).abs() > 2.0 {
            bad += 1;
            continue;
        }
        let m = Month::of(t);
        months.entry(m).or_insert_with(|| MonthData::empty(m, nominal)).set(t, f);
        ok += 1;
    }
    Ok((ok, bad))
}

/// Merges freshly read months into what's on disk (new values win) and saves them.
pub fn merge_save(grid: &str, months: std::collections::BTreeMap<Month, MonthData>) -> Result<Vec<(Month, f64)>> {
    let mut out = vec![];
    for (m, new) in months {
        let mut base = MonthData::load(grid, m)?.unwrap_or_else(|| MonthData::empty(m, new.nominal));
        if (base.nominal - new.nominal).abs() > 0.1 {
            bail!("{grid} is a {} Hz grid; refusing to mix in {} Hz data", base.nominal, new.nominal);
        }
        for (i, v) in new.values.iter().enumerate() {
            if *v != MISSING {
                base.values[i] = *v;
            }
        }
        base.save(grid)?;
        out.push((m, base.coverage()));
    }
    Ok(out)
}

// ---------- NESO (Great Britain) ----------

fn agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_global(Some(std::time::Duration::from_secs(900)))
        .user_agent(concat!("humprint/", env!("CARGO_PKG_VERSION")))
        .build()
        .into()
}

fn neso_month_urls() -> Result<std::collections::HashMap<Month, String>> {
    let v: serde_json::Value = agent().get(NESO_INDEX).call().map_err(|e| anyhow::anyhow!("{e}")).context("NESO data portal")?.body_mut().with_config().limit(16 << 20).read_json()?;
    let names = ["january", "february", "march", "april", "may", "june", "july", "august", "september", "october", "november", "december"];
    let mut out = std::collections::HashMap::new();
    for r in v["result"]["resources"].as_array().context("NESO index has no resources")? {
        let name = r["name"].as_str().unwrap_or("").to_lowercase();
        let url = r["path"].as_str().or(r["url"].as_str()).unwrap_or("");
        let mut parts = name.split('_');
        let (Some(mn), Some(yr)) = (parts.next(), parts.next()) else { continue };
        let (Some(mi), Ok(y)) = (names.iter().position(|n| *n == mn), yr.parse::<i32>()) else { continue };
        if !url.is_empty() {
            out.insert(Month { year: y, month: mi as u32 + 1 }, url.to_string());
        }
    }
    Ok(out)
}

/// Downloads any GB months in the range that aren't stored yet. `progress` gets status lines.
pub fn ensure_gb(from: DateTime<Utc>, to: DateTime<Utc>, progress: &mut dyn FnMut(&str)) -> Result<Vec<Month>> {
    let need: Vec<Month> = months_between(from, to).into_iter().filter(|m| !m.file("gb").exists()).collect();
    if need.is_empty() {
        return Ok(vec![]);
    }
    let urls = neso_month_urls()?;
    let mut unavailable = vec![];
    for m in need {
        let Some(url) = urls.get(&m) else {
            unavailable.push(m);
            continue;
        };
        progress(&format!("downloading GB grid frequency {m} from NESO…"));
        let mut resp = agent().get(url).call().map_err(|e| anyhow::anyhow!("{e}")).with_context(|| format!("downloading {m}"))?;
        let body = resp.body_mut().with_config().limit(512 << 20).read_to_vec()?;
        let text = if body.starts_with(b"PK") {
            let mut z = zip::ZipArchive::new(std::io::Cursor::new(body)).context("bad zip from NESO")?;
            let mut f = z.by_index(0)?;
            let mut s = Vec::new();
            f.read_to_end(&mut s)?;
            s
        } else {
            body
        };
        let mut months = std::collections::BTreeMap::new();
        let (ok, _) = ingest_csv(std::io::BufReader::new(&text[..]), 50.0, &mut months)?;
        if ok == 0 {
            bail!("NESO file for {m} had no readable rows");
        }
        // A file can spill a few seconds into the neighbouring month; keep only its own month.
        months.retain(|k, _| *k == m);
        let saved = merge_save("gb", months)?;
        let cov = saved.first().map(|s| s.1).unwrap_or(0.0);
        progress(&format!("stored {m}: {ok} seconds, {:.1}% coverage", cov * 100.0));
    }
    Ok(unavailable)
}

pub fn grid_exists(grid: &str) -> bool {
    Path::new(&grid_dir(grid)).is_dir()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timestamp_formats_from_neso_and_elsewhere() {
        let want = Utc.with_ymd_and_hms(2019, 6, 1, 0, 0, 0).unwrap();
        assert_eq!(parse_timestamp("2019-06-01 01:00:00 +0100"), Some(want));
        assert_eq!(parse_timestamp("2019-06-01"), Some(want));
        assert_eq!(parse_timestamp("01/06/2019 00:00:00"), Some(want));
        assert_eq!(parse_timestamp("2019-06-01T00:00:00Z"), Some(want));
        assert_eq!(parse_timestamp(&want.timestamp().to_string()), Some(want));
        assert_eq!(parse_timestamp("2019-06-01 00:00:00.000"), Some(want));
        assert_eq!(parse_timestamp("dtm"), None);
    }

    #[test]
    fn month_files_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        unsafe { std::env::set_var("HUMPRINT_DATA", dir.path()) };
        let csv = "dtm,f\n2026-10-01,50.048\n2026-10-01 00:00:01,50.044\n2026-10-31 23:59:59,49.984\n";
        let mut months = std::collections::BTreeMap::new();
        assert_eq!(ingest_csv(std::io::BufReader::new(csv.as_bytes()), 50.0, &mut months).unwrap(), (3, 1));
        merge_save("t", months).unwrap();
        let m = Month { year: 2026, month: 10 };
        let d = MonthData::load("t", m).unwrap().unwrap();
        assert!((d.get(0) - 50.048).abs() < 1e-9);
        assert!((d.get(1) - 50.044).abs() < 1e-9);
        assert!(d.get(2).is_nan());
        assert!((d.get(m.seconds() - 1) - 49.984).abs() < 1e-9);
        let (s, missing) = load_range("t", m.start(), m.start() + chrono::Duration::seconds(5)).unwrap();
        assert_eq!(s.values.len(), 6);
        assert!(missing.is_empty());
        unsafe { std::env::remove_var("HUMPRINT_DATA") };
    }
}
