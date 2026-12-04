//! Keeping a graph that ends at now current, as the dashboard does: run the
//! same query over its last few steps and splice them in, rather than reading
//! the whole range again. A port of `tailStart` and `mergeTail` in
//! `@railway/railql`, and of the dashboard's live interval.

use std::collections::{BTreeMap, HashMap};
use std::time::Duration;

use serde_json::{Value, json};

use super::{SeriesEntry, SeriesOutput};

/// How many of a result's last steps a live update reads again: the newest,
/// still filling, and the ones before it that late rows can still change.
pub const TAIL_STEPS: i64 = 5;

/// The most buckets a series result has.
pub const MAX_POINTS: usize = 1000;

/// Where a live update of `result` starts reading, in unix seconds: the
/// first of its last `TAIL_STEPS` buckets. None for a result with none.
pub fn tail_start(result: &SeriesOutput) -> Option<i64> {
    let first = *result.timestamps.first()?;
    let last = *result.timestamps.last()?;
    Some(first.max(last - (TAIL_STEPS - 1) * result.step_seconds))
}

/// Where the live update of `prev` starts reading, or None when a whole run
/// is cheaper: the window, which now starts at `from`, has moved past its
/// last steps.
pub fn live_tail_start(prev: &SeriesOutput, from: i64) -> Option<i64> {
    let start = tail_start(prev)?;
    let step = prev.step_seconds.max(1);
    (start >= from.div_euclid(step) * step).then_some(start)
}

/// What a result shows at a step where a series has no rows: 0 for a
/// Counter, an empty distribution for a Histogram (as far as anything here
/// reads one: its count), a gap otherwise.
fn gap_value(kind: &str) -> Value {
    match kind {
        "Counter" => json!(0),
        "Histogram" => json!({ "count": 0, "sum": 0 }),
        _ => Value::Null,
    }
}

fn is_gap(value: &Value, kind: &str) -> bool {
    match (value, kind) {
        (Value::Null, _) => true,
        (v, "Counter") => v.as_f64() == Some(0.0),
        (v, "Histogram") => v.get("count").and_then(Value::as_f64) == Some(0.0),
        _ => false,
    }
}

/// `base` with `tail`, the same query run from one of `base`'s buckets to
/// now at `base`'s step, spliced in, and the buckets before the one holding
/// `from`, where the window starts now, dropped. Series match by their
/// labels. A series the tail lacks gets the kind's gap value there, one the
/// tail adds gets it before, and one the tail lacks whose every remaining
/// value is a gap has left the window and is dropped. A series updated from
/// the tail takes the tail's display names.
///
/// None when the two don't fit together (another step, kind or unit; a tail
/// that doesn't start on one of `base`'s buckets or right after them) or when
/// the result would have more than `MAX_POINTS` buckets; run the whole query
/// instead.
pub fn merge_tail(base: &SeriesOutput, tail: SeriesOutput, from: i64) -> Option<SeriesOutput> {
    let step = base.step_seconds;
    if step <= 0 || tail.step_seconds != step || tail.kind != base.kind || tail.unit != base.unit {
        return None;
    }
    let (base_first, tail_first) = (*base.timestamps.first()?, *tail.timestamps.first()?);
    let offset = tail_first - base_first;
    if offset < 0 || offset % step != 0 {
        return None;
    }
    let at = usize::try_from(offset / step).ok()?;
    if at > base.timestamps.len() {
        return None;
    }

    let mut joined = base.timestamps[..at].to_vec();
    joined.extend_from_slice(&tail.timestamps);
    let first_kept = from.div_euclid(step) * step;
    let drop = joined.iter().take_while(|&&t| t < first_kept).count();
    if joined.len() - drop > MAX_POINTS {
        return None;
    }

    let gap = gap_value(&base.kind);
    let tail_len = tail.timestamps.len();
    let mut fresh: HashMap<BTreeMap<String, String>, SeriesEntry> = tail
        .series
        .into_iter()
        .map(|s| (s.labels.clone(), s))
        .collect();
    let mut series = Vec::with_capacity(base.series.len());
    for s in &base.series {
        let update = fresh.remove(&s.labels);
        let mut values: Vec<Value> = s.values.iter().take(at).cloned().collect();
        values.resize(at, gap.clone());
        match &update {
            Some(u) => values.extend(u.values.iter().cloned()),
            None => values.extend(std::iter::repeat_n(gap.clone(), tail_len)),
        }
        let values: Vec<Value> = values.split_off(drop.min(values.len()));
        if update.is_none() && values.iter().all(|v| is_gap(v, &base.kind)) {
            continue;
        }
        let names = update.map_or_else(|| s.names.clone(), |u| u.names);
        series.push(SeriesEntry {
            labels: s.labels.clone(),
            names,
            values,
        });
    }
    // The ones the tail adds, in the tail's order.
    let mut added: Vec<SeriesEntry> = fresh.into_values().collect();
    added.sort_by(|a, b| a.labels.cmp(&b.labels));
    let mut label_order = base.label_order.clone();
    for s in added {
        for key in s.labels.keys() {
            if !label_order.contains(key) {
                label_order.push(key.clone());
            }
        }
        let mut values = vec![gap.clone(); at];
        values.extend(s.values);
        series.push(SeriesEntry {
            values: values.split_off(drop.min(values.len())),
            ..s
        });
    }

    Some(SeriesOutput {
        kind: base.kind.clone(),
        unit: base.unit.clone(),
        step_seconds: step,
        window_seconds: base.window_seconds,
        timestamps: joined.split_off(drop),
        series,
        label_order,
        live_tail: base.live_tail,
    })
}

