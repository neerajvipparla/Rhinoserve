//! Server-rendered SVG line charts: no JavaScript, no charting library, readable in light and
//! dark mode through the page's CSS variables.

use maud::{Markup, html};
use serveit_core::util::fmt_ts;

const W: f64 = 600.0;
const H: f64 = 120.0;
const PAD_L: f64 = 44.0;
const PAD_R: f64 = 8.0;
const PAD_T: f64 = 10.0;
const PAD_B: f64 = 20.0;

/// The next "round" number above `v`: 1, 2 or 5 times a power of ten, but never below `floor`.
pub fn nice_max(v: f64, floor: f64) -> f64 {
    let v = v.max(floor);
    if !v.is_finite() || v <= 0.0 {
        return floor.max(1.0);
    }
    let pow = 10f64.powf(v.log10().floor());
    for m in [1.0, 2.0, 5.0, 10.0] {
        if v <= m * pow {
            return m * pow;
        }
    }
    10.0 * pow
}

/// SVG path strings for `points` (timestamp, value), one per unbroken stretch. A gap longer
/// than `gap_secs` between neighbours breaks the line, so missing data shows as missing instead
/// of being drawn as a straight line across it. Non-finite values are skipped.
pub fn segments(points: &[(i64, f64)], start: i64, end: i64, ymax: f64, gap_secs: i64) -> Vec<String> {
    let span = (end - start).max(1) as f64;
    let (iw, ih) = (W - PAD_L - PAD_R, H - PAD_T - PAD_B);
    let xy = |ts: i64, v: f64| {
        let x = PAD_L + ((ts - start) as f64 / span).clamp(0.0, 1.0) * iw;
        let y = PAD_T + ih - (v / ymax).clamp(0.0, 1.0) * ih;
        (x, y)
    };
    let mut out = Vec::new();
    let mut current: Vec<(f64, f64)> = Vec::new();
    let mut last_ts: Option<i64> = None;
    let flush = |current: &mut Vec<(f64, f64)>, out: &mut Vec<String>| {
        match current.len() {
            0 => {}
            // A single sample has no line; draw a short dash so it is still visible.
            1 => {
                let (x, y) = current[0];
                out.push(format!("M{:.1} {:.1} L{:.1} {:.1}", x - 1.5, y, x + 1.5, y));
            }
            _ => out.push(
                current
                    .iter()
                    .enumerate()
                    .map(|(i, (x, y))| format!("{}{:.1} {:.1}", if i == 0 { "M" } else { "L" }, x, y))
                    .collect::<Vec<_>>()
                    .join(" "),
            ),
        }
        current.clear();
    };
    for &(ts, v) in points {
        if !v.is_finite() {
            continue;
        }
        if last_ts.is_some_and(|t| ts - t > gap_secs) {
            flush(&mut current, &mut out);
        }
        current.push(xy(ts, v));
        last_ts = Some(ts);
    }
    flush(&mut current, &mut out);
    out
}

fn hhmm(ts: i64) -> String {
    // `YYYY-MM-DD HH:MM:SS UTC` -> `HH:MM`
    fmt_ts(ts).get(11..16).unwrap_or("").to_string()
}

