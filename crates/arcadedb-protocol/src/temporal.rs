//! The engine's temporal types that travel as ISO text in `string_value`
//! with a `logical_type` tag (`zoned_datetime`, `offset_time`, `local_time`,
//! `duration`): typed mappings for the four 26.10.2 column types
//! (`ZONED_DATETIME`, `OFFSET_TIME`, `LOCAL_TIME`, `DURATION`), plus
//! `NaiveTime` / `DateTime<FixedOffset>` for the plain forms.
//!
//! Decode is target-type-driven: a `ZONED_DATETIME` column's value parses
//! into [`chrono::DateTime<FixedOffset>`] (the wire text carries the
//! offset; the zone-id suffix is kept server-side only), a `LOCAL_TIME`
//! column into [`chrono::NaiveTime`], an `OFFSET_TIME` column into
//! [`OffsetTime`] and a `DURATION` column into [`IsoDuration`]. A plain
//! `DATETIME` column still decodes into `DateTime<Utc>` via its
//! `timestamp_value`.

use chrono::{DateTime, FixedOffset, NaiveTime};

use crate::proto::com::arcadedb::grpc::grpc_value::Kind;
use crate::proto::com::arcadedb::grpc::GrpcValue;
use crate::record::{kind_name, FromGrpcValue, RecordDecodeError};

// ---------------------------------------------------------------------------
// Types
// ---------------------------------------------------------------------------

/// A wall-clock time with its UTC offset — the `OFFSET_TIME` column type
/// (`09:00:00-05:00`). chrono has no single type for this pair.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OffsetTime {
    /// Time of day, offset-free.
    pub time: NaiveTime,
    /// The offset the value was written with.
    pub offset: FixedOffset,
}

impl OffsetTime {
    pub fn new(time: NaiveTime, offset: FixedOffset) -> Self {
        Self { time, offset }
    }
}

impl std::fmt::Display for OffsetTime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}{}", self.time, format_offset(self.offset))
    }
}

/// An openCypher/ISO-8601 duration — the `DURATION` column type
/// (`P1Y2M3DT4H5M6.789S`). Unlike [`chrono::Duration`], months are kept
/// apart from days and seconds (a month is not a fixed number of seconds).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct IsoDuration {
    /// Years and months, in months.
    pub months: i32,
    /// Weeks and days, in days.
    pub days: i32,
    /// Hours, minutes and whole seconds, in seconds.
    pub seconds: i64,
    /// The sub-second fraction of the seconds component.
    pub nanos: i32,
}

impl IsoDuration {
    pub fn new(months: i32, days: i32, seconds: i64, nanos: i32) -> Self {
        Self {
            months,
            days,
            seconds,
            nanos,
        }
    }
}

