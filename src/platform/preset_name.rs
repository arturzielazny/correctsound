//! The names CorrectSound gives the presets it writes into an EQ host, the same on every
//! platform.
//!
//! An installed preset is called `CS-07-261202-04-MinPhaseFIR-Natural`: the install's number,
//! the date (YYMMDD), the method's row in the app, then the method and the tuning. The host
//! lists installs in the order they were made, and the methods of one install in the app's
//! order. Listening, verifying and exporting write `CS-Listen-…`, `CS-Verify-…` and
//! `CS-Compare-…` presets with the row and the method, written over each time. Earlier
//! versions named their presets `CoSo-…`.

use chrono::NaiveDate;

const PREFIX: &str = "CS";
/// The prefix of earlier versions' presets.
const OLD_PREFIX: &str = "CoSo";
/// The presets written over each time, after [`PREFIX`].
const KINDS: [&str; 3] = ["Listen", "Verify", "Compare"];

/// The name of an installed preset: install `number`, `date`, the method's `row` in the app
/// (1 for the first method) and `tag`, the method and tuning (`MinPhaseFIR-Natural`).
#[must_use]
pub fn installed(number: u32, date: NaiveDate, row: usize, tag: &str) -> String {
    format!(
        "{PREFIX}-{number:02}-{}-{row:02}-{tag}",
        date.format("%y%m%d")
    )
}

/// The preset loaded while listening to `row` of the app (0 for no EQ): `CS-Listen-01-GentlePEQ`.
#[must_use]
pub fn listen(row: usize, tag: &str) -> String {
    format!("{PREFIX}-Listen-{row:02}-{tag}")
}

/// The preset loaded while verifying the method in `row`: `CS-Verify-04-MinPhaseFIR`.
#[must_use]
pub fn verify(row: usize, tag: &str) -> String {
    format!("{PREFIX}-Verify-{row:02}-{tag}")
}

/// The preset exporting writes for the method in `row`: `CS-Compare-01-GentlePEQ-Natural`.
#[must_use]
pub fn compare(row: usize, tag: &str) -> String {
    format!("{PREFIX}-Compare-{row:02}-{tag}")
}

/// The install number in an installed preset's name (`CS-07-261202-04-…` gives 7).
fn number(name: &str) -> Option<u32> {
    let mut parts = name.strip_prefix(PREFIX)?.strip_prefix('-')?.split('-');
    let (number, date, row) = (parts.next()?, parts.next()?, parts.next()?);
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    if number.len() < 2 || !digits(number) || date.len() != 6 || !digits(date) {
        return None;
    }
    if row.len() != 2 || !digits(row) {
        return None;
    }
    number.parse().ok()
}

/// The number the next install takes: one more than the highest among the presets `names`.
pub fn next_number<'a>(names: impl IntoIterator<Item = &'a str>) -> u32 {
    names.into_iter().filter_map(number).max().unwrap_or(0) + 1
}

/// Whether CorrectSound wrote the preset (or FIR filter file) called `name`: one named as
/// above, or by an earlier version (`CoSo-…`). A name of the user's that only looks similar,
/// such as `CS-Rock` or `CoSoMine`, is not.
#[must_use]
pub fn is_own(name: &str) -> bool {
    if name
        .strip_prefix(OLD_PREFIX)
        .is_some_and(|rest| rest.starts_with('-'))
        || number(name).is_some()
    {
        return true;
    }
    name.strip_prefix(PREFIX)
        .and_then(|rest| rest.strip_prefix('-'))
        .is_some_and(|rest| {
            KINDS
                .iter()
                .any(|kind| rest.strip_prefix(kind).is_some_and(|r| r.starts_with('-')))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn installed_names_sort_by_install_then_by_row() {
        let date = NaiveDate::from_ymd_opt(2026, 12, 2).expect("date");
        let name = installed(7, date, 4, "MinPhaseFIR-Natural");
        assert_eq!(name, "CS-07-261202-04-MinPhaseFIR-Natural");
        let mut names = vec![
            installed(10, date, 1, "GentlePEQ-Natural"),
            installed(9, date, 5, "MixedPhaseFIR-Natural"),
            installed(9, date, 2, "TightPEQ-Natural"),
        ];
        names.sort();
        assert_eq!(
            names,
            [
                "CS-09-261202-02-TightPEQ-Natural",
                "CS-09-261202-05-MixedPhaseFIR-Natural",
                "CS-10-261202-01-GentlePEQ-Natural"
            ]
        );
        assert_eq!(listen(0, "Raw"), "CS-Listen-00-Raw");
    }

    #[test]
    fn the_next_number_follows_the_highest_install() {
        assert_eq!(next_number([]), 1);
        assert_eq!(
            next_number([
                "CS-03-261201-01-GentlePEQ-Natural",
                "CS-12-261202-04-MinPhaseFIR-Natural",
                "CS-Listen-05-MixedPhaseFIR",
                "CoSo-041-01122026",
                "CS-99-Rock",
                "Music",
            ]),
            13
        );
    }

    #[test]
    fn only_correctsounds_own_names_are_its_own() {
        for own in [
            "CS-07-261202-04-MinPhaseFIR-Natural",
            "CS-100-270101-01-GentlePEQ-Natural",
            "CS-Listen-00-Raw",
            "CS-Verify-04-MinPhaseFIR",
            "CS-Compare-01-GentlePEQ-Natural",
            "CoSo-007-27112026",
            "CoSo-Listen-Raw",
        ] {
            assert!(is_own(own), "{own}");
        }
        for theirs in [
            "Music",
            "CS-Rock",
            "CS-7-261202-04-X",
            "CS-Listening-Room",
            "CSV-01-261202-01-X",
            "CoSoMine",
        ] {
            assert!(!is_own(theirs), "{theirs}");
        }
    }
}
