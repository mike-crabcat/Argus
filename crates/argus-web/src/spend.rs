//! The Spend panel's data: what `GET /api/agent/spend` returns, and the
//! plain helpers the panel uses (names, money, tokens, the chart's scale),
//! kept here so they are tested natively (the panel itself is in
//! `web::spend`).

use serde::Deserialize;

/// `GET /api/agent/spend`.
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
pub struct Spend {
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub timezone: String,
    pub today: DayTotal,
    pub month: Month,
    #[serde(default)]
    pub daily_budget_usd: f64,
    pub days: Vec<DayTotal>,
    pub selected: Selected,
    #[serde(default)]
    pub estimated_share: f64,
    #[serde(default)]
    pub openrouter: Option<KeyUsage>,
}

#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
pub struct DayTotal {
    pub day: String,
    pub cost_usd: f64,
    pub calls: i64,
    #[serde(default)]
    pub input_tokens: i64,
    #[serde(default)]
    pub output_tokens: i64,
}

#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
pub struct Month {
    pub start_day: String,
    pub spent_usd: f64,
    pub cap_usd: f64,
    pub projected_usd: f64,
    #[serde(default)]
    pub days_in_month: Option<u32>,
    #[serde(default)]
    pub warn_percent: f64,
}

#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
pub struct Selected {
    pub day: String,
    pub cost_usd: f64,
    pub calls: i64,
    #[serde(default)]
    pub input_tokens: i64,
    #[serde(default)]
    pub output_tokens: i64,
    pub by_feature: Vec<Share>,
    pub by_camera: Vec<Share>,
    pub top_calls: Vec<Call>,
}

#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
pub struct Share {
    pub name: Option<String>,
    pub cost_usd: f64,
    pub calls: i64,
}

#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
pub struct Call {
    pub run_id: i64,
    pub time: String,
    pub feature: String,
    pub camera: Option<String>,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cost_usd: f64,
    pub cost_source: String,
}

#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
pub struct KeyUsage {
    pub usage_daily_usd: f64,
    pub usage_monthly_usd: f64,
    pub checked_ms: i64,
}

/// A feature (run kind) as people say it.
pub fn feature_name(kind: &str) -> String {
    match kind {
        "event-summary" => "Event summaries".into(),
        "alert-check" => "Alert checks".into(),
        "alert-describe" => "Alert descriptions".into(),
        "alert-compile" => "Alert rules".into(),
        "daily-brief" => "Daily brief".into(),
        "event-search" => "Search".into(),
        "plan-import" => "Plan import".into(),
        "plan-ask" => "Plan questions".into(),
        other => other.into(),
    }
}

/// One call's feature, singular: "Event summary · back_yard".
pub fn call_name(feature: &str, camera: Option<&str>) -> String {
    let f = match feature {
        "event-summary" => "Event summary".to_string(),
        "alert-check" => "Alert check".into(),
        "alert-describe" => "Alert description".into(),
        "alert-compile" => "Alert rule".into(),
        "event-search" => "Search".into(),
        "plan-ask" => "Plan question".into(),
        other => feature_name(other),
    };
    match camera {
        Some(c) => format!("{f} · {c}"),
        None => f,
    }
}

/// Dollars for a total: "$0.21", "$12.40".
pub fn money(usd: f64) -> String {
    format!("${usd:.2}")
}

/// Dollars for a small amount, with enough digits to tell rows apart:
/// "$0.168", "$0.0012", "$1.25".
pub fn money_fine(usd: f64) -> String {
    if usd >= 1.0 {
        format!("${usd:.2}")
    } else if usd >= 0.01 || usd == 0.0 {
        format!("${usd:.3}")
    } else {
        // Four places, but no trailing zero past the third: "$0.004".
        let t = format!("{usd:.4}");
        let t = if t.ends_with('0') {
            &t[..t.len() - 1]
        } else {
            &t
        };
        format!("${t}")
    }
}

/// "830", "21k", "0.83M".
pub fn tokens(n: i64) -> String {
    let n = n.max(0) as f64;
    if n >= 1e5 {
        format!("{:.2}M", n / 1e6)
    } else if n >= 1e4 {
        format!("{:.0}k", n / 1e3)
    } else if n >= 1e3 {
        format!("{:.1}k", n / 1e3)
    } else {
        format!("{n:.0}")
    }
}

/// "1 call", "148 calls".
pub fn calls(n: i64) -> String {
    format!("{n} call{}", if n == 1 { "" } else { "s" })
}

const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];
const MONTHS_LONG: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];
const WEEKDAYS: [&str; 7] = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];

fn ymd(day: &str) -> Option<(i32, u32, u32)> {
    let mut it = day.split('-');
    let y = it.next()?.parse().ok()?;
    let m = it.next()?.parse().ok()?;
    let d = it.next()?.parse().ok()?;
    ((1..=12).contains(&m) && (1..=31).contains(&d)).then_some((y, m, d))
}

/// Day of the week, 0 = Monday (Sakamoto's method).
fn weekday(y: i32, m: u32, d: u32) -> usize {
    const T: [i32; 12] = [0, 3, 2, 5, 0, 3, 5, 1, 4, 6, 2, 4];
    let y = if m < 3 { y - 1 } else { y };
    let w = (y + y / 4 - y / 100 + y / 400 + T[m as usize - 1] + d as i32).rem_euclid(7);
    // w: 0 = Sunday.
    ((w + 6) % 7) as usize
}

