//! Helpers for the pi session JSONL file.
//!
//! tgpi appends entries to a session that pi does not write itself: the topic
//! name after the first prompt, and the abort note the next turn reads.

use std::time::{SystemTime, UNIX_EPOCH};

use log::warn;
use serde_json::Value;

/// Id of the last entry, the leaf a new entry must be a child of.
///
/// The `session` header is not an entry, so it never becomes the parent.
pub fn last_entry_id(text: &str) -> Option<String> {
    text.lines().rev().find_map(|line| {
        let value = match serde_json::from_str::<Value>(line) {
            Ok(value) => value,
            Err(error) => {
                warn!("ignoring malformed session line: error={error}");
                return None;
            }
        };
        if value.get("type").and_then(Value::as_str) == Some("session") {
            return None;
        }
        value.get("id").and_then(Value::as_str).map(str::to_string)
    })
}

/// UTC time as `YYYY-MM-DDTHH:MM:SS.mmmZ`, the form pi writes.
pub fn iso_timestamp() -> String {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as i64)
        .unwrap_or_default();
    let seconds = millis.div_euclid(1000);
    let (days, second_of_day) = (seconds.div_euclid(86_400), seconds.rem_euclid(86_400));
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z",
        second_of_day / 3600,
        second_of_day % 3600 / 60,
        second_of_day % 60,
        millis.rem_euclid(1000)
    )
}

/// Civil date from days since 1970-01-01 (Howard Hinnant's algorithm).
fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let day_of_era = z - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_index + 2) / 5 + 1;
    let month = if month_index < 10 {
        month_index + 3
    } else {
        month_index - 9
    };
    (year_of_era + era * 400 + i64::from(month <= 2), month, day)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_last_entry_id_skips_the_header() {
        let text = concat!(
            "{\"type\":\"session\",\"id\":\"s1\"}\n",
            "{\"type\":\"message\",\"id\":\"a1\",\"parentId\":null}\n",
        );
        assert_eq!(last_entry_id(text).as_deref(), Some("a1"));
    }

    #[test]
    fn test_timestamp_has_the_pi_shape() {
        let stamp = iso_timestamp();
        assert_eq!(stamp.len(), 24);
        assert!(stamp.ends_with('Z'));
        assert_eq!(&stamp[4..5], "-");
    }
}