/// One chart. `min_ymax` keeps a quiet series from looking dramatic (a flat 2% CPU line should
/// not fill the plot); `fixed_max` pins the scale for percentages.
pub fn chart(
    title: &str,
    unit: &str,
    points: &[(i64, f64)],
    window: (i64, i64),
    gap_secs: i64,
    min_ymax: f64,
    fixed_max: Option<f64>,
) -> Markup {
    let peak = points.iter().map(|p| p.1).filter(|v| v.is_finite()).fold(0.0, f64::max);
    let ymax = fixed_max.unwrap_or_else(|| nice_max(peak * 1.1, min_ymax));
    let latest = points.iter().rev().find(|p| p.1.is_finite()).map(|p| p.1);
    let paths = segments(points, window.0, window.1, ymax, gap_secs);
    let (iw, ih) = (W - PAD_L - PAD_R, H - PAD_T - PAD_B);
    let fmt = |v: f64| if v >= 100.0 { format!("{v:.0}") } else if v >= 10.0 { format!("{v:.1}") } else { format!("{v:.2}") };
    html! {
        div.chartbox {
            div.charthead {
                strong { (title) }
                @if let Some(v) = latest { span.muted { " now " (fmt(v)) (unit) } }
                @else { span.muted { " no data yet" } }
            }
            svg.chart viewBox=(format!("0 0 {W} {H}")) role="img" aria-label=(format!("{title}, last 24 hours")) {
                @for frac in [0.0, 0.5, 1.0] {
                    line x1=(PAD_L) x2=(PAD_L + iw) y1=(PAD_T + ih * (1.0 - frac)) y2=(PAD_T + ih * (1.0 - frac))
                        stroke="var(--line)" stroke-width="1" {}
                    text x=(PAD_L - 6.0) y=(PAD_T + ih * (1.0 - frac) + 4.0) text-anchor="end" { (fmt(ymax * frac)) }
                }
                text x=(PAD_L) y=(H - 4.0) { (hhmm(window.0)) }
                text x=(PAD_L + iw) y=(H - 4.0) text-anchor="end" { (hhmm(window.1)) " UTC" }
                @for d in &paths {
                    path d=(d) fill="none" stroke="var(--acc)" stroke-width="1.6" stroke-linejoin="round" {}
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nice_max_rounds_up_to_1_2_5_steps_with_a_floor() {
        assert_eq!(nice_max(0.0, 10.0), 10.0, "never below the floor");
        assert_eq!(nice_max(3.0, 10.0), 10.0);
        assert_eq!(nice_max(11.0, 10.0), 20.0);
        assert_eq!(nice_max(37.0, 10.0), 50.0);
        assert_eq!(nice_max(51.0, 10.0), 100.0);
        assert_eq!(nice_max(480.0, 10.0), 500.0);
        assert_eq!(nice_max(f64::NAN, 10.0), 10.0);
        assert_eq!(nice_max(-5.0, 0.0), 1.0);
    }

    #[test]
    fn missing_data_breaks_the_line() {
        let pts = [(0, 10.0), (60, 20.0), (120, 30.0), (1000, 40.0), (1060, 50.0)];
        let segs = segments(&pts, 0, 1100, 100.0, 180);
        assert_eq!(segs.len(), 2, "a 880s hole splits the line: {segs:?}");
        assert!(segs[0].starts_with('M') && segs[0].matches('L').count() == 2);
        assert_eq!(segs[1].matches('L').count(), 1);
        // With a generous gap allowance it is one line.
        assert_eq!(segments(&pts, 0, 1100, 100.0, 10_000).len(), 1);
    }

    #[test]
    fn degenerate_inputs_do_not_panic_or_emit_garbage() {
        assert!(segments(&[], 0, 100, 10.0, 60).is_empty());
        let one = segments(&[(50, 5.0)], 0, 100, 10.0, 60);
        assert_eq!(one.len(), 1, "a lone sample is drawn as a dash");
        let nan = segments(&[(0, f64::NAN), (10, 1.0), (20, f64::INFINITY), (30, 2.0)], 0, 100, 10.0, 60);
        assert_eq!(nan.len(), 1);
        assert!(!nan[0].contains("NaN") && !nan[0].contains("inf"), "{nan:?}");
        // start == end must not divide by zero; out-of-window and over-range values are clamped.
        let clamped = segments(&[(-50, 500.0), (500, -3.0)], 0, 0, 10.0, 10_000);
        assert!(!clamped[0].contains("NaN"), "{clamped:?}");
    }

    #[test]
    fn a_chart_renders_labelled_axes_and_the_latest_value() {
        let html = chart("CPU", "%", &[(0, 10.0), (60, 42.5)], (0, 3600), 180, 10.0, None).into_string();
        assert!(html.contains("<svg") && html.contains("<path") && html.contains("CPU"));
        assert!(html.contains("now 42.5%"), "{html}");
        assert!(html.contains("00:00") && html.contains("01:00 UTC"), "x-axis labels: {html}");
        let empty = chart("CPU", "%", &[], (0, 3600), 180, 10.0, None).into_string();
        assert!(empty.contains("no data yet") && !empty.contains("<path"));
    }
}
