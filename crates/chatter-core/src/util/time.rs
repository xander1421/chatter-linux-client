//! Time utilities.
//!
//! Time formatting, relative time, and type-safe timestamp wrappers.
//!
//! # Timestamp Types
//!
//! This module provides newtype wrappers to prevent unit mismatch bugs:
//!
//! - [`TimestampNanos`]: Server/proto timestamps (nanoseconds since epoch)

use std::fmt;
use std::ops::{Add, Sub};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use chrono::{DateTime, Local, TimeZone, Utc};

/// The clock a server-stored row keeps: Postgres `TIMESTAMPTZ` drops anything
/// below a microsecond, so `SendMessage` responses and live events (served
/// from memory) carry digits that no later fetch of the same row returns.
pub(crate) fn server_row_clock(nanos: u64) -> u64 {
    nanos - nanos % 1_000
}

/// Local clock label shown beside a sent message.
pub fn format_message_time(sent_at: DateTime<Utc>) -> String {
    sent_at.with_timezone(&Local).format("%H:%M").to_string()
}

/// English month abbreviation (`%b`): "Jan" … "Dec".
pub fn month_abbrev(month: u32) -> String {
    match month {
        1 => chatter_i18n::tr("Jan"),
        2 => chatter_i18n::tr("Feb"),
        3 => chatter_i18n::tr("Mar"),
        4 => chatter_i18n::tr("Apr"),
        5 => chatter_i18n::trc("month abbreviation", "May"),
        6 => chatter_i18n::tr("Jun"),
        7 => chatter_i18n::tr("Jul"),
        8 => chatter_i18n::tr("Aug"),
        9 => chatter_i18n::tr("Sep"),
        10 => chatter_i18n::tr("Oct"),
        11 => chatter_i18n::tr("Nov"),
        12 => chatter_i18n::tr("Dec"),
        _ => String::new(),
    }
}

/// English weekday abbreviation (`%a`): "Mon" … "Sun".
pub fn weekday_abbrev(day: chrono::Weekday) -> String {
    use chrono::Weekday::{Fri, Mon, Sat, Sun, Thu, Tue, Wed};
    match day {
        Mon => chatter_i18n::tr("Mon"),
        Tue => chatter_i18n::tr("Tue"),
        Wed => chatter_i18n::tr("Wed"),
        Thu => chatter_i18n::tr("Thu"),
        Fri => chatter_i18n::tr("Fri"),
        Sat => chatter_i18n::tr("Sat"),
        Sun => chatter_i18n::tr("Sun"),
    }
}

/// English weekday name (`%A`): "Monday" … "Sunday".
pub fn weekday_name(day: chrono::Weekday) -> String {
    use chrono::Weekday::{Fri, Mon, Sat, Sun, Thu, Tue, Wed};
    match day {
        Mon => chatter_i18n::tr("Monday"),
        Tue => chatter_i18n::tr("Tuesday"),
        Wed => chatter_i18n::tr("Wednesday"),
        Thu => chatter_i18n::tr("Thursday"),
        Fri => chatter_i18n::tr("Friday"),
        Sat => chatter_i18n::tr("Saturday"),
        Sun => chatter_i18n::tr("Sunday"),
    }
}

/// "%b %-d", for example "Mar 4".
pub fn format_month_day(month: u32, day: u32) -> String {
    chatter_i18n::trfc("month day", "{0} {1}", &[&month_abbrev(month), &day])
}

/// "%b %-d, %Y", for example "Mar 4, 2025".
pub fn format_month_day_year(month: u32, day: u32, year: i32) -> String {
    chatter_i18n::trfc(
        "month day, year",
        "{0} {1}, {2}",
        &[&month_abbrev(month), &day, &year],
    )
}

/// A local calendar date in the language in force: "Mar 4, 2025".
pub fn format_date(datetime: DateTime<Utc>) -> String {
    use chrono::Datelike;
    let local = datetime.with_timezone(&Local);
    format_month_day_year(local.month(), local.day(), local.year())
}

