use jiff::Timestamp;

pub(super) struct Moment {
    pub(super) machine: String,
    pub(super) exact: String,
    pub(super) age: String,
}

impl Moment {
    pub(super) fn of(at: Timestamp, now: Timestamp) -> Self {
        Self {
            machine: at.strftime("%Y-%m-%dT%H:%M:%SZ").to_string(),
            exact: at.strftime("%Y-%m-%d %H:%M:%S UTC").to_string(),
            age: age(at, now),
        }
    }
}

fn age(at: Timestamp, now: Timestamp) -> String {
    let seconds = now.duration_since(at).as_secs().max(0);
    if seconds >= 86_400 {
        let days = seconds / 86_400;
        let unit = if days == 1 { "day" } else { "days" };
        return format!("{days} {unit} ago");
    }
    let (size, unit) = [(3_600, "h"), (60, "min")]
        .into_iter()
        .find(|(size, _)| seconds >= *size)
        .unwrap_or((1, "s"));
    format!("{} {unit} ago", seconds / size)
}

#[cfg(test)]
mod tests {
    use jiff::SignedDuration;

    use super::*;

    #[test]
    fn an_age_is_one_unit_rounded_down() {
        let at = Timestamp::UNIX_EPOCH;

        for (millis, shown) in [
            (-5_000, "0 s ago"),
            (0, "0 s ago"),
            (59_999, "59 s ago"),
            (60_000, "1 min ago"),
            (3_599_999, "59 min ago"),
            (3_600_000, "1 h ago"),
            (86_399_999, "23 h ago"),
            (86_400_000, "1 day ago"),
            (172_799_999, "1 day ago"),
            (172_800_000, "2 days ago"),
        ] {
            let now = at + SignedDuration::from_millis(millis);

            assert_eq!(age(at, now), shown, "{millis}");
        }
    }
}
