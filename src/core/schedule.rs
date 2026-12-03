use glib::{DateTime, TimeType, TimeZone};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScheduleState {
    /// Stable cache key for the most recent eligible execution slot.
    pub period: Option<String>,
    /// Seconds until the next slot; suitable as the scheduler delay.
    pub next_delay_seconds: u64,
}

/// Evaluate a configuration-driven wall-clock schedule.
///
/// Supported forms:
/// - `daily@08:05,12:05,16:05,20:05`
///
/// A card runs at most once per period when paired with the disk cache. Starting
/// the application after a slot still runs the latest missed slot, which avoids
/// requiring the application to be open at the exact minute.
pub fn evaluate(spec: &str) -> Result<ScheduleState, String> {
    let times = parse_times(spec)?;
    let now = super::time::local_now();
    let timezone = TimeZone::local();
    let mut latest = None;
    let mut next = None;
    for &(hour, minute) in &times {
        let candidate = local_slot(&timezone, &now, hour, minute)?;
        if candidate <= now {
            latest = Some(candidate);
        } else if next.is_none() {
            next = Some(candidate);
        }
    }
    let next = match next {
        Some(next) => next,
        None => {
            let tomorrow = now
                .add_days(1)
                .map_err(|_| "无法计算下一计划时间".to_owned())?;
            local_slot(&timezone, &tomorrow, times[0].0, times[0].1)?
        }
    };
    Ok(ScheduleState {
        period: latest.and_then(|slot| {
            slot.format("%Y-%m-%dT%H:%M")
                .ok()
                .map(|value| value.to_string())
        }),
        next_delay_seconds: (next.to_unix() - now.to_unix()).max(1) as u64,
    })
}
fn local_slot(
    timezone: &TimeZone,
    date: &DateTime,
    hour: i32,
    minute: i32,
) -> Result<DateTime, String> {
    let wall = DateTime::new(
        &TimeZone::utc(),
        date.year(),
        date.month(),
        date.day_of_month(),
        hour,
        minute,
        0.0,
    )
    .map_err(|_| "无效的计划日期".to_owned())?
    .to_unix();
    // Reject a daylight-saving gap or fold, matching the previous single()
    // semantics rather than silently running at a different wall-clock slot.
    let standard = timezone.find_interval(TimeType::Standard, wall);
    let daylight = timezone.find_interval(TimeType::Daylight, wall);
    if standard < 0 || daylight < 0 || standard != daylight {
        return Err(format!("计划时间在当前时区不唯一: {hour:02}:{minute:02}"));
    }
    DateTime::new(
        timezone,
        date.year(),
        date.month(),
        date.day_of_month(),
        hour,
        minute,
        0.0,
    )
    .map_err(|_| "无法计算计划时间".to_owned())
}
fn parse_times(spec: &str) -> Result<Vec<(i32, i32)>, String> {
    let values = spec
        .strip_prefix("daily@")
        .ok_or_else(|| format!("不支持的计划格式: {spec}"))?;
    let mut times = values
        .split(',')
        .map(|value| {
            let (hour, minute) = value
                .trim()
                .split_once(':')
                .ok_or_else(|| format!("无效计划时间: {value}"))?;
            let parse = |text: &str, max: i32| {
                text.parse::<i32>().ok().filter(|n| {
                    !text.is_empty()
                        && text.len() <= 2
                        && text.bytes().all(|b| b.is_ascii_digit())
                        && (0..=max).contains(n)
                })
            };
            parse(hour, 23)
                .zip(parse(minute, 59))
                .ok_or_else(|| format!("无效计划时间: {value}"))
        })
        .collect::<Result<Vec<_>, _>>()?;
    if times.is_empty() {
        return Err("计划至少需要一个时间点".into());
    }
    times.sort_unstable();
    times.dedup();
    Ok(times)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn daylight_saving_gaps_and_folds_are_not_silently_rescheduled() {
        #[allow(deprecated)]
        let tz = TimeZone::new(Some("America/New_York"));
        let gap = DateTime::new(&tz, 2024, 3, 10, 12, 0, 0.0).unwrap();
        let fold = DateTime::new(&tz, 2024, 11, 3, 12, 0, 0.0).unwrap();
        assert!(local_slot(&tz, &gap, 2, 30).is_err());
        assert!(local_slot(&tz, &fold, 1, 30).is_err());
        assert!(local_slot(&tz, &fold, 8, 0).is_ok());
    }
    #[test]
    fn parses_current_daily_schedules() {
        assert_eq!(parse_times("daily@20:00,08:00,20:00").unwrap().len(), 2);
        assert!(parse_times("weekly@08:00").is_err());
        assert!(parse_times("daily@25:00").is_err());
    }
}
