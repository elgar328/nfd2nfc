//! The watcher's past log entries read from the system log store (OSLogStore), newest
//! first, so that only as many as are shown are read. `log show` prints oldest first
//! and has no count limit: it formats every stored entry (about 15 µs each, 37 s for
//! 1.34M), while this reads the newest 10,000 of them in 1-2 s.
//!
//! The entries are given as `log show` gives them (its `--style ndjson` timestamp text,
//! message type and message), so they join the `log stream` entries in the TUI.
//!
//! An Objective-C exception would abort the process: catching one needs objc2's
//! `exception` feature, which compiles a C helper (`objc2-exception-helper`, by `cc`).
//! Only `predicateWithFormat:` documents throwing here, and its format is fixed
//! (tested). A panic (objc2 panics when a method declared to return an object returns
//! nil) is caught by `log_service::newest_log_history`.

use crate::log_service::{self, LogEntry};
use objc2::rc::{Retained, autoreleasepool};
use objc2_foundation::{NSError, NSPredicate, NSString, NSTimeZone};
use objc2_os_log::{OSLogEntryLog, OSLogEntryLogLevel, OSLogEnumeratorOptions, OSLogStore};
use std::path::Path;

/// Entries read per autorelease pool, so the objects of the entries read are freed as
/// reading goes on.
const BATCH: usize = 256;

/// The link that names the system's time zone.
const LOCALTIME: &str = "/etc/localtime";

/// Seconds from the Unix epoch to the reference date (2001-01-01 00:00:00 UTC).
const REFERENCE_DATE_UNIX: i64 = 978_307_200;

/// The newest `keep` entries of the watcher's subsystem, oldest first. `Err` when the
/// store cannot be read, or when it gives its entries out of time order (then they
/// might not be the newest; also after the clock was set back among them), or when the
/// link that sets the system's time zone names none.
pub(crate) fn newest_entries(keep: usize) -> Result<Vec<LogEntry>, String> {
    // The thread reading has no pool of its own.
    autoreleasepool(|_| {
        let zone = system_zone()?;
        // SAFETY: a class method without arguments; an error comes back as `Err`.
        let store = unsafe { OSLogStore::localStoreAndReturnError() }.map_err(describe)?;
        // From the end of the store: `positionWithDate:` takes the earliest occurrence
        // of a time, so entries after the clock was set back would be skipped, and a
        // nil position gives no entries at all in reverse.
        // SAFETY: a plain number argument.
        let position = unsafe { store.positionWithTimeIntervalSinceEnd(0.0) };
        let predicate = subsystem_predicate();
        // SAFETY: the position comes from this store and the predicate names a key of
        // log entries; an error comes back as `Err`.
        let entries = unsafe {
            store.entriesEnumeratorWithOptions_position_predicate_error(
                OSLogEnumeratorOptions::Reverse,
                Some(&position),
                Some(&predicate),
            )
        }
        .map_err(describe)?;

        let mut newest = Vec::new();
        let mut previous = f64::INFINITY;
        let mut more = true;
        while more && newest.len() < keep {
            more = autoreleasepool(|_| -> Result<bool, String> {
                for _ in 0..BATCH {
                    let Some(object) = entries.nextObject() else {
                        return Ok(false);
                    };
                    // Activities and signposts are left out, as by `log show`.
                    let Ok(log) = object.downcast::<OSLogEntryLog>() else {
                        continue;
                    };
                    // SAFETY: a property of a log entry.
                    let Some(level) = level_name(unsafe { log.level() }) else {
                        continue;
                    };
                    // SAFETY: a property of a log entry.
                    let date = unsafe { log.date() };
                    let since_reference = date.timeIntervalSinceReferenceDate();
                    // Not newest first: a reverse read that is not, or a clock set
                    // back among these entries. `log show` gives them as they are.
                    if since_reference > previous {
                        return Err("the log store gave its entries out of order".to_string());
                    }
                    previous = since_reference;
                    let (unix, micros) = split_micros(since_reference);
                    // The offset of that time, so daylight saving time matches `log`.
                    let offset = zone.secondsFromGMTForDate(&date) as i64;
                    // SAFETY: a property of a log entry.
                    let message = unsafe { log.composedMessage() }.to_string();
                    newest.push(LogEntry::new(
                        format_local(unix, micros, offset),
                        &message,
                        level.to_string(),
                    ));
                    if newest.len() >= keep {
                        return Ok(false);
                    }
                }
                Ok(true)
            })?;
        }
        newest.reverse();
        Ok(newest)
    })
}

fn describe(error: Retained<NSError>) -> String {
    error.localizedDescription().to_string()
}

