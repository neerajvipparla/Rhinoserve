//! Background housekeeping and observation: log rotation and pruning now, metrics sampling,
//! uptime checks and alerts in the sections below as they are added.

use crate::alerts::{self, AlertSettings, Event};
use crate::logs;
use crate::state::AppState;
use rhinoserve_core::models::{Alert, MetricPoint, Plan, Project, RouteSample};
use rhinoserve_core::util::now;
use rhinoserve_proxy::Snapshot;
use rhinoserve_run::health;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{Semaphore, watch};
use tokio::task::JoinSet;

const CHECK_CONCURRENCY: usize = 16;
const CHECKS_KEEP_SECS: i64 = 30 * 24 * 3600;
const ALERTS_KEEP_SECS: i64 = 90 * 24 * 3600;

const RAW_METRICS_KEEP_SECS: i64 = 24 * 3600;
/// Per-route samples are only kept for a day: there can be many routes per project.
const ROUTE_METRICS_KEEP_SECS: i64 = 24 * 3600;
const METRICS_KEEP_SECS: i64 = 30 * 24 * 3600;
/// Host samples over the threshold, in a row, before a resource alert fires.
const SUSTAINED: usize = 3;
/// A resource alert resolves only once the value is this far below its threshold, so a value
/// hovering at the line does not flap.
const HYSTERESIS: f64 = 5.0;

const AUDIT_KEEP_SECS: i64 = 365 * 24 * 3600;
const AUDIT_KEEP_ROWS: i64 = 100_000;
const AUDIT_PRUNE_EVERY: Duration = Duration::from_secs(3600);

/// One tick every `monitor_interval`: everything that must run on a timer but need not be
/// prompt. Each tick runs to completion before the next sleep starts.
pub async fn run(state: AppState, mut stop: watch::Receiver<bool>) {
    let interval = state.opts.monitor_interval;
    tracing::info!("housekeeping every {}s", interval.as_secs_f64());
    let mut last_audit_prune: Option<Instant> = None;
    let mut sampler = Sampler::new();
    loop {
        tokio::select! {
            _ = tokio::time::sleep(interval) => {}
            _ = stop.wait_for(|s| *s) => return,
        }
        housekeeping(&state, &mut last_audit_prune).await;
        sample_metrics(&state, &mut sampler).await;
    }
}

/// State carried between sampling ticks: the proxy counters at the previous tick, so each tick
/// records what happened since, and when that tick was.
struct Sampler {
    prev: HashMap<i64, Snapshot>,
    prev_routes: HashMap<(i64, String), Snapshot>,
    last: Instant,
    /// rhinoserve's own cumulative CPU seconds at the previous tick.
    own_cpu: Option<(Instant, f64)>,
}

impl Sampler {
    fn new() -> Self {
        Self { prev: HashMap::new(), prev_routes: HashMap::new(), last: Instant::now(), own_cpu: None }
    }
}

/// The request-side columns of a metrics row: counts since the last tick, and latency
/// percentiles of just those requests.
fn request_columns(point: &mut MetricPoint, delta: &Snapshot, span_s: f64) {
    let n = |v: u64| i64::try_from(v).ok();
    point.req = n(delta.requests);
    point.s2xx = n(delta.s2xx);
    point.s3xx = n(delta.s3xx);
    point.s4xx = n(delta.s4xx);
    point.s5xx = n(delta.s5xx);
    point.limited = n(delta.limited);
    point.bytes_out = n(delta.bytes_out);
    point.span_s = Some(span_s);
    point.p50_ms = delta.quantile_ms(0.50);
    point.p95_ms = delta.quantile_ms(0.95);
}

