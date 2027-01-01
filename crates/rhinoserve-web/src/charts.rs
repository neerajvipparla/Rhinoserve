//! Server-rendered SVG line charts: no JavaScript, no charting library. Colours come from the
//! page's CSS variables, so they follow the light/dark theme.

use maud::{Markup, html};
use rhinoserve_core::util::fmt_ts;

const W: f64 = 600.0;
const H: f64 = 132.0;
const PAD_L: f64 = 44.0;
const PAD_R: f64 = 8.0;
const PAD_T: f64 = 10.0;
const PAD_B: f64 = 22.0;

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

/// Plot-space coordinates for `points`, split into unbroken stretches. A gap longer than
/// `gap_secs` between neighbours starts a new stretch, so missing data shows as missing instead of
/// a straight line across it. Non-finite values are skipped.
fn stretches(points: &[(i64, f64)], start: i64, end: i64, ymax: f64, gap_secs: i64) -> Vec<Vec<(f64, f64)>> {
    let span = (end - start).max(1) as f64;
    let (iw, ih) = (W - PAD_L - PAD_R, H - PAD_T - PAD_B);
    let mut out: Vec<Vec<(f64, f64)>> = Vec::new();
    let mut current: Vec<(f64, f64)> = Vec::new();
    let mut last_ts: Option<i64> = None;
    for &(ts, v) in points {
        if !v.is_finite() {
            continue;
        }
        if last_ts.is_some_and(|t| ts - t > gap_secs) && !current.is_empty() {
            out.push(std::mem::take(&mut current));
        }
        let x = PAD_L + ((ts - start) as f64 / span).clamp(0.0, 1.0) * iw;
        let y = PAD_T + ih - (v / ymax).clamp(0.0, 1.0) * ih;
        current.push((x, y));
        last_ts = Some(ts);
    }
    if !current.is_empty() {
        out.push(current);
    }
    out
}

fn line(seg: &[(f64, f64)]) -> String {
    match seg {
        [] => String::new(),
        // A single sample has no line; draw a short dash so it is still visible.
        [(x, y)] => format!("M{:.1} {:.1} L{:.1} {:.1}", x - 1.5, y, x + 1.5, y),
        _ => seg
            .iter()
            .enumerate()
            .map(|(i, (x, y))| format!("{}{:.1} {:.1}", if i == 0 { "M" } else { "L" }, x, y))
            .collect::<Vec<_>>()
            .join(" "),
    }
}

/// The line paths for one series, one per unbroken stretch.
pub fn segments(points: &[(i64, f64)], start: i64, end: i64, ymax: f64, gap_secs: i64) -> Vec<String> {
    stretches(points, start, end, ymax, gap_secs).iter().map(|s| line(s)).collect()
}

/// A filled area under a stretch, down to the axis. Single points get none.
fn area(seg: &[(f64, f64)]) -> Option<String> {
    if seg.len() < 2 {
        return None;
    }
    let base = H - PAD_B;
    let (first, last) = (seg[0], seg[seg.len() - 1]);
    Some(format!("{} L{:.1} {:.1} L{:.1} {:.1} Z", line(seg), last.0, base, first.0, base))
}

fn hhmm(ts: i64) -> String {
    // `YYYY-MM-DD HH:MM:SS UTC` -> `HH:MM`
    fmt_ts(ts).get(11..16).unwrap_or("").to_string()
}

pub struct Series<'a> {
    pub label: &'a str,
    /// A CSS colour, normally a theme variable such as `var(--chart-1)`.
    pub color: &'a str,
    pub points: &'a [(i64, f64)],
}

fn fmt_axis(v: f64) -> String {
    if v >= 100.0 { format!("{v:.0}") } else if v >= 10.0 { format!("{v:.1}") } else { format!("{v:.2}") }
}

