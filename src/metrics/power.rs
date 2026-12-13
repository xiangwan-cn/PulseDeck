use std::collections::VecDeque;

use crate::model::card_model::CardValue;
use crate::model::metric_result::{MetricResult, MetricState};
use crate::sources::battery::{BatterySnapshot, BatteryStatus, ExternalPower};

use super::traits::MetricContext;

const DEFAULT_WINDOW_SECS: f64 = 30.0;
const SUSPEND_GAP_SECS: f64 = 120.0;
const MAX_WINDOW_SIZE: usize = 60;

#[derive(Debug, Clone)]
struct PowerSample {
    elapsed_secs: f64,
    power_w: f64,
}

pub struct PowerMetric {
    samples: VecDeque<PowerSample>,
    window_secs: f64,
    anchor: std::time::Instant,
    last_anchor_secs: f64,
    prev_status: Option<BatteryStatus>,
}

impl PowerMetric {
    pub fn new(window_secs: Option<f64>) -> Self {
        Self {
            samples: VecDeque::with_capacity(MAX_WINDOW_SIZE),
            window_secs: window_secs.unwrap_or(DEFAULT_WINDOW_SECS),
            anchor: std::time::Instant::now(),
            last_anchor_secs: 0.0,
            prev_status: None,
        }
    }

    pub fn collect(&mut self, ctx: &MetricContext) -> MetricResult {
        let snapshot = match ctx.battery.lock().unwrap().snapshot() {
            Ok(s) => s,
            Err(e) => {
                return MetricResult::error(format!("读取电池状态失败: {}", e));
            }
        };

        let now_secs = self.anchor.elapsed().as_secs_f64();
        // Firmware can briefly report Charging at zero current while on AC.
        // Keep that sample out of the battery charging average.
        let status = match (snapshot.status, snapshot.power_now) {
            (BatteryStatus::Charging, Some(0.0)) => BatteryStatus::NotCharging,
            (status, _) => status,
        };

        if self.prev_status != Some(status) || now_secs - self.last_anchor_secs > SUSPEND_GAP_SECS {
            self.samples.clear();
        }
        self.prev_status = Some(status);
        self.last_anchor_secs = now_secs;

        let is_discharging = match status {
            BatteryStatus::Charging => false,
            BatteryStatus::Discharging => true,
            BatteryStatus::Full | BatteryStatus::NotCharging | BatteryStatus::Unknown => {
                let external = ctx.battery.lock().unwrap().external_power(&ctx.hwmon_root);
                return idle_power_result(status, external);
            }
        };

        let Some(power) = snapshot.power_now else {
            self.samples.clear();
            return MetricResult::unavailable("电池功率数据不可用");
        };

        if !power.is_finite() || power.abs() > 500.0 {
            return existing_average_result(&self.samples, status);
        }

        self.samples.push_back(PowerSample {
            elapsed_secs: now_secs,
            power_w: power.abs(),
        });

        while self.samples.len() > MAX_WINDOW_SIZE {
            self.samples.pop_front();
        }

        let cutoff = now_secs - self.window_secs;
        while self.samples.len() > 1 {
            if self
                .samples
                .front()
                .map(|s| s.elapsed_secs)
                .unwrap_or(now_secs)
                < cutoff
            {
                self.samples.pop_front();
            } else {
                break;
            }
        }

        if self.samples.len() < 2 {
            return MetricResult {
                value: CardValue::Number {
                    value: power.abs(),
                    unit: Some("W".to_string()),
                    decimals: 1,
                },
                subtitle: Some(
                    if is_discharging {
                        "放电中 (采样中)"
                    } else {
                        "充电中 (采样中)"
                    }
                    .to_string(),
                ),
                tooltip: Some(format!("瞬时功耗: {:.1} W", power.abs())),
                state: MetricState::Loading,
                cached: false,
                metadata: None,
            };
        }

        let avg_power = trapezoidal_average(&self.samples);

        if is_discharging {
            let remaining = estimate_remaining(&snapshot, avg_power);
            MetricResult {
                value: CardValue::Number {
                    value: avg_power,
                    unit: Some("W".to_string()),
                    decimals: 1,
                },
                subtitle: Some(format!("放电 · 预计剩余 {remaining}")),
                tooltip: Some(format!(
                    "平均放电功耗: {:.1} W · 剩余: {}",
                    avg_power, remaining
                )),
                state: MetricState::Normal,
                cached: false,
                metadata: None,
            }
        } else {
            let to_full = estimate_time_to_full(&snapshot, avg_power);
            let subtitle = if !to_full.is_empty() {
                format!("充电 · 预计充满 {to_full}")
            } else {
                "充电中".into()
            };
            MetricResult {
                value: CardValue::Number {
                    value: avg_power,
                    unit: Some("W".to_string()),
                    decimals: 1,
                },
                subtitle: Some(subtitle),
                tooltip: Some(format!("平均充电功耗: {:.1} W", avg_power)),
                state: MetricState::Normal,
                cached: false,
                metadata: None,
            }
        }
    }
}

