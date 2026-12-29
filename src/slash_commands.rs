//! The `/` command menu: which commands exist and where typing one starts.
//!
//! Pure, like `page_completion`, whose popup state lists the commands.
//! `BlockView` decides when the menu is open and carries a command out.

use chrono::{Days, NaiveDate};

use crate::outline;
use crate::page_completion::Trigger;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SlashCommand {
    Today,
    Tomorrow,
    Yesterday,
    DatePicker,
}

impl SlashCommand {
    /// Menu order.
    const ALL: [Self; 4] = [
        Self::Today,
        Self::Tomorrow,
        Self::Yesterday,
        Self::DatePicker,
    ];

    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Today => "Today",
            Self::Tomorrow => "Tomorrow",
            Self::Yesterday => "Yesterday",
            Self::DatePicker => "Date Picker",
        }
    }

    /// What is typed after the `/` to find the command.
    fn name(self) -> &'static str {
        match self {
            Self::Today => "today",
            Self::Tomorrow => "tomorrow",
            Self::Yesterday => "yesterday",
            Self::DatePicker => "date-picker",
        }
    }

    /// The day this command links to, or `None` for the one that asks.
    #[must_use]
    pub fn date(self, today: NaiveDate) -> Option<NaiveDate> {
        match self {
            Self::Today => Some(today),
            Self::Tomorrow => today.checked_add_days(Days::new(1)),
            Self::Yesterday => today.checked_sub_days(Days::new(1)),
            Self::DatePicker => None,
        }
    }
}

/// The `/query` ending at `caret`. The `/` must start the text or follow
/// whitespace, which leaves URLs and paths alone. Code fences have none.
#[must_use]
pub fn trigger_at(text: &str, caret: usize) -> Option<Trigger> {
    let before = text.get(..caret)?;
    let start = before
        .char_indices()
        .rfind(|(_, c)| c.is_whitespace())
        .map_or(0, |(at, c)| at + c.len_utf8());
    let query = before[start..].strip_prefix('/')?;
    if outline::has_open_fence(&before[..start]) {
        return None;
    }
    Some(Trigger {
        range: start..caret,
        query: query.to_string(),
    })
}

/// Commands matching `query`: prefix matches first, then substring matches,
/// ignoring case.
#[must_use]
pub fn matching(query: &str) -> Vec<SlashCommand> {
    let needle = query.to_lowercase();
    let (mut prefixed, contained): (Vec<_>, Vec<_>) = SlashCommand::ALL
        .into_iter()
        .filter(|command| command.name().contains(&needle))
        .partition(|command| command.name().starts_with(&needle));
    prefixed.extend(contained);
    prefixed
}

#[cfg(test)]
mod tests {
    use super::*;
    use rstest::rstest;
    use SlashCommand::{DatePicker, Today, Tomorrow, Yesterday};

    /// `|` marks the caret; it is stripped before scanning.
    #[rstest]
    #[case::block_start("/tod|", Some((0, "tod")))]
    #[case::after_space("Follow up /|", Some((10, "")))]
    #[case::after_newline("a\n/to|", Some((2, "to")))]
    #[case::path("docs/notes|", None)]
    #[case::url("https://|", None)]
    #[case::space_after_slash("and / or|", None)]
    #[case::inside_fence("```\ncd /|", None)]
    #[case::after_fence("```\nx\n```\n/|", Some((10, "")))]
    fn trigger_scanning(#[case] marked: &str, #[case] expected: Option<(usize, &str)>) {
        let caret = marked.find('|').expect("test case marks the caret");
        let found = trigger_at(&marked.replace('|', ""), caret);
        assert_eq!(
            found
                .as_ref()
                .map(|trigger| (trigger.range.start, trigger.query.as_str())),
            expected,
        );
    }

    #[rstest]
    #[case::everything("", &[Today, Tomorrow, Yesterday, DatePicker])]
    #[case::prefix("to", &[Today, Tomorrow])]
    #[case::prefix_before_substring("d", &[DatePicker, Today, Yesterday])]
    #[case::ignores_case("YES", &[Yesterday])]
    #[case::full_name("date-picker", &[DatePicker])]
    #[case::nothing("docs/notes", &[])]
    fn filtering(#[case] query: &str, #[case] expected: &[SlashCommand]) {
        assert_eq!(matching(query), expected);
    }

    #[test]
    fn relative_dates_cross_year_boundaries() {
        let day = |y, m, d| NaiveDate::from_ymd_opt(y, m, d).unwrap();
        assert_eq!(Tomorrow.date(day(2026, 12, 31)), Some(day(2027, 1, 1)));
        assert_eq!(Yesterday.date(day(2027, 1, 1)), Some(day(2026, 12, 31)));
    }
}