/// A chart of one or more series on a shared scale. The first series is drawn with a soft fill.
/// `min_ymax` keeps a quiet series from looking dramatic; `fixed_max` pins the scale (percentages).
pub fn chart_multi(
    title: &str,
    unit: &str,
    series: &[Series],
    window: (i64, i64),
    gap_secs: i64,
    min_ymax: f64,
    fixed_max: Option<f64>,
) -> Markup {
    let peak = series
        .iter()
        .flat_map(|s| s.points.iter().map(|p| p.1))
        .filter(|v| v.is_finite())
        .fold(0.0, f64::max);
    let ymax = fixed_max.unwrap_or_else(|| nice_max(peak * 1.1, min_ymax));
    let latest = series.first().and_then(|s| s.points.iter().rev().find(|p| p.1.is_finite()).map(|p| p.1));
    let (iw, ih) = (W - PAD_L - PAD_R, H - PAD_T - PAD_B);
    let any_points = series.iter().any(|s| !s.points.is_empty());
    html! {
        div.chartbox {
            div.charthead {
                strong { (title) }
                @if let Some(v) = latest { span.muted { "now " (fmt_axis(v)) (unit) } }
                @else { span.muted { "no data yet" } }
                @if series.len() > 1 {
                    span.legend { @for s in series { span { i style=(format!("background:{}", s.color)) {} (s.label) } } }
                }
            }
            svg.chart viewBox=(format!("0 0 {W} {H}")) role="img" aria-label=(format!("{title}, last 24 hours")) {
                @for frac in [0.0, 0.5, 1.0] {
                    line x1=(PAD_L) x2=(PAD_L + iw) y1=(PAD_T + ih * (1.0 - frac)) y2=(PAD_T + ih * (1.0 - frac))
                        stroke="var(--border)" stroke-width="1" {}
                    text x=(PAD_L - 6.0) y=(PAD_T + ih * (1.0 - frac) + 4.0) text-anchor="end" { (fmt_axis(ymax * frac)) }
                }
                text x=(PAD_L) y=(H - 5.0) { (hhmm(window.0)) }
                text x=(PAD_L + iw) y=(H - 5.0) text-anchor="end" { (hhmm(window.1)) " UTC" }
                @if any_points {
                    @for (i, s) in series.iter().enumerate() {
                        @for seg in stretches(s.points, window.0, window.1, ymax, gap_secs) {
                            @if i == 0 {
                                @if let Some(a) = area(&seg) {
                                    path d=(a) fill=(s.color) opacity="0.12" stroke="none" {}
                                }
                            }
                            path d=(line(&seg)) fill="none" stroke=(s.color) stroke-width="1.6" stroke-linejoin="round" stroke-linecap="round" {}
                        }
                    }
                }
            }
        }
    }
}

/// One series with the default colour. See [`chart_multi`].
pub fn chart(
    title: &str,
    unit: &str,
    points: &[(i64, f64)],
    window: (i64, i64),
    gap_secs: i64,
    min_ymax: f64,
    fixed_max: Option<f64>,
) -> Markup {
    chart_multi(
        title,
        unit,
        &[Series { label: title, color: "var(--chart-1)", points }],
        window,
        gap_secs,
        min_ymax,
        fixed_max,
    )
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
        assert_eq!(segments(&pts, 0, 1100, 100.0, 10_000).len(), 1);
    }

    #[test]
    fn degenerate_inputs_do_not_panic_or_emit_garbage() {
        assert!(segments(&[], 0, 100, 10.0, 60).is_empty());
        assert_eq!(segments(&[(50, 5.0)], 0, 100, 10.0, 60).len(), 1, "a lone sample is drawn as a dash");
        let nan = segments(&[(0, f64::NAN), (10, 1.0), (20, f64::INFINITY), (30, 2.0)], 0, 100, 10.0, 60);
        assert_eq!(nan.len(), 1);
        assert!(!nan[0].contains("NaN") && !nan[0].contains("inf"), "{nan:?}");
        let clamped = segments(&[(-50, 500.0), (500, -3.0)], 0, 0, 10.0, 10_000);
        assert!(!clamped[0].contains("NaN"), "{clamped:?}");
    }

    #[test]
    fn a_chart_renders_labelled_axes_and_the_latest_value() {
        let html = chart("CPU", "%", &[(0, 10.0), (60, 42.5)], (0, 3600), 180, 10.0, None).into_string();
        assert!(html.contains("<svg") && html.contains("<path") && html.contains("CPU"));
        assert!(html.contains("now 42.50%") || html.contains("now 42.5%"), "{html}");
        assert!(html.contains("00:00") && html.contains("01:00 UTC"), "x-axis labels: {html}");
        let empty = chart("CPU", "%", &[], (0, 3600), 180, 10.0, None).into_string();
        assert!(empty.contains("no data yet") && !empty.contains("<path"));
    }

    #[test]
    fn several_series_share_a_scale_and_get_a_legend() {
        let a = [(0, 10.0), (60, 80.0)];
        let b = [(0, 1.0), (60, 2.0)];
        let html = chart_multi(
            "Requests",
            "/min",
            &[
                Series { label: "total", color: "var(--chart-1)", points: &a },
                Series { label: "errors", color: "var(--destructive)", points: &b },
            ],
            (0, 120),
            180,
            5.0,
            None,
        )
        .into_string();
        assert!(html.contains("total") && html.contains("errors") && html.contains("legend"));
        assert!(html.contains("var(--destructive)") && html.contains("var(--chart-1)"));
        assert_eq!(html.matches("stroke-width=\"1.6\"").count(), 2, "one line per series");
        assert!(html.contains("opacity=\"0.12\""), "the first series has a soft fill");
        // Shared scale: the 80 sets the top of the axis (rounded up), so 2 sits near the bottom.
        assert!(html.contains(">100<") || html.contains(">100.0<") || html.contains(">100.00<"), "{html}");
    }
}
