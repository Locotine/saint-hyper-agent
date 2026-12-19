use crate::rpc_ws::RpcError;
use jiff::{tz::TimeZone, Timestamp};
use saint_sqlite::SqliteStore;
use serde_json::Value;
use sha2::{Digest, Sha256};

fn invalid() -> RpcError {
    RpcError::with_code("Invalid automation schedule.", "INVALID_INPUT")
}

fn field(raw: &str, min: i8, max: i8) -> Result<Vec<i8>, RpcError> {
    let parse = |val: &str| -> Result<i8, RpcError> {
        if max == 7 {
            if let Some(day) = ["sun", "mon", "tue", "wed", "thu", "fri", "sat"]
                .iter()
                .position(|d| d.eq_ignore_ascii_case(val))
            {
                return Ok(day as i8);
            }
        }
        val.parse().map_err(|_| invalid())
    };
    let mut out = Vec::new();
    for part in raw.split(',') {
        let (span, step) = match part.split_once('/') {
            Some((range, n)) => (
                range,
                n.parse::<usize>()
                    .ok()
                    .filter(|v| *v > 0)
                    .ok_or_else(invalid)?,
            ),
            None => (part, 1),
        };
        let (a, b) = if span == "*" {
            (min, max)
        } else if let Some((a, b)) = span.split_once('-') {
            (parse(a)?, parse(b)?)
        } else {
            let v = parse(span)?;
            (v, v)
        };
        if a < min || b > max || a > b {
            return Err(invalid());
        }
        out.extend(
            (a..=b)
                .step_by(step)
                .map(|n| if max == 7 { n % 7 } else { n }),
        );
    }
    out.sort_unstable();
    out.dedup();
    Ok(out)
}

pub(super) fn next(
    db: &SqliteStore,
    id: &str,
    schedule: &Value,
    from: &str,
    floor: &str,
) -> Result<Option<String>, RpcError> {
    let kind = schedule["type"].as_str().ok_or_else(invalid)?;
    let parse = |s: &str| s.parse::<Timestamp>().map_err(|_| invalid());
    let floor = parse(floor)?;
    let iso = |t: Timestamp| Some(format!("{t:.3}"));
    match kind {
        "manual" | "project-event" => return Ok(None),
        "once" => {
            let t = parse(schedule["runAt"].as_str().ok_or_else(invalid)?)?;
            return Ok(if t > floor { iso(t) } else { None });
        }
        "interval" => {
            let ms = schedule["everySeconds"]
                .as_i64()
                .filter(|n| *n > 0)
                .and_then(|v| v.checked_mul(1000))
                .ok_or_else(invalid)?;
            let start = parse(from)?.as_millisecond();
            let count = (floor.as_millisecond() - start).max(0) / ms + 1;
            let next = count
                .checked_mul(ms)
                .and_then(|d| start.checked_add(d))
                .ok_or_else(invalid)?;
            return Ok(iso(
                Timestamp::from_millisecond(next).map_err(|_| invalid())?
            ));
        }
        "daily" | "weekdays" | "weekly" | "cron" => {}
        _ => return Err(invalid()),
    }
    let tz =
        TimeZone::get(schedule["timezone"].as_str().unwrap_or("UTC")).map_err(|_| invalid())?;
    let expr = if kind == "cron" {
        schedule["expression"]
            .as_str()
            .ok_or_else(invalid)?
            .to_owned()
    } else {
        let time = schedule["timeOfDay"].as_str().ok_or_else(invalid)?;
        let (h, m) = time.split_once(':').ok_or_else(invalid)?;
        if h.len() != 2 || m.len() != 2 || !h.bytes().chain(m.bytes()).all(|c| c.is_ascii_digit()) {
            return Err(invalid());
        }
        let days = match kind {
            "weekly" => schedule["dayOfWeek"]
                .as_u64()
                .filter(|d| *d < 7)
                .ok_or_else(invalid)?
                .to_string(),
            "weekdays" => "1-5".into(),
            _ => "*".into(),
        };
        format!("{m} {h} * * {days}")
    };
    let parts = expr.split_whitespace().collect::<Vec<_>>();
    let [m, h, dom, month, dow] = parts.as_slice() else {
        return Err(invalid());
    };
    let minutes = field(m, 0, 59)?;
    let hours = field(h, 0, 23)?;
    let dates = field(dom, 1, 31)?;
    let months = field(month, 1, 12)?;
    let weekdays = field(dow, 0, 7)?;
    let both_restricted = !dom.split(',').chain(dow.split(',')).any(|s| s == "*");
    let salt = db
        .automation_schedule_salt()
        .map_err(|e| RpcError::new(e.to_string()))?;
    let offset = Sha256::digest(format!("{salt}:{id}"))
        .iter()
        .fold(0i64, |n, b| (n * 256 + i64::from(*b)) % 120)
        * 1000;
    let start = Timestamp::from_millisecond(floor.as_millisecond() - offset)
        .map_err(|_| invalid())?
        .to_zoned(tz.clone());
    let mut date = start.date();
    for day in 0..=366 {
        if day > 0 {
            date = date.tomorrow().map_err(|_| invalid())?;
        }
        let dm = dates.contains(&date.day());
        let dw = weekdays.contains(&date.weekday().to_sunday_zero_offset());
        if !months.contains(&date.month()) || !(if both_restricted { dm || dw } else { dm && dw }) {
            continue;
        }
        for &hour in &hours {
            for &minute in &minutes {
                if day == 0 && (hour, minute) <= (start.hour(), start.minute()) {
                    continue;
                }
                let local = date.at(hour, minute, 0, 0);
                let slot = local.to_zoned(tz.clone()).map_err(|_| invalid())?;
                if kind == "cron" && slot.datetime() != local {
                    continue;
                }
                let t = Timestamp::from_millisecond(slot.timestamp().as_millisecond() + offset)
                    .map_err(|_| invalid())?;
                if t > floor {
                    return Ok(iso(t));
                }
            }
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn intervals_and_wall_clock() {
        let db = SqliteStore::open_in_memory().unwrap();
        db.run_migrations().unwrap();
        let from = "2026-03-06T16:00:00Z";
        let now = "2026-03-06T16:05:11Z";
        let run = |s: Value| next(&db, "test", &s, from, now);
        assert_eq!(
            run(json!({"type":"interval","everySeconds":120}))
                .unwrap()
                .unwrap(),
            "2026-03-06T16:06:00.000Z"
        );
        assert_eq!(run(json!({"type":"once","runAt":from})).unwrap(), None);
        let weekday =
            run(json!({"type":"weekdays","timezone":"America/New_York","timeOfDay":"09:00"}))
                .unwrap()
                .unwrap();
        assert!(weekday.starts_with("2026-03-09T13:0"));
        assert_eq!(
            run(
                json!({"type":"cron","expression":"0 9 * * MON-FRI","timezone":"America/New_York"})
            )
            .unwrap()
            .unwrap(),
            weekday
        );
        assert!(run(json!({"type":"cron","expression":"*/0 * * * *"})).is_err());
    }
}
