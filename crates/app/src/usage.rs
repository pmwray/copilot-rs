//! Copilot's usage allowances, from the page's `UsageStatus` reply, and a rough
//! context-size estimate for a conversation.

use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

/// One metered resource: how much is allowed, how much is left, when it resets.
#[derive(Clone, Debug, PartialEq)]
pub struct Meter {
    /// Copilot's name, e.g. `CostQuota`.
    pub resource: String,
    pub label: String,
    pub total: i64,
    pub remaining: i64,
    pub has_access: bool,
    /// Unix seconds.
    pub reset_at: Option<i64>,
    pub reset_text: Option<String>,
}

impl Meter {
    /// Out, or nearly out (a fifth or less left).
    pub fn is_low(&self) -> bool {
        !self.has_access || self.remaining <= 0 || (self.total > 0 && self.remaining * 5 <= self.total)
    }

    pub fn summary(&self) -> String {
        format!("{} of {} left", self.remaining.max(0), self.total)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Usage {
    pub meters: Vec<Meter>,
    /// OneDrive storage: (used, total) bytes.
    pub storage: Option<(u64, u64)>,
    /// Unix seconds when this was read.
    pub read_at: i64,
}

/// Rough tokens for some text: about four characters each.
pub fn estimate_tokens(chars: usize) -> usize {
    chars.div_ceil(4)
}

/// "1.2k" style counts.
pub fn short_count(n: usize) -> String {
    match n {
        0..1000 => n.to_string(),
        1000..10_000 => format!("{:.1}k", n as f64 / 1000.0),
        10_000..1_000_000 => format!("{}k", n / 1000),
        _ => format!("{:.1}M", n as f64 / 1_000_000.0),
    }
}

fn label_for(resource: &str) -> &str {
    match resource {
        "CostQuota" => "Daily allowance",
        "TotalTurnUsage" => "Messages today",
        "FileReference" => "File uploads",
        "ReasoningModelTurnUsage" => "Think Deeper",
        "ImageGeneration" => "Image creation",
        "DeepResearch" => "Deep research",
        "VoiceRealTime" => "Voice",
        "VisionRealTime" => "Vision",
        "ModelUsage" => "Model use",
        other => other,
    }
}

/// Order meters with the ones people care about first.
fn rank(resource: &str) -> usize {
    [
        "CostQuota",
        "TotalTurnUsage",
        "FileReference",
        "ReasoningModelTurnUsage",
        "ImageGeneration",
        "DeepResearch",
        "VoiceRealTime",
        "VisionRealTime",
        "ModelUsage",
    ]
    .iter()
    .position(|r| *r == resource)
    .unwrap_or(100)
}

pub fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

impl Usage {
    /// Read a `UsageStatus` reply. `now` is Unix seconds, for the reset texts.
    pub fn parse(data: &Value, now: i64) -> Option<Self> {
        let info = data.get("meteringInformation")?;
        // .NET-style lists come wrapped as {"$type":…, "$values": [...]}.
        let list = info.get("$values").unwrap_or(info).as_array()?;
        let mut meters: Vec<Meter> = list
            .iter()
            .filter_map(|m| {
                let resource = m.get("meteredResource")?.as_str()?.to_string();
                let reset_at = m.get("resetAt").and_then(Value::as_str).and_then(parse_time);
                Some(Meter {
                    label: label_for(&resource).to_string(),
                    total: m.get("totalAllowance").and_then(Value::as_i64).unwrap_or(0),
                    remaining: m.get("remainingAllowance").and_then(Value::as_i64).unwrap_or(0),
                    has_access: m.get("hasAccess").and_then(Value::as_bool).unwrap_or(true),
                    reset_text: reset_at.map(|at| reset_text(at, now)),
                    reset_at,
                    resource,
                })
            })
            .collect();
        meters.sort_by_key(|m| rank(&m.resource));
        // Several unnamed "ModelUsage" meters: number them so they can be told apart.
        let models = meters.iter().filter(|m| m.resource == "ModelUsage").count();
        if models > 1 {
            for (i, meter) in meters.iter_mut().filter(|m| m.resource == "ModelUsage").enumerate() {
                meter.label = format!("Model use {}", i + 1);
            }
        }
        let storage = data.get("storageStatus").and_then(|s| {
            Some((s.get("usedBytes")?.as_u64()?, s.get("totalBytes")?.as_u64()?))
        });
        Some(Self { meters, storage, read_at: now })
    }

    pub fn meter(&self, resource: &str) -> Option<&Meter> {
        self.meters.iter().find(|m| m.resource == resource)
    }

    /// Recompute "resets in …" against the current time.
    pub fn refresh_texts(&mut self, now: i64) {
        for meter in &mut self.meters {
            meter.reset_text = meter.reset_at.map(|at| reset_text(at, now));
        }
    }

    /// For the API's `/v1/usage`.
    pub fn to_json(&self) -> Value {
        json!({
            "object": "usage",
            "read_at": self.read_at,
            "meters": self.meters.iter().map(|m| json!({
                "resource": m.resource,
                "label": m.label,
                "total": m.total,
                "remaining": m.remaining,
                "has_access": m.has_access,
                "reset_at": m.reset_at,
            })).collect::<Vec<_>>(),
            "storage": self.storage.map(|(used, total)| json!({ "used_bytes": used, "total_bytes": total })),
        })
    }
}

/// "resets in 7h 5m", "resets in 3 days", "resetting now".
pub fn reset_text(at: i64, now: i64) -> String {
    let left = at - now;
    if left <= 0 {
        return "resetting now".into();
    }
    let (days, hours, minutes) = (left / 86_400, (left % 86_400) / 3600, (left % 3600) / 60);
    match (days, hours) {
        (0, 0) => format!("resets in {}m", minutes.max(1)),
        (0, h) => format!("resets in {h}h {minutes}m"),
        (1, _) => format!("resets in 1 day {hours}h"),
        (d, _) => format!("resets in {d} days"),
    }
}

/// `2026-12-23T00:00:00+00:00` (or with `Z`, or fractions) to Unix seconds.
fn parse_time(text: &str) -> Option<i64> {
    let (date, rest) = text.split_once('T')?;
    let mut ymd = date.split('-').map(|p| p.parse::<i64>().ok());
    let (y, m, d) = (ymd.next()??, ymd.next()??, ymd.next()??);
    let time_end = rest.find(['+', '-', 'Z']).unwrap_or(rest.len());
    let (time, zone) = rest.split_at(time_end);
    let mut hms = time.split(':');
    let h: i64 = hms.next()?.parse().ok()?;
    let mi: i64 = hms.next()?.parse().ok()?;
    let s: f64 = hms.next().unwrap_or("0").parse().ok()?;
    let offset = match zone.chars().next() {
        Some(sign @ ('+' | '-')) => {
            let mut parts = zone[1..].split(':');
            let oh: i64 = parts.next()?.parse().ok()?;
            let om: i64 = parts.next().unwrap_or("0").parse().ok()?;
            let secs = oh * 3600 + om * 60;
            if sign == '+' { secs } else { -secs }
        }
        _ => 0,
    };
    Some(days_from_civil(y, m, d) * 86_400 + h * 3600 + mi * 60 + s as i64 - offset)
}

/// Days since 1970-01-01 (Howard Hinnant's algorithm).
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_usage_status() {
        let data: Value = serde_json::from_str(
            r#"{"meteringInformation":{"$type":"List","$values":[
                {"meterError":"None","hasAccess":true,"meteredResource":"ModelUsage","totalAllowance":100,"remainingAllowance":100,"resetAt":"2026-12-28T00:00:00+00:00"},
                {"meterError":"Limit","hasAccess":false,"meteredResource":"CostQuota","totalAllowance":50,"remainingAllowance":0,"resetAt":"2026-12-23T00:00:00+00:00"},
                {"meterError":"None","hasAccess":true,"meteredResource":"ModelUsage","totalAllowance":5,"remainingAllowance":5,"resetAt":"2026-12-22T16:00:00+00:00"},
                {"meterError":"Limit","hasAccess":false,"meteredResource":"FileReference","totalAllowance":0,"remainingAllowance":0,"resetAt":"2026-12-23T00:00:00+00:00"}]},
              "storageStatus":{"usedBytes":105008737,"totalBytes":5368709120}}"#,
        )
        .unwrap();
        let now = parse_time("2026-12-22T15:30:00Z").unwrap();
        let usage = Usage::parse(&data, now).unwrap();
        let labels: Vec<_> = usage.meters.iter().map(|m| m.label.as_str()).collect();
        assert_eq!(labels, ["Daily allowance", "File uploads", "Model use 1", "Model use 2"]);
        let quota = usage.meter("CostQuota").unwrap();
        assert!(quota.is_low());
        assert_eq!(quota.summary(), "0 of 50 left");
        assert_eq!(quota.reset_text.as_deref(), Some("resets in 8h 30m"));
        assert_eq!(usage.meters[3].reset_text.as_deref(), Some("resets in 30m"));
        assert_eq!(usage.meters[2].reset_text.as_deref(), Some("resets in 5 days"));
        assert_eq!(usage.storage, Some((105008737, 5368709120)));
        assert!(!usage.meter("ModelUsage").unwrap().is_low());
    }

    #[test]
    fn times_and_counts() {
        assert_eq!(parse_time("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_time("2026-12-23T01:00:00+01:00"), parse_time("2026-12-23T00:00:00Z"));
        assert_eq!(parse_time("2000-03-01T00:00:00.123Z"), Some(951_868_800));
        assert_eq!(short_count(950), "950");
        assert_eq!(short_count(1234), "1.2k");
        assert_eq!(short_count(45_678), "45k");
        assert_eq!(estimate_tokens(10), 3);
    }
}