/// The predicate `log show` and `log stream` are given (`log_service::subsystem_predicate`).
fn subsystem_predicate() -> Retained<NSPredicate> {
    let format = NSString::from_str(&log_service::subsystem_predicate());
    // SAFETY: the format takes no arguments, and it parses (`the_predicate_parses`):
    // a format that does not would throw.
    unsafe { NSPredicate::predicateWithFormat_argumentArray(&format, None) }
}

/// The message type `log show` names for `level`, for those it shows: without
/// `--info` and `--debug`, as the TUI reads it, Info and Debug entries are left out.
fn level_name(level: OSLogEntryLogLevel) -> Option<&'static str> {
    match level {
        OSLogEntryLogLevel::Notice => Some("Default"),
        OSLogEntryLogLevel::Error => Some("Error"),
        OSLogEntryLogLevel::Fault => Some("Fault"),
        _ => None,
    }
}

/// The zone `log` prints times in: the system's, named by the `/etc/localtime` link.
/// `log` ignores `TZ`, which `NSTimeZone::systemTimeZone` follows, so that is never
/// used: where the link names no zone, the store is not used and `log show` writes the
/// times. (`timeZoneWithName:data:` takes no rules from the file: a known name gets that
/// zone's rules whatever the data, any other name nil.)
fn system_zone() -> Result<Retained<NSTimeZone>, String> {
    let link = std::fs::read_link(LOCALTIME)
        .map_err(|e| format!("cannot read the link {LOCALTIME}: {e}"))?;
    zone_named_by(&link)
        .ok_or_else(|| format!("{LOCALTIME} names no time zone: {}", link.display()))
}

/// The zone a link to a tzfile names, if it names a known one.
fn zone_named_by(link: &Path) -> Option<Retained<NSTimeZone>> {
    NSTimeZone::timeZoneWithName(&NSString::from_str(&zone_name(link)?))
}

/// "Asia/Seoul" from "/var/db/timezone/zoneinfo/Asia/Seoul".
fn zone_name(link: &Path) -> Option<String> {
    let (_, name) = link.to_str()?.split_once("zoneinfo/")?;
    (!name.is_empty()).then(|| name.to_string())
}

/// Unix seconds and microseconds of a time given in seconds since the reference date,
/// rounded to the microsecond. Split before the epoch difference is added, so the
/// fraction keeps the precision of the smaller number.
fn split_micros(since_reference: f64) -> (i64, u32) {
    let micros = (since_reference * 1e6).round() as i64;
    (
        micros.div_euclid(1_000_000) + REFERENCE_DATE_UNIX,
        micros.rem_euclid(1_000_000) as u32,
    )
}

/// `log`'s timestamp text, "2026-01-21 11:23:45.123456+0900", of a Unix time shown at
/// `offset` seconds east of UTC.
fn format_local(unix: i64, micros: u32, offset: i64) -> String {
    let local = unix + offset;
    let (year, month, day) = civil_from_days(local.div_euclid(86_400));
    let seconds = local.rem_euclid(86_400);
    let sign = if offset < 0 { '-' } else { '+' };
    let offset_minutes = offset.abs() / 60;
    format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02}:{:02}.{micros:06}{sign}{:02}{:02}",
        seconds / 3600,
        seconds % 3600 / 60,
        seconds % 60,
        offset_minutes / 60,
        offset_minutes % 60,
    )
}

