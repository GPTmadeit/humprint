//! Braille-dot line plots for the terminal: recording vs grid, overlaid.

pub struct Series<'a> {
    pub values: &'a [f64],
    pub color: &'a str,
}

/// Draws the series into `width` × `height` character cells (2×4 dots each). Returns lines,
/// each prefixed with a y-axis label.
pub fn braille(series: &[Series], width: usize, height: usize, color: bool) -> Vec<String> {
    let (w, h) = (width * 2, height * 4);
    let all = series.iter().flat_map(|s| s.values.iter().cloned()).filter(|v| v.is_finite());
    let (mut lo, mut hi) = all.fold((f64::INFINITY, f64::NEG_INFINITY), |(a, b), v| (a.min(v), b.max(v)));
    if !lo.is_finite() {
        return vec![];
    }
    if hi - lo < 0.002 {
        let m = (hi + lo) / 2.0;
        lo = m - 0.001;
        hi = m + 0.001;
    }
    // cell → bitmask per series
    let mut cells = vec![vec![[0u8; 4]; width]; height];
    for (si, s) in series.iter().enumerate().take(4) {
        let n = s.values.len().max(1);
        let mut prev: Option<(usize, usize)> = None;
        for x in 0..w {
            let i = x * n / w;
            let v = s.values.get(i).copied().unwrap_or(f64::NAN);
            if !v.is_finite() {
                prev = None;
                continue;
            }
            let y = ((hi - v) / (hi - lo) * (h - 1) as f64).round() as usize;
            let (y0, y1) = match prev {
                Some((px, py)) if px + 1 == x => (py.min(y), py.max(y)),
                _ => (y, y),
            };
            for yy in y0..=y1 {
                let (cx, cy) = (x / 2, yy / 4);
                let bit = match (x % 2, yy % 4) {
                    (0, 0) => 0x01,
                    (0, 1) => 0x02,
                    (0, 2) => 0x04,
                    (1, 0) => 0x08,
                    (1, 1) => 0x10,
                    (1, 2) => 0x20,
                    (0, 3) => 0x40,
                    _ => 0x80,
                };
                cells[cy][cx][si] |= bit;
            }
            prev = Some((x, y));
        }
    }
    let mut lines = vec![];
    for (row, line) in cells.iter().enumerate() {
        let label = if row == 0 {
            format!("{hi:>8.3} ┤")
        } else if row == height - 1 {
            format!("{lo:>8.3} ┤")
        } else {
            "         │".to_string()
        };
        let mut s = label;
        for c in line {
            let bits = c.iter().fold(0u8, |a, b| a | b);
            if bits == 0 {
                s.push(' ');
                continue;
            }
            let ch = char::from_u32(0x2800 + bits as u32).unwrap();
            let owners: Vec<usize> = (0..series.len().min(4)).filter(|&i| c[i] != 0).collect();
            if color {
                let code = if owners.len() > 1 { "97" } else { series[owners[0]].color };
                s.push_str(&format!("\x1b[{code}m{ch}\x1b[0m"));
            } else {
                s.push(ch);
            }
        }
        lines.push(s);
    }
    lines
}