fn idle_power_result(status: BatteryStatus, external: Option<ExternalPower>) -> MetricResult {
    let (value, subtitle, detail) = match external {
        Some(ExternalPower::Input(watts)) => {
            (watts, "外接供电 · 输入功率", "电源接口测得的输入功率")
        }
        Some(ExternalPower::Apu(watts)) => (
            watts,
            "外接供电 · APU 功耗",
            "CPU、核显等芯片功耗，不含屏幕等整机其他负载",
        ),
        Some(ExternalPower::Unmetered) | None => {
            let source = if external.is_some() {
                "外接供电 · "
            } else {
                ""
            };
            return MetricResult {
                subtitle: Some(format!("{source}{}", status.as_str())),
                ..MetricResult::unavailable("未检测到可用的功率读数")
            };
        }
    };
    MetricResult {
        value: CardValue::Number {
            value,
            unit: Some("W".into()),
            decimals: 1,
        },
        subtitle: Some(subtitle.into()),
        tooltip: Some(format!("电池{} · {detail}", status.as_str())),
        state: MetricState::Normal,
        cached: false,
        metadata: None,
    }
}

fn existing_average_result(samples: &VecDeque<PowerSample>, status: BatteryStatus) -> MetricResult {
    if samples.len() >= 2 {
        let avg = trapezoidal_average(samples);
        MetricResult {
            value: CardValue::Number {
                value: avg,
                unit: Some("W".to_string()),
                decimals: 1,
            },
            subtitle: Some(status.as_str().to_string()),
            tooltip: Some(format!("{} (缓存)", status.as_str())),
            state: MetricState::Stale,
            cached: true,
            metadata: None,
        }
    } else {
        MetricResult {
            value: CardValue::Text(status.as_str().to_string()),
            subtitle: None,
            tooltip: Some("无功率数据".into()),
            state: MetricState::Unavailable,
            cached: false,
            metadata: None,
        }
    }
}

fn trapezoidal_average(samples: &VecDeque<PowerSample>) -> f64 {
    if samples.len() < 2 {
        return samples.front().map(|s| s.power_w).unwrap_or(0.0);
    }

    let first = samples.front().unwrap();
    let last = samples.back().unwrap();
    let total_duration = last.elapsed_secs - first.elapsed_secs;

    if total_duration <= 0.0 {
        let sum: f64 = samples.iter().map(|s| s.power_w).sum();
        return sum / samples.len() as f64;
    }

    let mut integral = 0.0;
    let iter: Vec<&PowerSample> = samples.iter().collect();
    for w in iter.windows(2) {
        let dt = w[1].elapsed_secs - w[0].elapsed_secs;
        let avg = (w[0].power_w + w[1].power_w) / 2.0;
        integral += avg * dt;
    }

    integral / total_duration
}

fn estimate_remaining(snapshot: &BatterySnapshot, avg_power: f64) -> String {
    if let Some(secs) = snapshot.time_to_empty_now {
        if secs > 0.0 && secs < 172800.0 {
            return format_duration(secs as u64);
        }
    }

    if avg_power > 0.01 && snapshot.energy_now > 0.0 {
        let hours = snapshot.energy_now / avg_power;
        if hours > 0.0 && hours < 48.0 {
            return format_duration((hours * 3600.0) as u64);
        }
    }

    // Charge-only batteries expose Ah and V instead of Wh.
    // Present this as an approximation: terminal voltage varies during discharge.
    if avg_power.is_finite() && avg_power > 0.01 {
        if let (Some(charge), Some(voltage)) = (snapshot.charge_now, snapshot.voltage_now) {
            let remaining_hours = charge * voltage / avg_power;
            if charge.is_finite()
                && voltage.is_finite()
                && charge > 0.0
                && voltage > 0.0
                && remaining_hours > 0.0
                && remaining_hours < 48.0
            {
                return format!("约{}", format_duration((remaining_hours * 3600.0) as u64));
            }
        }
    }

    "不可用".to_string()
}

fn format_duration(seconds: u64) -> String {
    let h = seconds / 3600;
    let m = (seconds % 3600) / 60;
    if h > 0 {
        format!("{}h {}m", h, m)
    } else if m > 0 {
        format!("{}m", m)
    } else {
        format!("{}s", seconds)
    }
}