/// The date of a day counted from 1970-01-01 (Howard Hinnant's `civil_from_days`).
fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let day_of_era = z.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted_month = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * shifted_month + 2) / 5 + 1;
    let month = if shifted_month < 10 {
        shifted_month + 3
    } else {
        shifted_month - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

#[cfg(test)]
mod tests {
    use super::*;
    use nfd2nfc_core::constants::NFD2NFC_SERVICE_LABEL;
    use std::time::Instant;

    #[test]
    fn only_the_levels_log_show_shows_are_named() {
        assert_eq!(level_name(OSLogEntryLogLevel::Notice), Some("Default"));
        assert_eq!(level_name(OSLogEntryLogLevel::Error), Some("Error"));
        assert_eq!(level_name(OSLogEntryLogLevel::Fault), Some("Fault"));
        assert_eq!(level_name(OSLogEntryLogLevel::Info), None);
        assert_eq!(level_name(OSLogEntryLogLevel::Debug), None);
        assert_eq!(level_name(OSLogEntryLogLevel::Undefined), None);
    }

    #[test]
    fn times_are_rounded_to_the_microsecond() {
        assert_eq!(split_micros(1.5), (978_307_201, 500_000));
        assert_eq!(split_micros(1.9999996), (978_307_202, 0));
        assert_eq!(split_micros(1.0000004), (978_307_201, 0));
        assert_eq!(split_micros(-0.25), (978_307_199, 750_000));
    }

    #[test]
    fn times_are_written_as_log_writes_them() {
        // 2026-12-10 15:58:03 in Seoul.
        assert_eq!(
            format_local(1_796_885_883, 123_456, 9 * 3600),
            "2026-12-10 15:58:03.123456+0900"
        );
        assert_eq!(
            format_local(1_796_885_883, 7, -(3 * 3600 + 30 * 60)),
            "2026-12-10 03:28:03.000007-0330"
        );
        // 2024-02-29 23:30:00 UTC: a leap day, and the next day an hour east.
        assert_eq!(
            format_local(1_709_249_400, 0, 0),
            "2024-02-29 23:30:00.000000+0000"
        );
        assert_eq!(
            format_local(1_709_249_400, 0, 3600),
            "2024-03-01 00:30:00.000000+0100"
        );
        assert_eq!(format_local(0, 0, -3600), "1969-12-31 23:00:00.000000-0100");
        assert_eq!(format_local(0, 0, 0), "1970-01-01 00:00:00.000000+0000");
    }

    #[test]
    fn the_zone_is_named_by_the_link() {
        let name = |link: &str| zone_name(Path::new(link));
        assert_eq!(
            name("/var/db/timezone/zoneinfo/Asia/Seoul").as_deref(),
            Some("Asia/Seoul")
        );
        assert_eq!(name("/usr/share/zoneinfo/UTC").as_deref(), Some("UTC"));
        assert_eq!(name("/var/db/timezone/zoneinfo/"), None);
        assert_eq!(name("/etc/somewhere"), None);
    }

    /// A link that names no known zone gives none (then `log show` is used), never the
    /// zone `TZ` sets.
    #[test]
    fn only_a_known_zone_is_used() {
        let zone = |link: &str| zone_named_by(Path::new(link)).map(|z| z.name().to_string());
        assert_eq!(
            zone("/var/db/timezone/zoneinfo/America/New_York").as_deref(),
            Some("America/New_York")
        );
        assert_eq!(zone("/var/db/timezone/zoneinfo/No/Such_Zone"), None);
        assert_eq!(zone("/usr/share/zoneinfo.default/Asia/Seoul"), None);
        assert_eq!(zone("/etc/somewhere"), None);
    }

    /// The zone used is the one `/etc/localtime` names, whatever `TZ` says. Compared by
    /// the name `NSTimeZone` gives it, which can differ from the link's ("UTC" gives
    /// "GMT").
    #[test]
    fn the_system_zone_is_the_linked_one() {
        let Some(linked) = std::fs::read_link(LOCALTIME)
            .ok()
            .and_then(|link| zone_named_by(&link))
        else {
            return;
        };
        assert_eq!(
            system_zone().unwrap().name().to_string(),
            linked.name().to_string()
        );
    }

    #[test]
    fn the_predicate_parses() {
        assert!(
            NFD2NFC_SERVICE_LABEL
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '.'),
            "the label would need escaping in the predicate"
        );
        let format = subsystem_predicate().predicateFormat().to_string();
        assert!(format.contains(NFD2NFC_SERVICE_LABEL), "{format}");
    }

    /// Reading the store (or failing to) does not panic, here also on CI.
    #[test]
    fn reading_the_store_does_not_panic() {
        let _ = newest_entries(1);
    }

    /// The same entries as `log show` gives. Needs the watcher's logs on this Mac:
    /// `cargo test -p nfd2nfc -- --ignored matches_log_show --nocapture`, also with
    /// `TZ=UTC`.
    #[test]
    #[ignore]
    fn matches_log_show() {
        let keep = 10_000;
        let started = Instant::now();
        let store = newest_entries(keep).unwrap();
        let store_took = started.elapsed();
        let started = Instant::now();
        let shown = log_service::recent_log_history("365d", keep).unwrap();
        let shown_took = started.elapsed();
        println!(
            "store: {} entries in {store_took:?}; log show: {} entries in {shown_took:?}",
            store.len(),
            shown.len()
        );
        assert!(!store.is_empty());

        // Entries can be logged between the two reads: compare where both have them.
        let first = |list: &[LogEntry]| list.first().unwrap().full_timestamp.clone();
        let last = |list: &[LogEntry]| list.last().unwrap().full_timestamp.clone();
        let from = first(&store).max(first(&shown));
        let to = last(&store).min(last(&shown));
        let within = |list: &[LogEntry]| -> Vec<(String, String, String)> {
            list.iter()
                .filter(|e| e.full_timestamp >= from && e.full_timestamp <= to)
                .map(|e| (e.full_timestamp.clone(), e.level.clone(), e.message.clone()))
                .collect()
        };
        let (store, shown) = (within(&store), within(&shown));
        println!("compared: {} entries", store.len());
        assert_eq!(store.len(), shown.len());
        for (a, b) in store.iter().zip(&shown) {
            assert_eq!(a, b);
        }
    }
}