/// A local date and time without the year: "Mar 4, 09:02".
pub fn format_date_time(datetime: DateTime<Utc>) -> String {
    use chrono::Datelike;
    let local = datetime.with_timezone(&Local);
    format!(
        "{}, {}",
        format_month_day(local.month(), local.day()),
        local.format("%H:%M")
    )
}

/// Local day chip above a message: "Today", "Yesterday", a weekday within the
/// week, then "Mar 4" (this year) or "Mar 4, 2025".
pub fn day_label(datetime: DateTime<Utc>) -> String {
    day_label_at(
        datetime.with_timezone(&Local).date_naive(),
        Local::now().date_naive(),
    )
}

fn day_label_at(day: chrono::NaiveDate, today: chrono::NaiveDate) -> String {
    use chrono::Datelike;
    let days_ago = (today - day).num_days();
    match days_ago {
        0 => chatter_i18n::tr("Today"),
        1 => chatter_i18n::tr("Yesterday"),
        2..=6 => weekday_name(day.weekday()),
        _ if day.year() == today.year() => format_month_day(day.month(), day.day()),
        _ => format_month_day_year(day.month(), day.day(), day.year()),
    }
}

/// A moment for message details: "Today, 12:16:37", "Yesterday, 09:02:11",
/// otherwise "21 Oct 2026, 18:40:05" — local time, as Signal's message info.
pub fn format_detail_time(at: DateTime<Utc>) -> String {
    use chrono::Datelike;
    let local = at.with_timezone(&Local);
    let today = Local::now().date_naive();
    let day = local.date_naive();
    let date = if day == today {
        chatter_i18n::tr("Today")
    } else if today.pred_opt() == Some(day) {
        chatter_i18n::tr("Yesterday")
    } else {
        chatter_i18n::trf(
            "{} {} {}",
            &[
                &local.format("%-d"),
                &month_abbrev(local.month()),
                &local.year(),
            ],
        )
    };
    let clock = local.format("%H:%M:%S");
    chatter_i18n::trf("{}, {}", &[&date, &clock])
}

#[cfg(test)]
use chrono::Datelike;

// ============================================================================
// Type-Safe Timestamp Wrappers
// ============================================================================

/// Server/proto timestamps in nanoseconds since Unix epoch.
///
/// Used for:
/// - Protobuf `valid_until`, `expires_at` fields
/// - Server communication timestamps
/// - Internal deduplication keys
///
/// # Example
///
/// ```ignore
/// let server_expiry = TimestampNanos::from(response.valid_until);
/// if server_expiry > TimestampNanos::now() {
///     // Key is still valid
/// }
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct TimestampNanos(pub u64);

// --- TimestampNanos Implementation ---

impl TimestampNanos {
    /// Create a timestamp representing the current time.
    #[inline]
    pub fn now() -> Self {
        Self(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("system time before Unix epoch")
                .as_nanos() as u64,
        )
    }

    /// Create from raw nanoseconds value.
    #[inline]
    pub const fn from_nanos(nanos: u64) -> Self {
        Self(nanos)
    }

    /// Get the raw nanoseconds value.
    #[inline]
    pub const fn as_u64(self) -> u64 {
        self.0
    }

    /// The current time floored to the whole second, for a timestamp the
    /// server sees in the clear (`SealedSenderMessage.timestamp`).
    ///
    /// The server only checks it for freshness (minutes of tolerance,
    /// `sealed_sender.go`), but a nanosecond reading of our clock on every
    /// anonymous send is a per-device fingerprint (clock offset and drift)
    /// that can link otherwise unlinkable sends. One second keeps freshness
    /// and drops the fingerprint.
    pub fn now_anonymized() -> Self {
        let now = Self::now().0;
        Self(now - now % 1_000_000_000)
    }

    /// Convert to `DateTime<Utc>`.
    ///
    /// Returns `None` if timestamp is 0 or conversion fails.
    pub fn to_datetime(self) -> Option<DateTime<Utc>> {
        if self.0 == 0 {
            return None;
        }
        let secs = (self.0 / 1_000_000_000) as i64;
        let nsecs = (self.0 % 1_000_000_000) as u32;
        Utc.timestamp_opt(secs, nsecs).single()
    }

