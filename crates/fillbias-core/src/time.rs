//! UTC calendar helpers for file naming, without a date-time dependency.

/// Days since 1970-01-01 → (year, month 1..=12, day 1..=31), proleptic Gregorian.
/// Howard Hinnant's `civil_from_days` (public-domain algorithm).
pub fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// UTC broken-down time of a ns-since-epoch timestamp.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Utc {
    pub year: i64,
    pub month: u32,
    pub day: u32,
    pub hour: u32,
    pub minute: u32,
    pub second: u32,
}

impl Utc {
    pub fn from_ns(ns: i64) -> Utc {
        let secs = ns.div_euclid(1_000_000_000);
        let days = secs.div_euclid(86_400);
        let sod = secs.rem_euclid(86_400) as u32;
        let (year, month, day) = civil_from_days(days);
        Utc {
            year,
            month,
            day,
            hour: sod / 3600,
            minute: sod / 60 % 60,
            second: sod % 60,
        }
    }

    /// `YYYY-MM-DD`
    pub fn date(&self) -> String {
        format!("{:04}-{:02}-{:02}", self.year, self.month, self.day)
    }

    /// `YYYYMMDDTHHZ`
    pub fn hour_stamp(&self) -> String {
        format!(
            "{:04}{:02}{:02}T{:02}Z",
            self.year, self.month, self.day, self.hour
        )
    }

    /// `YYYYMMDDTHHMMSSZ`
    pub fn second_stamp(&self) -> String {
        format!(
            "{:04}{:02}{:02}T{:02}{:02}{:02}Z",
            self.year, self.month, self.day, self.hour, self.minute, self.second
        )
    }
}

/// Start of the UTC hour containing `ns`.
pub fn hour_floor_ns(ns: i64) -> i64 {
    const H: i64 = 3_600 * 1_000_000_000;
    ns.div_euclid(H) * H
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_dates() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(11_016), (2000, 2, 29));
        // 2026-12-15 is day 20802 (checked with Python datetime).
        assert_eq!(civil_from_days(20_802), (2026, 12, 15));
        let t = Utc::from_ns(1_797_330_264_914_424_000);
        assert_eq!(t.date(), "2026-12-15");
        assert_eq!(t.hour_stamp(), "20261215T10Z");
    }

    #[test]
    fn hour_floor() {
        let ns = 1_797_330_264_914_424_000;
        let f = hour_floor_ns(ns);
        assert_eq!(Utc::from_ns(f).hour, Utc::from_ns(ns).hour);
        assert_eq!(Utc::from_ns(f).minute, 0);
        assert!(ns - f < 3_600_000_000_000);
    }
}