/// "3 Dec".
pub fn short_day(day: &str) -> String {
    match ymd(day) {
        Some((_, m, d)) => format!("{d} {}", MONTHS[m as usize - 1]),
        None => day.into(),
    }
}

/// "Thu 3 Dec".
pub fn weekday_day(day: &str) -> String {
    match ymd(day) {
        Some((y, m, d)) => format!(
            "{} {d} {}",
            WEEKDAYS[weekday(y, m, d)],
            MONTHS[m as usize - 1]
        ),
        None => day.into(),
    }
}

/// "December".
pub fn month_name(day: &str) -> String {
    ymd(day)
        .map(|(_, m, _)| MONTHS_LONG[m as usize - 1].to_string())
        .unwrap_or_default()
}

/// Whether `day` is the first of its month.
pub fn is_first(day: &str) -> bool {
    ymd(day).is_some_and(|(_, _, d)| d == 1)
}

/// The chart's top value and its grid step: a round number above the
/// highest bar and the budget line, split into four.
pub fn chart_scale(max_day: f64, budget: f64) -> (f64, f64) {
    let top = max_day.max(budget * 1.25).max(0.01);
    // Steps of 1, 2, 2.5 or 5 times a power of ten, four to the top.
    let raw = top / 4.0;
    let mag = 10f64.powf(raw.log10().floor());
    let step = [1.0, 2.0, 2.5, 5.0, 10.0]
        .iter()
        .map(|m| m * mag)
        .find(|s| *s >= raw - 1e-12)
        .unwrap_or(10.0 * mag);
    (step * 4.0, step)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_and_numbers() {
        assert_eq!(feature_name("event-summary"), "Event summaries");
        assert_eq!(feature_name("something-new"), "something-new");
        assert_eq!(
            call_name("event-summary", Some("back_yard")),
            "Event summary · back_yard"
        );
        assert_eq!(call_name("plan-import", None), "Plan import");
        assert_eq!(money(0.214), "$0.21");
        assert_eq!(money_fine(0.168), "$0.168");
        assert_eq!(money_fine(0.0012), "$0.0012");
        assert_eq!(money_fine(0.004), "$0.004");
        assert_eq!(money_fine(0.0), "$0.000");
        assert_eq!(money_fine(2.5), "$2.50");
        assert_eq!(tokens(830_000), "0.83M");
        assert_eq!(tokens(21_400), "21k");
        assert_eq!(tokens(5_600), "5.6k");
        assert_eq!(tokens(140), "140");
        assert_eq!(calls(1), "1 call");
        assert_eq!(calls(148), "148 calls");
    }

    #[test]
    fn dates() {
        assert_eq!(short_day("2026-12-03"), "3 Dec");
        assert_eq!(weekday_day("2026-12-03"), "Thu 3 Dec");
        assert_eq!(weekday_day("2026-12-13"), "Sun 13 Dec");
        assert_eq!(weekday_day("2028-02-29"), "Tue 29 Feb");
        assert_eq!(month_name("2026-12-13"), "December");
        assert!(is_first("2026-12-01") && !is_first("2026-12-11"));
        assert_eq!(short_day("nonsense"), "nonsense");
    }

    #[test]
    fn chart_scales_are_round() {
        assert_eq!(chart_scale(0.31, 0.5), (0.8, 0.2));
        assert_eq!(chart_scale(0.9, 0.5), (1.0, 0.25));
        assert_eq!(chart_scale(0.67, 0.5), (0.8, 0.2));
        assert_eq!(chart_scale(0.0, 0.0), (0.01, 0.0025));
        let (top, step) = chart_scale(3.2, 0.5);
        assert!((top - 4.0).abs() < 1e-9 && (step - 1.0).abs() < 1e-9);
    }

    #[test]
    fn parses_the_api() {
        let s: Spend = serde_json::from_str(
            r#"{"model":"m","timezone":"Australia/Perth",
                "today":{"day":"2026-12-13","cost_usd":0.21,"calls":148,"input_tokens":1,"output_tokens":2},
                "month":{"start_day":"2026-12-01","spent_usd":2.64,"cap_usd":15,"projected_usd":6.3,"days_in_month":31,"warn_percent":80},
                "daily_budget_usd":0.5,
                "days":[{"day":"2026-12-13","cost_usd":0.21,"calls":148,"input_tokens":1,"output_tokens":2}],
                "selected":{"day":"2026-12-13","cost_usd":0.21,"calls":148,"input_tokens":1,"output_tokens":2,
                  "by_feature":[{"name":"event-summary","cost_usd":0.17,"calls":131}],
                  "by_camera":[{"name":null,"cost_usd":0.01,"calls":1}],
                  "top_calls":[{"run_id":4,"at_ms":1,"time":"14:52","feature":"plan-import","camera":null,
                                "input_tokens":58000,"output_tokens":3100,"cost_usd":0.081,"cost_source":"reported"}]},
                "estimated_share":0.0,"openrouter":null}"#,
        )
        .unwrap();
        assert_eq!(s.month.cap_usd, 15.0);
        assert_eq!(s.selected.by_camera[0].name, None);
        assert_eq!(s.selected.top_calls[0].time, "14:52");
    }
}