    /// Check if this timestamp is in the past.
    #[inline]
    pub fn is_expired(self) -> bool {
        self < Self::now()
    }

    /// Check if this timestamp is in the future.
    #[inline]
    pub fn is_valid(self) -> bool {
        self > Self::now()
    }
}

impl From<u64> for TimestampNanos {
    #[inline]
    fn from(nanos: u64) -> Self {
        Self(nanos)
    }
}

impl From<TimestampNanos> for u64 {
    #[inline]
    fn from(ts: TimestampNanos) -> Self {
        ts.0
    }
}

impl fmt::Display for TimestampNanos {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(dt) = self.to_datetime() {
            write!(f, "{}", dt.format("%Y-%m-%d %H:%M:%S%.3f UTC"))
        } else {
            write!(f, "0ns (epoch)")
        }
    }
}

impl Add<Duration> for TimestampNanos {
    type Output = Self;

    #[inline]
    fn add(self, rhs: Duration) -> Self::Output {
        Self(self.0.saturating_add(rhs.as_nanos() as u64))
    }
}

impl Sub<Duration> for TimestampNanos {
    type Output = Self;

    #[inline]
    fn sub(self, rhs: Duration) -> Self::Output {
        Self(self.0.saturating_sub(rhs.as_nanos() as u64))
    }
}

impl Sub<TimestampNanos> for TimestampNanos {
    type Output = Duration;

    #[inline]
    fn sub(self, rhs: TimestampNanos) -> Self::Output {
        Duration::from_nanos(self.0.saturating_sub(rhs.0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_timestamp_nanos_now() {
        let t1 = TimestampNanos::now();
        let t2 = TimestampNanos::now();
        assert!(t2 >= t1);
    }

    #[test]
    fn test_timestamp_nanos_rapid_unique() {
        use std::collections::HashSet;

        let timestamps: Vec<TimestampNanos> = (0..1000).map(|_| TimestampNanos::now()).collect();
        let unique: HashSet<_> = timestamps.iter().collect();
        assert_eq!(unique.len(), timestamps.len());
    }

    #[test]
    fn test_timestamp_nanos_to_datetime() {
        let nanos = TimestampNanos::from_nanos(1_704_067_200_000_000_000);
        let dt = nanos.to_datetime().unwrap();
        assert_eq!(dt.year(), 2024);
        assert_eq!(dt.month(), 1);
        assert_eq!(dt.day(), 1);
    }

    #[test]
    fn test_timestamp_nanos_is_expired() {
        let past = TimestampNanos::now() - Duration::from_secs(60);
        let future = TimestampNanos::now() + Duration::from_secs(60);
        assert!(past.is_expired());
        assert!(!future.is_expired());
    }

    #[test]
    fn test_timestamp_nanos_arithmetic() {
        let t1 = TimestampNanos::from_nanos(1_000_000_000);
        let t2 = t1 + Duration::from_secs(1);
        assert_eq!(t2.as_u64(), 2_000_000_000);

        let t3 = t2 - Duration::from_millis(500);
        assert_eq!(t3.as_u64(), 1_500_000_000);

        let diff = t2 - t1;
        assert_eq!(diff, Duration::from_secs(1));
    }

    #[test]
    fn test_timestamp_nanos_display() {
        let ts = TimestampNanos::from_nanos(0);
        assert_eq!(format!("{}", ts), "0ns (epoch)");

        let ts = TimestampNanos::from_nanos(1_704_067_200_000_000_000);
        assert!(format!("{}", ts).contains("2024-01-01"));
    }

    #[test]
    fn anonymized_timestamp_is_a_whole_second_and_fresh() {
        let before = TimestampNanos::now();
        let ts = TimestampNanos::now_anonymized();
        assert_eq!(ts.as_u64() % 1_000_000_000, 0);
        assert!(ts <= TimestampNanos::now());
        assert!(before.as_u64().saturating_sub(ts.as_u64()) < 1_000_000_000);
    }

    #[test]
    fn test_from_trait() {
        let nanos: TimestampNanos = 12345u64.into();
        assert_eq!(nanos.as_u64(), 12345);

        let n: u64 = nanos.into();
        assert_eq!(n, 12345);
    }
}
