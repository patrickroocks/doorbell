use crate::crawlers::deliveryWindow::DeliveryWindow;

use chrono::{DateTime, Local};

/// Time format of a window end, the same as `DeliveryWindow`'s display.
const TIME_FORMAT: &str = "%Y-%m-%d %H:%M";

/// When the door opens next, as the line at the end of every notification mail: "None", "Currently,
/// active until ..." or the next window.
///
/// `windows` are those of the rules the doorbell has. Overlapping or touching windows are one span
/// for the door, so they are merged - a precise "15:15 - 18:15" inside a full day is not news.
pub fn describeNextWindow(windows: &[DeliveryWindow], now: DateTime<Local>) -> String {
    match nextWindow(windows, now) {
        None => "None".to_string(),
        Some(window) if window.from <= now => format!("Currently, active until {}", window.to.format(TIME_FORMAT)),
        Some(window) => window.to_string(),
    }
}

/// The running or next span of door openings, merged from all windows that overlap it.
fn nextWindow(windows: &[DeliveryWindow], now: DateTime<Local>) -> Option<DeliveryWindow> {
    let mut ahead: Vec<&DeliveryWindow> = windows.iter().filter(|window| window.to > now && window.from < window.to).collect();
    ahead.sort_by_key(|window| window.from);

    let mut merged: Option<DeliveryWindow> = None;
    for window in ahead {
        match &mut merged {
            None => merged = Some(window.clone()),
            Some(span) if window.from <= span.to => span.to = span.to.max(window.to),
            // Sorted by start: everything after a gap belongs to a later span.
            Some(_) => break,
        }
    }
    merged
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn at(day: u32, hour: u32, minute: u32) -> DateTime<Local> {
        Local.with_ymd_and_hms(2026, 12, day, hour, minute, 0).unwrap()
    }

    fn window(fromDay: u32, fromHour: u32, fromMinute: u32, toDay: u32, toHour: u32, toMinute: u32) -> DeliveryWindow {
        DeliveryWindow {
            from: at(fromDay, fromHour, fromMinute),
            to: at(toDay, toHour, toMinute),
        }
    }

    #[test]
    fn nothingPlannedIsNone() {
        assert_eq!(describeNextWindow(&[], at(9, 12, 0)), "None");
        // A window that is over does not count.
        assert_eq!(describeNextWindow(&[window(9, 8, 0, 9, 11, 0)], at(9, 12, 0)), "None");
    }

    #[test]
    fn aRunningWindowSaysUntilWhen() {
        let windows = [window(9, 8, 0, 9, 20, 0), window(10, 8, 0, 10, 20, 0)];
        assert_eq!(
            describeNextWindow(&windows, at(9, 12, 0)),
            "Currently, active until 2026-12-09 20:00"
        );
    }

    #[test]
    fn otherwiseTheNextWindowIsShown() {
        let windows = [window(11, 8, 0, 11, 20, 0), window(10, 8, 0, 10, 20, 0)];
        assert_eq!(describeNextWindow(&windows, at(9, 21, 0)), "2026-12-10 08:00 - 2026-12-10 20:00");
    }

    #[test]
    fn overlappingWindowsAreOneSpan() {
        // A precise window inside a full day, and one that starts before the first one ends.
        let windows = [
            window(10, 15, 15, 10, 18, 15),
            window(10, 8, 0, 10, 20, 0),
            window(10, 19, 0, 10, 22, 0),
            window(11, 8, 0, 11, 20, 0),
        ];
        assert_eq!(describeNextWindow(&windows, at(9, 21, 0)), "2026-12-10 08:00 - 2026-12-10 22:00");
        assert_eq!(
            describeNextWindow(&windows, at(10, 16, 0)),
            "Currently, active until 2026-12-10 22:00"
        );
    }
}