/// What each route did since the previous tick: one sample for every route that saw a request.
/// `now` is replaced into `prev` so the next tick diffs against this one; projects that no longer
/// exist are dropped (their rows would also be refused by the database).
fn route_samples(
    prev: &mut HashMap<(i64, String), Snapshot>,
    now: Vec<(i64, Vec<(String, Snapshot)>)>,
    known: &HashSet<i64>,
    ts: i64,
    span_s: f64,
) -> Vec<(i64, RouteSample)> {
    let empty = Snapshot::default();
    let n = |v: u64| i64::try_from(v).unwrap_or(i64::MAX);
    let mut out = Vec::new();
    let mut next = HashMap::new();
    for (project, routes) in now {
        if !known.contains(&project) {
            continue;
        }
        for (route, snap) in routes {
            let delta = snap.since(prev.get(&(project, route.clone())).unwrap_or(&empty));
            if delta.requests > 0 {
                out.push((
                    project,
                    RouteSample {
                        route: route.clone(),
                        ts,
                        span_s,
                        req: n(delta.requests),
                        s2xx: n(delta.s2xx),
                        s3xx: n(delta.s3xx),
                        s4xx: n(delta.s4xx),
                        s5xx: n(delta.s5xx),
                        limited: n(delta.limited),
                        upstream_errors: n(delta.upstream_errors),
                        bytes_out: n(delta.bytes_out),
                        p50_ms: delta.quantile_ms(0.50),
                        p95_ms: delta.quantile_ms(0.95),
                    },
                ));
            }
            next.insert((project, route), snap);
        }
    }
    *prev = next;
    out
}

/// Record what each live app and the host are using, and how many requests each served, since
/// the previous tick. One row per project holding every figure, written in one transaction.
async fn sample_metrics(state: &AppState, sampler: &mut Sampler) {
    sample_metrics_at(state, sampler, now()).await;
}

