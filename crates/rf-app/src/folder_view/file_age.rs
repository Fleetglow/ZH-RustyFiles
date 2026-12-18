//! The short text of the heatmap's age column: how long ago an item last changed ("5 min", "3 h", "2 d", "6 mo", "1 y").

/// The label for an age in whole minutes. The units are the same in every language, so the column needs no texts of its own.
pub(super) fn label(minutes: u64) -> String {
    const HOUR: u64 = 60;
    const DAY: u64 = 24 * HOUR;
    const MONTH: u64 = 30 * DAY;
    const YEAR: u64 = 365 * DAY;
    match minutes {
        0 => "<1 min".into(),
        m if m < HOUR => format!("{m} min"),
        m if m < DAY => format!("{} h", m / HOUR),
        m if m < 2 * MONTH => format!("{} d", m / DAY),
        // (months up to two years: "1 y" would stand for anything from twelve to twenty-three months)
        m if m < 2 * YEAR => format!("{} mo", m / MONTH),
        m => format!("{} y", m / YEAR),
    }
}

#[cfg(test)]
mod tests {
    use super::label;

    #[test]
    fn the_label_changes_unit_at_the_boundaries() {
        assert_eq!(label(0), "<1 min");
        assert_eq!(label(59), "59 min");
        assert_eq!(label(60), "1 h");
        assert_eq!(label(24 * 60), "1 d");
        assert_eq!(label(59 * 24 * 60), "59 d");
        assert_eq!(label(60 * 24 * 60), "2 mo");
        assert_eq!(label(365 * 24 * 60), "12 mo");
        assert_eq!(label(2 * 365 * 24 * 60), "2 y");
    }
}
