use glib::DateTime;
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub fn now() -> i64 {
    crate::core::time::unix_duration().as_secs() as i64
}
pub fn timestamp(value: &Value) -> Option<i64> {
    value
        .as_str()
        .and_then(|s| DateTime::from_iso8601(s, None).ok())
        .map(|d| d.to_unix())
        .or_else(|| {
            value
                .as_i64()
                .filter(|n| *n > 0)
                .map(|n| if n > 100_000_000_000 { n / 1000 } else { n })
        })
}
pub fn safe(value: &str, max: usize) -> String {
    value
        .chars()
        .filter(|c| !c.is_control())
        .take(max)
        .collect()
}
pub fn date(value: Option<i64>) -> String {
    value
        .and_then(|n| crate::core::time::format_local(n, "%m/%d %H:%M"))
        .unwrap_or_else(|| "未提供".into())
}
pub fn remaining(value: Option<i64>) -> String {
    let Some(time) = value else {
        return "时间未知".into();
    };
    let seconds = (time - now()).max(0);
    if seconds == 0 {
        return "已到期／等待更新".into();
    }
    if seconds >= 86400 {
        format!("{}天{}小时", seconds / 86400, seconds % 86400 / 3600)
    } else if seconds >= 3600 {
        format!("{}小时{}分", seconds / 3600, seconds % 3600 / 60)
    } else {
        format!("{}分", (seconds / 60).max(1))
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Window {
    pub label: String,
    pub seconds: i64,
    pub remaining: f64,
    pub reset_at: Option<i64>,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ResetCredit {
    pub id: String,
    pub granted_at: Option<i64>,
    pub expires_at: Option<i64>,
}
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Record {
    pub windows: Vec<Window>,
    pub plan: String,
    pub fetched_at: i64,
    pub retry_at: i64,
    pub error: Option<String>,
    pub subscription_until: Option<i64>,
    pub reset_count: Option<u64>,
    pub reset_expiries: Vec<i64>,
    pub reset_credits: Vec<ResetCredit>,
    pub refresh_required: bool,
    pub details_at: i64,
    pub details_retry_at: i64,
    pub details_error: bool,
    pub identity: String,
    pub error_kind: ErrorKind,
    pub failures: u32,
    pub credential_revision: u64,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ErrorKind {
    #[default]
    None,
    Network,
    Server,
    RateLimit,
    Authentication,
    InvalidResponse,
    Local,
}
impl Record {
    pub fn sorted_credits(&self) -> Vec<&ResetCredit> {
        let mut credits: Vec<_> = self.reset_credits.iter().collect();
        credits.sort_by_key(|c| {
            (
                c.expires_at.unwrap_or(i64::MAX),
                c.granted_at.unwrap_or(i64::MAX),
                &c.id,
            )
        });
        credits
    }
    pub fn can_use_reset(&self, threshold: f64) -> bool {
        self.weekly().is_some_and(|w| {
            w.remaining.is_finite() && w.remaining >= 0.0 && w.remaining < threshold
        })
    }
    pub fn weekly(&self) -> Option<&Window> {
        self.windows
            .iter()
            .find(|w| w.seconds == 604800 && w.label == "Codex")
    }
    pub fn ttl(&self) -> i64 {
        let used = self
            .windows
            .iter()
            .filter(|w| w.label == "Codex")
            .map(|w| 100.0 - w.remaining)
            .fold(0.0, f64::max);
        if used >= 99.0 {
            5
        } else if used >= 90.0 {
            15
        } else if used >= 75.0 {
            30
        } else {
            60
        }
    }
    pub fn due(&self) -> i64 {
        if self.refresh_required {
            return self.retry_at;
        }
        let mut due = self.fetched_at + self.ttl();
        if let Some(exhausted) = self
            .windows
            .iter()
            .filter(|w| w.label == "Codex" && w.remaining <= 0.0)
            .map(|w| {
                w.reset_at
                    .filter(|t| *t > now())
                    .map(|t| t + 2)
                    .unwrap_or(self.fetched_at + 300)
            })
            .max()
        {
            return exhausted.max(self.retry_at);
        }
        if let Some(reset) = self
            .windows
            .iter()
            .filter_map(|w| w.reset_at)
            .filter(|r| *r > self.fetched_at)
            .min()
        {
            due = due.min(reset);
        }
        due.max(self.retry_at)
    }
    pub fn parse_usage(&mut self, value: &Value) -> Result<(), String> {
        let mut windows = Vec::new();
        let mut append = |limit: &Value, label: &str| {
            for slot in ["primary_window", "secondary_window"] {
                let window = &limit[slot];
                let Some(seconds) = window["limit_window_seconds"].as_i64().filter(|n| *n > 0)
                else {
                    continue;
                };
                let Some(used) = window["used_percent"]
                    .as_f64()
                    .filter(|n| n.is_finite() && (0.0..=100.0).contains(n))
                else {
                    continue;
                };
                let reset_at = timestamp(&window["reset_at"]).or_else(|| {
                    window["reset_after_seconds"]
                        .as_i64()
                        .filter(|n| *n >= 0)
                        .map(|n| now() + n)
                });
                windows.push(Window {
                    label: safe(label, 50),
                    seconds,
                    remaining: 100.0 - used,
                    reset_at,
                });
            }
        };
        append(&value["rate_limit"], "Codex");
        if let Some(extras) = value["additional_rate_limits"].as_array() {
            for item in extras {
                append(
                    &item["rate_limit"],
                    item["limit_name"].as_str().unwrap_or("额外额度"),
                );
            }
        }
        if windows.is_empty() {
            return Err("额度响应中没有可识别窗口".into());
        }
        self.windows = windows;
        self.plan = safe(value["plan_type"].as_str().unwrap_or(""), 40);
        self.reset_count = value["rate_limit_reset_credits"]["available_count"].as_u64();
        self.fetched_at = now();
        self.retry_at = 0;
        self.error = None;
        self.error_kind = ErrorKind::None;
        self.failures = 0;
        self.refresh_required = false;
        Ok(())
    }
    pub fn parse_details(&mut self, value: &Value) {
        let rows = value
            .get("credits")
            .or_else(|| value.get("reset_credits"))
            .and_then(Value::as_array);
        self.reset_credits = rows
            .into_iter()
            .flatten()
            .filter(|v| {
                v["status"]
                    .as_str()
                    .is_some_and(|s| s.eq_ignore_ascii_case("available"))
                    && v.get("resetType")
                        .or_else(|| v.get("reset_type"))
                        .and_then(Value::as_str)
                        .is_some_and(|s| matches!(s, "codexRateLimits" | "codex_rate_limits"))
            })
            .filter_map(|v| {
                let id = v["id"].as_str().filter(|s| {
                    !s.is_empty() && s.len() <= 512 && !s.chars().any(char::is_control)
                })?;
                let expires_at = timestamp(
                    v.get("expiresAt")
                        .or_else(|| v.get("expires_at"))
                        .unwrap_or(&Value::Null),
                );
                if expires_at.is_some_and(|t| t <= now()) {
                    return None;
                }
                Some(ResetCredit {
                    id: id.into(),
                    expires_at,
                    granted_at: timestamp(
                        v.get("grantedAt")
                            .or_else(|| v.get("granted_at"))
                            .unwrap_or(&Value::Null),
                    ),
                })
            })
            .collect();
        self.reset_expiries = rows
            .into_iter()
            .flatten()
            .filter(|v| {
                v["status"]
                    .as_str()
                    .is_some_and(|s| s.eq_ignore_ascii_case("available"))
            })
            .filter_map(|v| {
                timestamp(
                    v.get("expires_at")
                        .or_else(|| v.get("expiresAt"))
                        .unwrap_or(&Value::Null),
                )
            })
            .filter(|n| *n > now())
            .collect();
        self.reset_expiries.sort_unstable();
        if let Some(count) = value["available_count"].as_u64() {
            self.reset_count = Some(count);
        }
        self.details_at = now();
        self.details_retry_at = 0;
        self.details_error = false;
    }
    pub fn parse_rpc_limits(&mut self, value: &Value) -> Result<(), String> {
        let limit = value["rateLimitsByLimitId"]
            .get("codex")
            .unwrap_or(&value["rateLimits"]);
        if limit["limitId"].as_str().is_some_and(|s| s != "codex") {
            return Err("未提供 Codex 额度分组".into());
        }
        let window = |v: &Value| serde_json::json!({"limit_window_seconds":v["windowDurationMins"].as_i64().and_then(|n|n.checked_mul(60)),"used_percent":v["usedPercent"],"reset_at":v["resetsAt"]});
        let mut fresh = self.clone();
        fresh.parse_usage(&serde_json::json!({"rate_limit":{"primary_window":window(&limit["primary"]),"secondary_window":window(&limit["secondary"])},"plan_type":limit.get("planType").and_then(Value::as_str).unwrap_or(&self.plan),"rate_limit_reset_credits":{"available_count":value["rateLimitResetCredits"]["availableCount"]}}))?;
        let summary = &value["rateLimitResetCredits"];
        if let Some(credits) = summary["credits"].as_array().filter(|a| a.len() <= 1024) {
            fresh.parse_details(
                &serde_json::json!({"credits":credits,"available_count":summary["availableCount"]}),
            );
        } else {
            fresh.reset_credits.clear();
            fresh.reset_expiries.clear();
            fresh.details_error = true;
        }
        *self = fresh;
        Ok(())
    }
}