/// `ts` is a parameter so tests can place ticks on distinct seconds. In production consecutive
/// ticks are at least `monitor_interval` (>= 1s) apart, so each gets its own timestamp.
async fn sample_metrics_at(state: &AppState, sampler: &mut Sampler, ts: i64) {
    let span_s = sampler.last.elapsed().as_secs_f64().max(0.001);
    sampler.last = Instant::now();
    let counters: HashMap<i64, Snapshot> = state.proxy.snapshots().into_iter().collect();
    let empty = Snapshot::default();
    let mut batch: Vec<(String, MetricPoint)> = Vec::new();
    let mut known: HashSet<i64> = HashSet::new();

    match state.db.list_projects() {
        Ok(projects) => {
            known.extend(projects.iter().map(|p| p.id));
            for project in projects {
                // Resources only for what the proxy is serving (same rule as the uptime checks)...
                let stats = match project.current_deploy_id {
                    Some(deploy) if state.proxy.upstream_of(project.id).is_some() => state.runner.stats(deploy).await,
                    _ => None,
                };
                // ...but request counts for any project with counters: a project answering 503s has
                // no upstream and must still show them, and a static site has no process stats.
                let delta = counters.get(&project.id).map(|now| now.since(sampler.prev.get(&project.id).unwrap_or(&empty)));
                if stats.is_none() && delta.as_ref().is_none_or(|d| d.requests == 0) {
                    continue;
                }
                let mut point = MetricPoint { ts, ..Default::default() };
                if let Some(st) = stats {
                    point.cpu = st.cpu_percent;
                    // With workers and jobs, because the limit is for all of them. Not during a deploy:
                    // for the command before it and for two releases at once there is extra room.
                    let all = state.runner.project_memory(project.id).filter(|m| !m.deploying);
                    point.mem_bytes = i64::try_from(all.map_or(st.mem_bytes, |m| m.bytes)).ok();
                }
                request_columns(&mut point, &delta.unwrap_or_default(), span_s);
                batch.push((format!("p:{}", project.id), point));
            }
        }
        Err(e) => tracing::error!("listing projects for metrics: {e:#}"),
    }
    // Replaced wholesale: counters of deleted projects drop out instead of accumulating.
    sampler.prev = counters;
    let routes = route_samples(&mut sampler.prev_routes, state.proxy.route_snapshots(), &known, ts, span_s);
    if !routes.is_empty()
        && let Err(e) = state.db.record_route_metrics(&routes) {
            tracing::error!("recording route metrics: {e:#}");
        }

    // rhinoserve's own footprint, so the System page can show what the dashboard itself costs.
    if let Some((cpu_secs, rss)) = rhinoserve_run::stats::self_stats() {
        let tick = Instant::now();
        let cpu = sampler
            .own_cpu
            .and_then(|(then, prev)| rhinoserve_run::stats::cpu_percent(prev, cpu_secs, tick.duration_since(then).as_secs_f64()));
        sampler.own_cpu = Some((tick, cpu_secs));
        batch.push((
            "rhinoserve".to_string(),
            MetricPoint { ts, cpu, mem_bytes: i64::try_from(rss).ok(), ..Default::default() },
        ));
    }

    let root = state.paths.root().to_path_buf();
    let host = tokio::task::spawn_blocking(move || rhinoserve_run::stats::host_sample(&root)).await.ok().flatten();
    let have_host = host.is_some();
    if let Some(h) = host {
        batch.push((
            "host".to_string(),
            MetricPoint {
                ts,
                load_pct: Some(h.load_pct),
                mem_pct: h.mem_used_pct,
                disk_pct: Some(h.disk_used_pct),
                ..Default::default()
            },
        ));
    }
    if batch.is_empty() {
        return;
    }
    match state.db.record_metrics(&batch) {
        Ok(()) if have_host => {
            if let Err(e) = evaluate_host(state) {
                tracing::error!("evaluating host alerts: {e:#}");
            }
        }
        Ok(()) => {}
        Err(e) => tracing::error!("recording metrics: {e:#}"),
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Decision {
    Fire,
    Resolve,
    Hold,
}

/// `values` are the newest `needed` samples of one measure, newest first. Fires after `needed`
/// in a row over `threshold`; resolves once the latest is `HYSTERESIS` below it; otherwise
/// holds. A value that could not be measured (`None`) never fires and never resolves.
pub fn decide(values: &[Option<f64>], threshold: f64, needed: usize) -> Decision {
    let Some(Some(latest)) = values.first().copied() else {
        return Decision::Hold;
    };
    let sustained = values.len() >= needed && values.iter().take(needed).all(|v| v.is_some_and(|v| v > threshold));
    if sustained {
        Decision::Fire
    } else if latest < threshold - HYSTERESIS {
        Decision::Resolve
    } else {
        Decision::Hold
    }
}

fn evaluate_host(state: &AppState) -> anyhow::Result<()> {
    let settings = AlertSettings::load(&state.db)?;
    let recent = state.db.recent_metrics("host", SUSTAINED as i64)?;
    type Pick = fn(&MetricPoint) -> Option<f64>;
    let rules: [(&str, &str, f64, Pick); 3] = [
        ("cpu_high", "CPU load", settings.cpu_pct, |p| p.load_pct),
        ("memory_high", "Memory use", settings.mem_pct, |p| p.mem_pct),
        ("disk_high", "Disk use", settings.disk_pct, |p| p.disk_pct),
    ];
    for (kind, label, threshold, pick) in rules {
        let values: Vec<Option<f64>> = recent.iter().map(pick).collect();
        match decide(&values, threshold, SUSTAINED) {
            Decision::Fire => {
                let now_value = values.first().copied().flatten().unwrap_or_default();
                let message = format!("{label} is at {now_value:.0}% (alert threshold {threshold:.0}%)");
                if let Some(alert) = state.db.open_alert(kind, "host", None, &message)? {
                    tracing::warn!("{message}");
                    state.audit("system", "", "alert.firing", "server", kind);
                    alerts::notify(state, Event::Firing(&alert));
                }
            }
            Decision::Resolve => {
                if let Some(alert) = state.db.resolve_alert(kind, "host")? {
                    let message = format!("{label} is back to normal");
                    tracing::info!("{message}");
                    state.audit("system", "", "alert.resolved", "server", kind);
                    alerts::notify(state, Event::Resolved(&Alert { message, ..alert }));
                }
            }
            Decision::Hold => {}
        }
    }
    Ok(())
}

/// Every `interval`, probe each live app the way the proxy would reach it.
pub async fn run_checks(state: AppState, interval: Duration, mut stop: watch::Receiver<bool>) {
    tracing::info!("uptime checks every {}s", interval.as_secs_f64());
    loop {
        tokio::select! {
            _ = tokio::time::sleep(interval) => {}
            _ = stop.wait_for(|s| *s) => return,
        }
        check_all(&state).await;
    }
}

/// The health path the app declared, if any (same rule as the deploy's health gate).
fn custom_health_path(state: &AppState, project: &Project) -> Option<String> {
    let deploy = state.db.get_deploy(project.current_deploy_id?).ok()??;
    serde_json::from_str::<Plan>(deploy.plan.as_deref()?).ok()?.health
}

async fn check_all(state: &AppState) {
    let projects = match state.db.list_projects() {
        Ok(p) => p,
        Err(e) => {
            tracing::error!("listing projects for uptime checks: {e:#}");
            return;
        }
    };
    let permits = Arc::new(Semaphore::new(CHECK_CONCURRENCY));
    let mut checks = JoinSet::new();
    for project in projects {
        // Check what the proxy is actually serving. No upstream (mid-swap, or still being
        // relaunched after a restart) means there is nothing to check yet, not that it is down.
        let Some(upstream) = state.proxy.upstream_of(project.id) else { continue };
        let custom = custom_health_path(state, &project);
        let permits = permits.clone();
        checks.spawn(async move {
            let _permit = permits.acquire_owned().await.ok();
            let started = Instant::now();
            let code = health::probe(upstream.port, custom.as_deref().unwrap_or("/")).await;
            (project, custom.is_some(), code, started.elapsed())
        });
    }
    while let Some(joined) = checks.join_next().await {
        let Ok((project, custom, code, took)) = joined else { continue };
        let ok = code.is_some_and(|c| health::is_healthy(c, custom));
        let latency = u32::try_from(took.as_millis()).unwrap_or(u32::MAX);
        if let Err(e) = state.db.record_check(project.id, ok, code, Some(latency)) {
            tracing::error!("recording a check for {}: {e:#}", project.name);
            continue;
        }
        if let Err(e) = evaluate_down(state, &project) {
            tracing::error!("evaluating uptime of {}: {e:#}", project.name);
        }
    }
}

/// Down after N consecutive failed checks, back up after one success. Previews are checked and
/// charted but never page anyone.
fn evaluate_down(state: &AppState, project: &Project) -> anyhow::Result<()> {
    if project.parent_id.is_some() {
        return Ok(());
    }
    let needed = i64::from(AlertSettings::load(&state.db)?.down_checks.max(1));
    let recent = state.db.recent_checks(project.id, needed)?;
    let scope = format!("p:{}", project.id);
    if recent.len() as i64 == needed && recent.iter().all(|c| !c.ok) {
        let message = format!("{} is not responding ({needed} failed checks in a row)", project.name);
        if let Some(alert) = state.db.open_alert("down", &scope, Some(project.id), &message)? {
            tracing::warn!("{message}");
            state.audit("system", "", "alert.firing", &project.name, "down");
            alerts::notify(state, Event::Firing(&alert));
        }
    } else if recent.first().is_some_and(|c| c.ok)
        && let Some(alert) = state.db.resolve_alert("down", &scope)? {
            let message = format!("{} is responding again", project.name);
            tracing::info!("{message}");
            state.audit("system", "", "alert.resolved", &project.name, "down");
            alerts::notify(state, Event::Resolved(&Alert { message, ..alert }));
        }
    Ok(())
}

async fn housekeeping(state: &AppState, last_audit_prune: &mut Option<Instant>) {
    let (root, max) = (state.paths.root().to_path_buf(), state.opts.log_max_bytes);
    match tokio::task::spawn_blocking(move || logs::rotate_all(&root, max)).await {
        Ok(0) => {}
        Ok(n) => tracing::info!("rotated {n} app log(s) over {} bytes", max),
        Err(e) => tracing::error!("log rotation task: {e}"),
    }

    if last_audit_prune.is_none_or(|t| t.elapsed() > AUDIT_PRUNE_EVERY) {
        *last_audit_prune = Some(Instant::now());
        match state.db.prune_audit(now() - AUDIT_KEEP_SECS, AUDIT_KEEP_ROWS) {
            Ok(0) => {}
            Ok(n) => tracing::info!("pruned {n} old audit entries"),
            Err(e) => tracing::error!("pruning audit log: {e:#}"),
        }
        if let Err(e) = state.db.prune_checks(now() - CHECKS_KEEP_SECS) {
            tracing::error!("pruning uptime checks: {e:#}");
        }
        if let Err(e) = state.db.prune_alerts(now() - ALERTS_KEEP_SECS) {
            tracing::error!("pruning resolved alerts: {e:#}");
        }
        match state.db.rollup_metrics(now(), RAW_METRICS_KEEP_SECS) {
            Ok(0) => {}
            Ok(n) => tracing::info!("rolled {n} raw metric samples up into 15-minute averages"),
            Err(e) => tracing::error!("rolling up metrics: {e:#}"),
        }
        if let Err(e) = state.db.prune_metrics(now() - METRICS_KEEP_SECS) {
            tracing::error!("pruning old metrics: {e:#}");
        }
        if let Err(e) = state.db.prune_route_metrics(now() - ROUTE_METRICS_KEEP_SECS) {
            tracing::error!("pruning route metrics: {e:#}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::test_state;

    fn checks(state: &AppState, project: i64, results: &[bool]) {
        for ok in results {
            state.db.record_check(project, *ok, ok.then_some(200), Some(5)).unwrap();
            evaluate_down(state, &state.db.get_project(project).unwrap().unwrap()).unwrap();
        }
    }

    #[test]
    fn down_after_n_failures_up_after_one_success_and_never_twice() {
        let state = test_state();
        let p = state.db.create_project("api", "/r", "main").unwrap();
        let firing = || state.db.firing_alerts().unwrap().len();

        checks(&state, p, &[true, false, false]);
        assert_eq!(firing(), 0, "two failures are not yet an outage (needs 3)");
        checks(&state, p, &[false]);
        assert_eq!(firing(), 1, "the third consecutive failure fires");
        checks(&state, p, &[false, false, false, false]);
        assert_eq!(firing(), 1, "continued failures do not fire it again");
        assert_eq!(state.db.recent_alerts(10).unwrap().len(), 1);

        checks(&state, p, &[true]);
        assert_eq!(firing(), 0, "one success resolves it");
        let history = state.db.recent_alerts(10).unwrap();
        assert_eq!((history.len(), history[0].state.as_str()), (1, "resolved"));

        checks(&state, p, &[false, true, false, false]);
        assert_eq!(firing(), 0, "a success in between resets the streak");
        checks(&state, p, &[false]);
        assert_eq!(firing(), 1, "a second, separate outage is a new alert");
        assert_eq!(state.db.recent_alerts(10).unwrap().len(), 2);
    }

    #[test]
    fn resource_alerts_need_sustained_samples_and_never_act_on_unknowns() {
        let s = |v: f64| Some(v);
        // Newest first. Threshold 90, 3 samples in a row.
        assert_eq!(decide(&[s(95.0), s(96.0), s(97.0)], 90.0, 3), Decision::Fire);
        assert_eq!(decide(&[s(95.0), s(96.0)], 90.0, 3), Decision::Hold, "too few samples yet");
        assert_eq!(decide(&[s(95.0), s(80.0), s(97.0)], 90.0, 3), Decision::Hold, "one dip breaks the streak");
        assert_eq!(decide(&[s(90.0), s(96.0), s(97.0)], 90.0, 3), Decision::Hold, "exactly at the line is not over it");
        // Unknown values (host memory on macOS) never fire and never resolve.
        assert_eq!(decide(&[None, None, None], 90.0, 3), Decision::Hold);
        assert_eq!(decide(&[None, s(99.0), s(99.0)], 90.0, 3), Decision::Hold, "an unknown latest value holds");
        assert_eq!(decide(&[s(99.0), None, s(99.0)], 90.0, 3), Decision::Hold, "a hole in the streak holds");
        assert_eq!(decide(&[], 90.0, 3), Decision::Hold);
        // Hysteresis: resolve only once clearly below, so hovering at the line does not flap.
        assert_eq!(decide(&[s(88.0), s(95.0), s(95.0)], 90.0, 3), Decision::Hold, "just under: still held");
        assert_eq!(decide(&[s(84.9), s(95.0), s(95.0)], 90.0, 3), Decision::Resolve);
        assert_eq!(decide(&[s(10.0)], 90.0, 3), Decision::Resolve, "resolving needs one sample, not three");
    }

    #[test]
    fn a_disk_alert_fires_once_and_resolves_through_the_database() {
        let state = test_state();
        state.db.set_setting(alerts::K_DISK, "50").unwrap();
        let put = |ts: i64, disk: f64| {
            state.db.record_metric("host", &MetricPoint { ts, disk_pct: Some(disk), ..Default::default() }).unwrap();
            evaluate_host(&state).unwrap();
        };
        put(1, 60.0);
        put(2, 61.0);
        assert!(state.db.firing_alerts().unwrap().is_empty(), "two samples are not enough");
        put(3, 62.0);
        let firing = state.db.firing_alerts().unwrap();
        assert_eq!((firing.len(), firing[0].kind.as_str(), firing[0].scope.as_str()), (1, "disk_high", "host"));
        put(4, 63.0);
        put(5, 64.0);
        assert_eq!(state.db.recent_alerts(10).unwrap().len(), 1, "still one alert while it stays high");
        put(6, 48.0);
        assert_eq!(state.db.firing_alerts().unwrap().len(), 1, "48% is under 50% but not 5 points under: held");
        put(7, 40.0);
        assert!(state.db.firing_alerts().unwrap().is_empty(), "clearly below: resolved");
        assert_eq!(state.db.recent_alerts(10).unwrap()[0].state, "resolved");
        // No memory figure on this "machine": nothing about memory ever fires.
        assert!(state.db.recent_alerts(10).unwrap().iter().all(|a| a.kind == "disk_high"));
    }

    #[test]
    fn a_damaged_webhook_address_or_key_or_a_missing_key_stops_only_the_delivery() {
        let says = |key| format!("the setting {key} cannot be read");
        for (damaged, stored, want) in [
            (alerts::K_URL, "rhs:v1:00", says(alerts::K_URL)),
            (alerts::K_SECRET, "rhs:v1:00", says(alerts::K_SECRET)),
            (alerts::K_SECRET, "", "there is no secret to sign them with".into()),
        ] {
            let state = test_state();
            let p = state.db.create_project("api", "/r", "main").unwrap();
            for (key, value) in [(alerts::K_URL, "https://hooks.example/x"), (alerts::K_SECRET, "s"), (alerts::K_DISK, "50"), (alerts::K_DOWN_CHECKS, "1")] {
                state.db.set_setting(key, value).unwrap();
            }
            state.db.with(|c| Ok(c.execute("UPDATE settings SET value = ?2 WHERE key = ?1", [damaged, stored])?)).unwrap();
            for ts in 1..=3 {
                state.db.record_metric("host", &MetricPoint { ts, disk_pct: Some(60.0), ..Default::default() }).unwrap();
            }
            evaluate_host(&state).unwrap();
            state.db.record_check(p, false, None, None).unwrap();
            evaluate_down(&state, &state.db.get_project(p).unwrap().unwrap()).unwrap();

            let firing = state.db.firing_alerts().unwrap();
            assert_eq!(firing.len(), 2, "{damaged}: {firing:?}");
            for alert in firing {
                let why = alert.last_delivery_error.unwrap_or_default();
                assert!(why.contains(&want), "{why}");
            }
        }
    }

    fn point_of(state: &AppState, project: i64) -> Vec<MetricPoint> {
        state.db.metrics_since(&format!("p:{project}"), 0).unwrap()
    }

    #[tokio::test]
    async fn the_sampler_records_per_tick_request_deltas_for_every_kind_of_project() {
        let state = test_state();
        let served = state.db.create_project("served", "/r", "main").unwrap();
        let broken = state.db.create_project("no-release", "/r", "main").unwrap();
        let quiet = state.db.create_project("quiet", "/r", "main").unwrap();
        state.proxy.set_hosts([("a.test".to_string(), served), ("b.test".to_string(), broken), ("c.test".to_string(), quiet)].into());
        state.proxy.set_upstream(served, Some(rhinoserve_proxy::Upstream::new(1, 1)), None);
        // `broken` has a route but no upstream: it answers 503s. `quiet` has nothing at all.
        let (s, b) = (state.proxy.stats_of(served).unwrap(), state.proxy.stats_of(broken).unwrap());
        for _ in 0..5 {
            s.record(200, 2_000);
        }
        s.record(500, 90_000);
        s.add_bytes_out(600);
        for _ in 0..3 {
            b.record(503, 0);
        }

        let mut sampler = Sampler::new();
        sample_metrics_at(&state, &mut sampler, 1_000).await;
        let first = &point_of(&state, served)[0];
        assert_eq!((first.req, first.s2xx, first.s5xx, first.bytes_out), (Some(6), Some(5), Some(1), Some(600)));
        assert!(first.span_s.unwrap() > 0.0 && first.p95_ms.unwrap() >= 90.0, "{first:?}");
        assert_eq!(first.cpu, None, "no process stats here, so no CPU: and the row was still written");
        let unserved = &point_of(&state, broken)[0];
        assert_eq!((unserved.req, unserved.s5xx), (Some(3), Some(3)), "503s from a project with no upstream are counted");
        assert!(point_of(&state, quiet).is_empty(), "nothing to say about a project with no traffic and no process");

        // The next tick records only what happened since, not the running total.
        for _ in 0..4 {
            s.record(200, 1_000);
        }
        sampler.last -= Duration::from_secs(60);
        sample_metrics_at(&state, &mut sampler, 1_060).await;
        let second = point_of(&state, served);
        assert_eq!(second.len(), 2);
        let last = second.last().unwrap();
        assert_eq!((last.req, last.s5xx), (Some(4), Some(0)), "a delta of 4, not 10");
        assert!((59.0..=61.0).contains(&last.span_s.unwrap()), "{last:?}");
        assert!(last.p95_ms.unwrap() < 5.0, "latency percentiles cover only this tick's requests");

        // A project with counters but no new traffic and no process records nothing more.
        let before = point_of(&state, broken).len();
        sample_metrics_at(&state, &mut sampler, 1_120).await;
        assert_eq!(point_of(&state, broken).len(), before, "no traffic, no row");

        // A deleted project's counters leave the sampler's memory.
        state.proxy.remove_project(served);
        sample_metrics_at(&state, &mut sampler, 1_180).await;
        assert!(!sampler.prev.contains_key(&served));
        // The host is sampled alongside, in the same transaction.
        assert!(!state.db.metrics_since("host", 0).unwrap().is_empty());
    }

    #[tokio::test]
    async fn the_sampler_records_per_route_deltas_and_ignores_deleted_projects() {
        let state = test_state();
        let api = state.db.create_project("api", "/r", "main").unwrap();
        let gone = state.db.create_project("gone", "/r", "main").unwrap();
        state.proxy.set_hosts([("a.test".to_string(), api), ("g.test".to_string(), gone)].into());
        state.proxy.set_upstream(api, Some(rhinoserve_proxy::Upstream::new(1, 1)), None);
        state.proxy.set_upstream(gone, Some(rhinoserve_proxy::Upstream::new(2, 2)), None);
        let routes = state.proxy.route_stats_of(api).unwrap();
        let orders = routes.get("GET", "/orders/1");
        let health = routes.get("GET", "/health");
        for _ in 0..5 {
            orders.record(200, 3_000);
        }
        orders.record(500, 80_000);
        health.record(200, 500);
        state.proxy.route_stats_of(gone).unwrap().get("GET", "/x").record(200, 100);
        // The project row disappears while the proxy still has its counters: nothing may fail.
        state.db.delete_project(gone).unwrap();

        let mut sampler = Sampler::new();
        sample_metrics_at(&state, &mut sampler, 2_000).await;
        let totals = state.db.route_totals(api, 0, 10).unwrap();
        assert_eq!(totals.iter().map(|t| (t.route.as_str(), t.req)).collect::<Vec<_>>(), [("GET /orders/:id", 6), ("GET /health", 1)]);
        assert_eq!((totals[0].served, totals[0].s5xx), (5, 1));
        assert!(totals[0].p95_ms.unwrap() >= 80.0);
        assert!(state.db.route_totals(gone, 0, 10).unwrap().is_empty());

        // Only what happened since the last tick is stored, and a quiet route stores nothing.
        for _ in 0..3 {
            health.record(200, 400);
        }
        sampler.last -= Duration::from_secs(60);
        sample_metrics_at(&state, &mut sampler, 2_060).await;
        let totals = state.db.route_totals(api, 2_050, 10).unwrap();
        assert_eq!(totals.iter().map(|t| (t.route.as_str(), t.req)).collect::<Vec<_>>(), [("GET /health", 3)], "a delta of 3, and /orders was quiet");
        assert_eq!(state.db.route_totals(api, 0, 10).unwrap().iter().find(|t| t.route == "GET /health").unwrap().req, 4);
    }

    #[test]
    fn previews_are_checked_but_never_alert() {
        let state = test_state();
        let parent = state.db.create_project("shop", "/r", "main").unwrap();
        let preview = state.db.create_preview(parent, "shop-x", "/r", "x").unwrap();
        checks(&state, preview, &[false, false, false, false]);
        assert!(state.db.firing_alerts().unwrap().is_empty());
        assert_eq!(state.db.recent_checks(preview, 10).unwrap().len(), 4, "but its checks are recorded");
    }

    #[test]
    fn the_threshold_is_configurable() {
        let state = test_state();
        let p = state.db.create_project("api", "/r", "main").unwrap();
        state.db.set_setting(alerts::K_DOWN_CHECKS, "1").unwrap();
        checks(&state, p, &[false]);
        assert_eq!(state.db.firing_alerts().unwrap().len(), 1, "with a threshold of 1 a single failure fires");
    }

    #[tokio::test]
    async fn what_a_deploy_needs_is_not_an_apps_highest_use() {
        use crate::deploy;
        let runner = std::sync::Arc::new(deploy::tests::TroubledRunner::default());
        *runner.apps_are_fine.lock().unwrap() = true;
        let state = crate::state::test_state_with_runner(runner.clone());
        let files = deploy::tests::repo(&[("index.html", "hi")]);
        let p = deploy::tests::project(&state, "site", &files);
        let d = deploy::trigger(&state, p, "test").await.unwrap();
        assert_eq!(deploy::tests::finished(&state, d).await.status, "live");
        for (ts, deploying) in [(1_000, false), (2_000, true)] {
            *runner.project.lock().unwrap() = Some(rhinoserve_run::ProjectMemory { bytes: ts as u64, background: 0, deploying });
            sample_metrics_at(&state, &mut Sampler::new(), ts).await;
        }
        let used: Vec<_> = state.db.metrics_since(&format!("p:{p}"), 0).unwrap().into_iter().map(|m| m.mem_bytes).collect();
        assert_eq!(used, [Some(1_000), Some(1)], "then only the live one is measured");
    }
}