impl std::fmt::Display for IsoDuration {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "P")?;
        if self.months != 0 {
            write!(f, "{}M", self.months)?;
        }
        if self.days != 0 {
            write!(f, "{}D", self.days)?;
        }
        if self.seconds != 0 || self.nanos != 0 {
            write!(f, "T")?;
            if self.seconds / 3600 != 0 {
                write!(f, "{}H", self.seconds / 3600)?;
            }
            if self.seconds % 3600 / 60 != 0 {
                write!(f, "{}M", self.seconds % 3600 / 60)?;
            }
            if self.seconds % 60 != 0 || self.nanos != 0 {
                write!(f, "{}", self.seconds % 60)?;
                if self.nanos != 0 {
                    let frac = format!("{:09}", self.nanos);
                    write!(f, ".{}", frac.trim_end_matches('0'))?;
                }
                write!(f, "S")?;
            }
        }
        if *self == Self::default() {
            write!(f, "T0S")?;
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// ISO text parsing
// ---------------------------------------------------------------------------

fn parse_fixed_offset(text: &str) -> Result<FixedOffset, RecordDecodeError> {
    // `±HH:MM`; a trailing `Z` was stripped by the caller.
    let invalid = || RecordDecodeError::conversion(format!("invalid UTC offset `{text}`"));
    let bytes = text.as_bytes();
    if bytes.len() != 6 || (bytes[0] != b'+' && bytes[0] != b'-') || bytes[3] != b':' {
        return Err(invalid());
    }
    let sign = if bytes[0] == b'-' { -1 } else { 1 };
    let hours: u32 = text[1..3].parse().map_err(|_| invalid())?;
    let minutes: u32 = text[4..6].parse().map_err(|_| invalid())?;
    if hours > 23 || minutes > 59 {
        return Err(invalid());
    }
    FixedOffset::east_opt(sign * (hours as i32 * 3600 + minutes as i32 * 60)).ok_or_else(invalid)
}

fn format_offset(offset: FixedOffset) -> String {
    let secs = offset.local_minus_utc();
    let sign = if secs < 0 { '-' } else { '+' };
    let abs = secs.abs();
    format!("{sign}{:02}:{:02}", abs / 3600, abs % 3600 / 60)
}

/// The zone-id suffix the engine keeps on `ZONED_DATETIME` text
/// (`2026-01-01T00:30:00+01:00[Europe/Rome]`); the wire text parses without
/// it.
fn strip_zone_id(s: &str) -> &str {
    match (s.find('['), s.ends_with(']')) {
        (Some(open), true) => &s[..open],
        _ => s,
    }
}

/// Split an `OFFSET_TIME` (`09:00:00-05:00`) into time and offset. The
/// offset sign sits after at least the hour digits, so scanning from index
/// 2 cannot mistake a leading time sign for it.
fn split_offset_time(s: &str) -> Result<(NaiveTime, FixedOffset), RecordDecodeError> {
    let invalid = || RecordDecodeError::conversion(format!("invalid offset time `{s}`"));
    if let Some(t) = s.strip_suffix('Z') {
        let time = NaiveTime::parse_from_str(t, "%H:%M:%S%.f").map_err(|_| invalid())?;
        return Ok((time, FixedOffset::east_opt(0).expect("zero offset")));
    }
    let bytes = s.as_bytes();
    let split = bytes[2..]
        .iter()
        .position(|b| *b == b'+' || *b == b'-')
        .map(|i| i + 2)
        .ok_or_else(invalid)?;
    let time = NaiveTime::parse_from_str(&s[..split], "%H:%M:%S%.f").map_err(|_| invalid())?;
    let offset = parse_fixed_offset(&s[split..])?;
    Ok((time, offset))
}

/// Parse openCypher/ISO-8601 duration text (`P1Y2M3W4DT5H6M7.8S`). Weeks
/// fold into days; components carry their own sign; a fraction is only
/// valid on the last component; `P`, `PT` and `P1YT` (a `T` with nothing
/// after) are refused.
pub(crate) fn parse_iso_duration(s: &str) -> Result<IsoDuration, RecordDecodeError> {
    let invalid =
        |why: &str| RecordDecodeError::conversion(format!("invalid duration `{s}`: {why}"));

    let (negated, rest) = match s.strip_prefix('-') {
        Some(r) => (true, r),
        None => (false, s),
    };
    let rest = rest
        .strip_prefix('P')
        .ok_or_else(|| invalid("missing `P`"))?;
    if rest.is_empty() {
        return Err(invalid("`P` alone"));
    }

    let (mut months, mut days, mut seconds, mut nanos) = (0i32, 0i32, 0i64, 0i32);
    let mut in_time = false;
    let mut chars = rest.chars().peekable();

    while let Some(&c) = chars.peek() {
        if c == 'T' {
            if in_time {
                return Err(invalid("duplicate `T`"));
            }
            in_time = true;
            chars.next();
            if chars.peek().is_none() {
                return Err(invalid("`T` with no time components"));
            }
            continue;
        }
        // One component: [-]digits[.digits] UNIT
        let mut number = String::new();
        if matches!(chars.peek(), Some('-')) {
            number.push('-');
            chars.next();
        }
        let mut digits = 0;
        while matches!(chars.peek(), Some(c) if c.is_ascii_digit()) {
            number.push(chars.next().unwrap());
            digits += 1;
        }
        if digits == 0 {
            return Err(invalid("expected digits"));
        }
        let mut fraction: Option<String> = None;
        if matches!(chars.peek(), Some('.')) {
            chars.next();
            let mut frac = String::new();
            while matches!(chars.peek(), Some(c) if c.is_ascii_digit()) {
                frac.push(chars.next().unwrap());
            }
            if frac.is_empty() {
                return Err(invalid("`.` without fraction digits"));
            }
            if frac.len() > 9 {
                return Err(invalid("fraction precision beyond nanoseconds"));
            }
            fraction = Some(frac);
        }
        let unit = chars.next().ok_or_else(|| invalid("missing unit"))?;
        let value: i64 = number.parse().map_err(|_| invalid("number out of range"))?;
        match (unit, in_time) {
            ('Y', false) => months = months.saturating_add((value * 12) as i32),
            ('M', false) => months = months.saturating_add(value as i32),
            ('W', false) => days = days.saturating_add((value * 7) as i32),
            ('D', false) => days = days.saturating_add(value as i32),
            ('H', true) => seconds = seconds.saturating_add(value * 3600),
            ('M', true) => seconds = seconds.saturating_add(value * 60),
            ('S', true) => {
                seconds = seconds.saturating_add(value);
                if let Some(frac) = fraction.as_deref() {
                    let scaled = frac.parse::<i64>().unwrap_or(0);
                    let exp = 9 - frac.len() as u32;
                    nanos = (scaled * 10i64.pow(exp)) as i32;
                }
            }
            _ => {
                return Err(invalid(if in_time {
                    "date unit after `T` or time unit before it"
                } else {
                    "time unit before `T`"
                }))
            }
        }
        if fraction.is_some() && chars.peek().is_some() {
            return Err(invalid("fraction is only valid on the last component"));
        }
    }

    Ok(if negated {
        IsoDuration::new(-months, -days, -seconds, -nanos)
    } else {
        IsoDuration::new(months, days, seconds, nanos)
    })
}

// ---------------------------------------------------------------------------
// Decode
// ---------------------------------------------------------------------------

impl<'de> FromGrpcValue<'de> for DateTime<FixedOffset> {
    fn from_grpc_value(v: &'de GrpcValue) -> Result<Self, RecordDecodeError> {
        match &v.kind {
            // A plain DATETIME column: anchored at UTC.
            Some(Kind::TimestampValue(t)) => DateTime::from_timestamp(t.seconds, t.nanos as u32)
                .map(|dt| dt.with_timezone(&FixedOffset::east_opt(0).expect("zero offset")))
                .ok_or_else(|| RecordDecodeError::conversion("timestamp out of range")),
            Some(Kind::StringValue(s)) => DateTime::parse_from_rfc3339(strip_zone_id(s))
                .map_err(|_| RecordDecodeError::conversion(format!("invalid datetime `{s}`"))),
            _ => Err(RecordDecodeError::type_mismatch(
                "zoned datetime",
                kind_name(&v.kind),
            )),
        }
    }
}

impl<'de> FromGrpcValue<'de> for NaiveTime {
    fn from_grpc_value(v: &'de GrpcValue) -> Result<Self, RecordDecodeError> {
        match &v.kind {
            Some(Kind::StringValue(s)) => NaiveTime::parse_from_str(s, "%H:%M:%S%.f")
                .map_err(|_| RecordDecodeError::conversion(format!("invalid local time `{s}`"))),
            _ => Err(RecordDecodeError::type_mismatch(
                "local time",
                kind_name(&v.kind),
            )),
        }
    }
}

impl<'de> FromGrpcValue<'de> for OffsetTime {
    fn from_grpc_value(v: &'de GrpcValue) -> Result<Self, RecordDecodeError> {
        match &v.kind {
            Some(Kind::StringValue(s)) => split_offset_time(s).map(|(t, o)| OffsetTime::new(t, o)),
            _ => Err(RecordDecodeError::type_mismatch(
                "offset time",
                kind_name(&v.kind),
            )),
        }
    }
}

impl<'de> FromGrpcValue<'de> for IsoDuration {
    fn from_grpc_value(v: &'de GrpcValue) -> Result<Self, RecordDecodeError> {
        match &v.kind {
            Some(Kind::StringValue(s)) => parse_iso_duration(s),
            _ => Err(RecordDecodeError::type_mismatch(
                "duration",
                kind_name(&v.kind),
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::com::arcadedb::grpc::grpc_value::Kind;

    fn str_v(s: &str) -> GrpcValue {
        GrpcValue {
            kind: Some(Kind::StringValue(s.into())),
            logical_type: String::new(),
        }
    }

    #[test]
    fn zoned_datetime_parses_with_and_without_zone_id() {
        let v = str_v("2026-01-01T00:30:00+01:00[Europe/Rome]");
        let dt = DateTime::<FixedOffset>::from_grpc_value(&v).unwrap();
        assert_eq!(dt.offset().local_minus_utc(), 3600);
        let plain = str_v("2026-01-01T00:30:00+01:00");
        assert_eq!(
            DateTime::<FixedOffset>::from_grpc_value(&plain).unwrap(),
            dt
        );
    }

    #[test]
    fn local_time_parses_iso() {
        let t = NaiveTime::from_grpc_value(&str_v("10:15:30")).unwrap();
        assert_eq!(t.format("%H:%M:%S").to_string(), "10:15:30");
        let frac = NaiveTime::from_grpc_value(&str_v("10:15:30.250")).unwrap();
        assert_eq!(frac.format("%H:%M:%S%.3f").to_string(), "10:15:30.250");
    }

    #[test]
    fn offset_time_round_trips() {
        let ot = OffsetTime::from_grpc_value(&str_v("09:00:00-05:00")).unwrap();
        assert_eq!(ot.offset.local_minus_utc(), -5 * 3600);
        assert_eq!(ot.to_string(), "09:00:00-05:00");
        let z = OffsetTime::from_grpc_value(&str_v("09:00:00Z")).unwrap();
        assert_eq!(z.offset.local_minus_utc(), 0);
    }

    #[test]
    fn offset_time_refuses_missing_offset() {
        assert!(OffsetTime::from_grpc_value(&str_v("09:00:00")).is_err());
    }

    #[test]
    fn duration_parses_all_components() {
        let d = IsoDuration::from_grpc_value(&str_v("P1Y2M3W4DT5H6M7.8S")).unwrap();
        assert_eq!(
            d,
            IsoDuration::new(14, 3 * 7 + 4, 5 * 3600 + 6 * 60 + 7, 800_000_000)
        );
    }

    #[test]
    fn duration_signs_and_negation() {
        assert_eq!(
            parse_iso_duration("-P1D").unwrap(),
            IsoDuration::new(0, -1, 0, 0)
        );
        assert_eq!(
            parse_iso_duration("P-1Y2M").unwrap(),
            IsoDuration::new(-10, 0, 0, 0)
        );
        assert_eq!(
            parse_iso_duration("P1W").unwrap(),
            IsoDuration::new(0, 7, 0, 0)
        );
    }

    #[test]
    fn duration_refuses_the_documented_shapes() {
        for bad in [
            "P",
            "PT",
            "P1YT",
            "1D",
            "P1D2H",
            "P.5D",
            "P1.5S2D",
            "PT1S.123456789012",
        ] {
            assert!(parse_iso_duration(bad).is_err(), "`{bad}` must be refused");
        }
    }

    #[test]
    fn duration_display_round_trips() {
        for text in [
            "P1Y2M3W4DT5H6M7.8S",
            "P1D",
            "PT2H",
            "PT0.5S",
            "P1M-2D",
            "PT0S",
        ] {
            let d = parse_iso_duration(text).unwrap();
            let reparsed = parse_iso_duration(&d.to_string()).unwrap();
            assert_eq!(d, reparsed, "`{text}` → `{}` → reparse", d);
        }
    }
}
