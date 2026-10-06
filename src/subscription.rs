use serde::Serialize;

/// A provider-reported subscription quota window, not API-key billing usage.
#[derive(Clone, Debug, Serialize)]
pub struct QuotaWindow {
    pub name: String,
    pub used_percent: f64,
    pub resets_at: Option<i64>,
    pub window_minutes: Option<u64>,
}

#[derive(Clone, Debug, Serialize)]
pub struct SubscriptionUsage {
    pub plan: Option<String>,
    pub windows: Vec<QuotaWindow>,
    pub source: String,
    /// Explains a missing quota without inventing a zero balance.
    pub note: Option<String>,
}

pub fn valid_percent(value: f64) -> bool {
    value.is_finite() && (0.0..=100.0).contains(&value)
}