fn estimate_time_to_full(snapshot: &BatterySnapshot, avg_power: f64) -> String {
    if avg_power < 0.01 {
        return String::new();
    }

    if snapshot.capacity >= 99.0 {
        return "即将充满".to_string();
    }

    let remaining_pct = (100.0 - snapshot.capacity).clamp(0.0, 100.0);

    if let Some(charge_full) = snapshot.charge_full {
        if let Some(charge_now) = snapshot.charge_now {
            let remaining_ah = (charge_full - charge_now).max(0.0);
            if let Some(voltage) = snapshot.voltage_now {
                let remaining_wh = remaining_ah * voltage;
                let hours = remaining_wh / avg_power;
                if hours > 0.0 && hours < 48.0 {
                    return format!("充满约{}", format_duration((hours * 3600.0) as u64));
                }
            }
        }
    }

    if let Some(energy_full) = snapshot.energy_full {
        let energy_now = snapshot.energy_now;
        let remaining_wh = (energy_full - energy_now).max(0.0);
        let hours = remaining_wh / avg_power;
        if hours > 0.0 && hours < 48.0 {
            return format!("充满约{}", format_duration((hours * 3600.0) as u64));
        }
    }

    if remaining_pct > 0.0 {
        let total_wh = snapshot.energy_now / (snapshot.capacity / 100.0).max(0.01);
        let remaining_wh = total_wh * (remaining_pct / 100.0);
        let hours = remaining_wh / avg_power;
        if hours > 0.0 && hours < 48.0 {
            return format!("充满约{}", format_duration((hours * 3600.0) as u64));
        }
    }

    String::new()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn external_power_uses_measured_input_then_apu_only_while_online() {
        let root = std::env::temp_dir().join(format!("pulsedeck-power-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let supplies = root.join("power_supply");
        let bat = supplies.join("BAT0");
        let ac = supplies.join("AC");
        let gpu = root.join("hwmon/hwmon5");
        for dir in [&bat, &ac, &gpu] {
            fs::create_dir_all(dir).unwrap();
        }
        fs::write(bat.join("type"), "Battery").unwrap();
        fs::write(ac.join("type"), "USB_PD").unwrap();
        fs::write(ac.join("online"), "1").unwrap();
        fs::write(ac.join("power_max"), "65000000").unwrap();
        fs::write(gpu.join("name"), "amdgpu\n").unwrap();
        fs::write(gpu.join("power1_input"), "10250000").unwrap();
        let ctx = MetricContext::new(
            Default::default(),
            reqwest::Client::new(),
            supplies,
            root.join("proc"),
            root.join("thermal"),
        );
        let mut metric = PowerMetric::new(None);
        let mut collect = |status: &str| {
            fs::write(bat.join("status"), status).unwrap();
            ctx.battery.lock().unwrap().invalidate();
            metric.collect(&ctx)
        };
        let watts = |result: &MetricResult| match &result.value {
            CardValue::Number { value, unit, .. } if unit.as_deref() == Some("W") => *value,
            other => panic!("expected watts, got {other:?}"),
        };

        // Neither a discrete GPU nor an adapter's rated power is an input reading.
        assert_eq!(collect("Not charging").state, MetricState::Unavailable);
        fs::write(gpu.join("in1_label"), "vddnb\n").unwrap();
        assert_eq!(watts(&collect("Full")), 10.25);
        fs::write(gpu.join("power1_average"), "9375000").unwrap();
        fs::write(bat.join("power_now"), "0").unwrap();
        let apu = collect("Not charging");
        assert_eq!(watts(&apu), 9.375);
        assert!(apu.subtitle.unwrap().contains("APU"));

        fs::write(ac.join("voltage_now"), "20000000").unwrap();
        fs::write(ac.join("current_now"), "1250000").unwrap();
        assert_eq!(watts(&collect("Full")), 25.0);
        fs::write(ac.join("power_now"), "23100000").unwrap();
        let input = collect("Not charging");
        assert_eq!(watts(&input), 23.1);
        assert!(input.subtitle.unwrap().contains("输入功率"));

        fs::write(bat.join("power_now"), "8100000").unwrap();
        assert_eq!(watts(&collect("Charging")), 8.1);
        fs::write(bat.join("power_now"), "0").unwrap();
        assert_eq!(watts(&collect("Charging")), 23.1);
        fs::write(bat.join("power_now"), "7200000").unwrap();
        assert_eq!(watts(&collect("Charging")), 7.2);
        fs::write(ac.join("online"), "0").unwrap();
        assert_eq!(collect("Not charging").state, MetricState::Unavailable);
        fs::write(bat.join("power_now"), "-15500000").unwrap();
        assert_eq!(watts(&collect("Discharging")), 15.5);
        assert_eq!(collect("Discharging").state, MetricState::Normal);
        fs::write(ac.join("online"), "1").unwrap();
        assert_eq!(watts(&collect("Full")), 23.1);
        fs::write(ac.join("online"), "0").unwrap();
        fs::write(bat.join("power_now"), "-11900000").unwrap();
        let discharge = collect("Discharging");
        assert_eq!(discharge.state, MetricState::Loading);
        assert_eq!(watts(&discharge), 11.9);
        fs::remove_dir_all(root).unwrap();
    }
}