/// The shortest wait between live updates, and the longest while they work.
const LIVE_MIN: Duration = Duration::from_secs(30);
const LIVE_MAX: Duration = Duration::from_secs(3 * 60);
/// The longest wait after live updates failed in a row.
const LIVE_BACKOFF_MAX: Duration = Duration::from_secs(5 * 60);
/// Up to this share of the wait is added, so views opened together don't all
/// ask at once.
const LIVE_JITTER: f64 = 0.1;

/// How long to wait before the next live update: a step, between 30 s and
/// 3 min, plus a jitter fixed by `seed`; doubled for each failure in a row,
/// up to 5 min.
pub fn live_interval(step_seconds: i64, failures: u32, seed: &str) -> Duration {
    let base = Duration::from_secs(step_seconds.max(0) as u64).clamp(LIVE_MIN, LIVE_MAX);
    let jittered = base.mul_f64(1.0 + LIVE_JITTER * unit_hash(seed));
    jittered
        .saturating_mul(2u32.saturating_pow(failures.min(16)))
        .min(LIVE_BACKOFF_MAX)
}

/// A stable number in [0, 1) for a string: FNV-1a over its UTF-16 code
/// units, as the dashboard hashes it.
fn unit_hash(s: &str) -> f64 {
    let mut h: u32 = 0x811c_9dc5;
    for unit in s.encode_utf16() {
        h ^= u32::from(unit);
        h = h.wrapping_mul(0x0100_0193);
    }
    f64::from(h) / 4_294_967_296.0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(service: &str, values: Vec<Value>) -> SeriesEntry {
        SeriesEntry {
            labels: BTreeMap::from([("service".to_string(), service.to_string())]),
            names: BTreeMap::new(),
            values,
        }
    }

    fn result(kind: &str, timestamps: Vec<i64>, series: Vec<SeriesEntry>) -> SeriesOutput {
        SeriesOutput {
            kind: kind.into(),
            unit: "By".into(),
            step_seconds: 60,
            window_seconds: None,
            timestamps,
            series,
            label_order: vec!["service".into()],
            live_tail: true,
        }
    }

    #[test]
    fn a_tail_reads_the_last_five_steps() {
        let r = result("Gauge", (0..10).map(|i| 600 + i * 60).collect(), vec![]);
        assert_eq!(tail_start(&r), Some(600 + 5 * 60));
        let short = result("Gauge", vec![600, 660], vec![]);
        assert_eq!(tail_start(&short), Some(600));
        assert_eq!(tail_start(&result("Gauge", vec![], vec![])), None);
    }

    #[test]
    fn a_window_past_the_tail_reads_everything_again() {
        let r = result("Gauge", (0..10).map(|i| 600 + i * 60).collect(), vec![]);
        // The tail starts at 900; a window from 930 still holds that bucket.
        assert_eq!(live_tail_start(&r, 930), Some(900));
        assert_eq!(live_tail_start(&r, 960), None);
    }

    #[test]
    fn a_tail_splices_in_and_the_window_moves() {
        let base = result(
            "Gauge",
            vec![0, 60, 120, 180],
            vec![
                entry("api", vec![json!(1), json!(2), json!(3), json!(4)]),
                entry("old", vec![json!(9), Value::Null, Value::Null, Value::Null]),
                entry("quiet", vec![json!(5), json!(5), json!(5), json!(5)]),
            ],
        );
        let mut tail = result(
            "Gauge",
            vec![120, 180, 240],
            vec![
                entry("api", vec![json!(30), json!(40), json!(50)]),
                entry("new", vec![json!(7), json!(8), json!(9)]),
            ],
        );
        tail.series[0].names = BTreeMap::from([("service".into(), "API".into())]);

        let merged = merge_tail(&base, tail, 60).unwrap();
        assert_eq!(merged.timestamps, vec![60, 120, 180, 240]);
        let by_service: Vec<(&str, &Vec<Value>)> = merged
            .series
            .iter()
            .map(|s| (s.labels["service"].as_str(), &s.values))
            .collect();
        assert_eq!(
            by_service,
            vec![
                ("api", &vec![json!(2), json!(30), json!(40), json!(50)]),
                // Not in the tail, but it has values left in the window.
                (
                    "quiet",
                    &vec![json!(5), Value::Null, Value::Null, Value::Null]
                ),
                ("new", &vec![Value::Null, json!(7), json!(8), json!(9)]),
            ]
        );
        assert_eq!(merged.series[0].names["service"], "API");
    }

    #[test]
    fn a_counter_fills_its_gaps_with_zero() {
        let base = result(
            "Counter",
            vec![0, 60],
            vec![entry("api", vec![json!(1), json!(2)])],
        );
        let tail = result(
            "Counter",
            vec![60, 120],
            vec![entry("new", vec![json!(3), json!(4)])],
        );
        let merged = merge_tail(&base, tail, 0).unwrap();
        assert_eq!(merged.series[0].values, vec![json!(1), json!(0), json!(0)]);
        assert_eq!(merged.series[1].values, vec![json!(0), json!(3), json!(4)]);
        // A Counter whose every value left is 0 has left the window.
        let tail = result("Counter", vec![120], vec![]);
        let merged = merge_tail(&merged, tail, 60).unwrap();
        assert_eq!(merged.series.len(), 1);
        assert_eq!(merged.series[0].labels["service"], "new");
    }

    #[test]
    fn results_that_do_not_fit_together_are_refused() {
        let base = result("Gauge", vec![0, 60], vec![]);
        let mut other_step = result("Gauge", vec![60], vec![]);
        other_step.step_seconds = 30;
        assert!(merge_tail(&base, other_step, 0).is_none());
        assert!(merge_tail(&base, result("Counter", vec![60], vec![]), 0).is_none());
        // Off the grid, before the start, or past the end with a hole.
        assert!(merge_tail(&base, result("Gauge", vec![90], vec![]), 0).is_none());
        assert!(merge_tail(&base, result("Gauge", vec![-60], vec![]), 0).is_none());
        assert!(merge_tail(&base, result("Gauge", vec![180], vec![]), 0).is_none());
        // Right after the last bucket is fine.
        assert!(merge_tail(&base, result("Gauge", vec![120], vec![]), 0).is_some());
    }

    #[test]
    fn live_updates_wait_a_step_and_back_off() {
        let seed = "metric railway.memory.usage";
        let jitter = 1.0 + LIVE_JITTER * unit_hash(seed);
        assert_eq!(
            live_interval(10, 0, seed),
            Duration::from_secs(30).mul_f64(jitter)
        );
        assert_eq!(
            live_interval(60, 0, seed),
            Duration::from_secs(60).mul_f64(jitter)
        );
        assert_eq!(
            live_interval(3600, 0, seed),
            Duration::from_secs(180).mul_f64(jitter)
        );
        assert_eq!(
            live_interval(60, 1, seed),
            Duration::from_secs(60).mul_f64(jitter) * 2
        );
        assert_eq!(live_interval(60, 10, seed), LIVE_BACKOFF_MAX);
    }

    #[test]
    fn the_jitter_hash_matches_the_dashboard() {
        // FNV-1a of "" is its offset basis; of "a", 0xe40c292c.
        assert_eq!(unit_hash(""), f64::from(0x811c_9dc5u32) / 4_294_967_296.0);
        assert_eq!(unit_hash("a"), f64::from(0xe40c_292cu32) / 4_294_967_296.0);
    }
}
