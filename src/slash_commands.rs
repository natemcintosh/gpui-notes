//! The `/` command menu: which commands exist, where typing one starts and
//! the text some of them insert.
//!
//! Pure, like `page_completion`, whose popup state lists the commands and the
//! languages `/code` offers. `BlockView` decides when a list is open and
//! carries out what is picked.

use std::ops::Range;

use chrono::{Days, NaiveDate};

use crate::outline;
use crate::page_completion::Trigger;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SlashCommand {
    Today,
    Tomorrow,
    Yesterday,
    DatePicker,
    Calc,
    Code,
}

/// What running a command does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    /// Link to that day's journal.
    Link(NaiveDate),
    PickDate,
    /// Insert a `calc` code fence.
    CalcBlock,
    /// Ask for a language, then insert a fence tagged with it.
    CodeBlock,
}

impl SlashCommand {
    /// Menu order.
    const ALL: [Self; 6] = [
        Self::Today,
        Self::Tomorrow,
        Self::Yesterday,
        Self::DatePicker,
        Self::Calc,
        Self::Code,
    ];

    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Today => "Today",
            Self::Tomorrow => "Tomorrow",
            Self::Yesterday => "Yesterday",
            Self::DatePicker => "Date Picker",
            Self::Calc => "Calc Block",
            Self::Code => "Code Block",
        }
    }

    /// What is typed after the `/` to find the command.
    fn name(self) -> &'static str {
        match self {
            Self::Today => "today",
            Self::Tomorrow => "tomorrow",
            Self::Yesterday => "yesterday",
            Self::DatePicker => "date-picker",
            Self::Calc => "calc",
            Self::Code => "code",
        }
    }

    #[must_use]
    pub fn action(self, today: NaiveDate) -> Action {
        // Past the calendar's ends there is no neighbouring day, so ask.
        let link = |date: Option<NaiveDate>| date.map_or(Action::PickDate, Action::Link);
        match self {
            Self::Today => Action::Link(today),
            Self::Tomorrow => link(today.checked_add_days(Days::new(1))),
            Self::Yesterday => link(today.checked_sub_days(Days::new(1))),
            Self::DatePicker => Action::PickDate,
            Self::Calc => Action::CalcBlock,
            Self::Code => Action::CodeBlock,
        }
    }
}

/// The fence tags `/code` suggests, most wanted first. Any other can be typed.
const LANGUAGES: [&str; 30] = [
    "python",
    "rust",
    "bash",
    "sql",
    "javascript",
    "json",
    "toml",
    "typescript",
    "yaml",
    "html",
    "css",
    "c",
    "cpp",
    "go",
    "java",
    "roc",
    "php",
    "r",
    "julia",
    "haskell",
    "lua",
    "ruby",
    "markdown",
    "diff",
    "dockerfile",
    "makefile",
    "nix",
    "zig",
    "swift",
    "kotlin",
];

/// The language typed so far into the list opened at `start`, while the text
/// up to `caret` could still be a fence tag.
#[must_use]
pub fn language_at(text: &str, start: usize, caret: usize) -> Option<Trigger> {
    let query = text.get(start..caret)?;
    query
        .chars()
        .all(|c| c.is_alphanumeric() || "+#-_.".contains(c))
        .then(|| Trigger {
            range: start..caret,
            query: query.to_string(),
        })
}

/// Up to `limit` suggested tags for `query`: an exact match, then prefix, then
/// substring matches. A tag that isn't suggested is offered as typed, after
/// them. An empty query leads with `""`, a fence without a language.
#[must_use]
pub fn languages(query: &str, limit: usize) -> Vec<&str> {
    if query.is_empty() {
        return std::iter::once("").chain(LANGUAGES).take(limit).collect();
    }
    let needle = query.to_lowercase();
    let mut tags: Vec<&str> = LANGUAGES
        .into_iter()
        .filter(|tag| tag.contains(&needle))
        .collect();
    tags.sort_by_key(|tag| (*tag != needle, !tag.starts_with(&needle)));
    tags.truncate(limit);
    if tags.first() != Some(&needle.as_str()) {
        tags.push(query);
    }
    tags
}

/// The edit that puts a code fence over part of a block's text.
#[derive(Debug, PartialEq, Eq)]
pub struct Fence {
    /// What to replace: the range asked for, widened over the spaces a line
    /// break would strand on either side.
    pub range: Range<usize>,
    pub text: String,
    /// Where in `text` the caret goes: the empty line between the fences.
    pub caret: usize,
}

/// A fence tagged `language` in place of `range`. It has to have its lines to
/// itself, so this breaks the line before and after it where there is text.
#[must_use]
pub fn fence(text: &str, range: &Range<usize>, language: &str) -> Fence {
    let spaces = [' ', '\t'];
    let before = text[..range.start].trim_end_matches(spaces);
    let after = text[range.end..].trim_start_matches(spaces);

    let mut fence = String::new();
    if !before.is_empty() && !before.ends_with('\n') {
        fence.push('\n');
    }
    fence.push_str("```");
    fence.push_str(language);
    fence.push('\n');
    let caret = fence.len();
    fence.push_str("\n```");
    if !after.is_empty() && !after.starts_with('\n') {
        fence.push('\n');
    }

    Fence {
        range: before.len()..text.len() - after.len(),
        text: fence,
        caret,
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
    use SlashCommand::{Calc, Code, DatePicker, Today, Tomorrow, Yesterday};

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
    #[case::everything("", &[Today, Tomorrow, Yesterday, DatePicker, Calc, Code])]
    #[case::prefix("to", &[Today, Tomorrow])]
    #[case::prefix_before_substring("d", &[DatePicker, Today, Yesterday, Code])]
    #[case::ignores_case("YES", &[Yesterday])]
    #[case::full_name("date-picker", &[DatePicker])]
    #[case::nothing("docs/notes", &[])]
    fn filtering(#[case] query: &str, #[case] expected: &[SlashCommand]) {
        assert_eq!(matching(query), expected);
    }

    #[test]
    fn relative_dates_cross_year_boundaries() {
        let day = |y, m, d| NaiveDate::from_ymd_opt(y, m, d).unwrap();
        assert_eq!(
            Tomorrow.action(day(2026, 12, 31)),
            Action::Link(day(2027, 1, 1))
        );
        assert_eq!(
            Yesterday.action(day(2027, 1, 1)),
            Action::Link(day(2026, 12, 31))
        );
    }

    #[rstest]
    #[case::empty("", &["", "python", "rust"])]
    #[case::prefix("py", &["python", "py"])]
    #[case::exact_first("c", &["c", "css", "cpp"])]
    #[case::ignores_case("Rust", &["rust"])]
    #[case::unlisted("elixir", &["elixir"])]
    fn language_suggestions(#[case] query: &str, #[case] expected: &[&str]) {
        assert_eq!(languages(query, 3), expected);
    }

    #[test]
    fn every_suggested_language_is_highlighted() {
        let plain: Vec<_> = LANGUAGES
            .into_iter()
            .filter(|tag| crate::syntax::highlight(tag, "x\n").is_none())
            .collect();
        assert_eq!(plain, Vec::<&str>::new());
    }

    /// `[` and `]` mark the range the fence replaces; `|` in the result is
    /// the caret.
    #[rstest]
    #[case::empty_block("[]", "```rust\n|\n```")]
    #[case::mid_line("see [/calc]", "see\n```rust\n|\n```")]
    #[case::own_line("a\n[x]\nb", "a\n```rust\n|\n```\nb")]
    #[case::text_after("[/calc] then more", "```rust\n|\n```\nthen more")]
    fn fences_get_their_own_lines(#[case] marked: &str, #[case] expected: &str) {
        let start = marked.find('[').expect("test case marks the range");
        let end = marked.find(']').expect("test case marks the range") - 1;
        let mut text = marked.replace(['[', ']'], "");

        let edit = fence(&text, &(start..end), "rust");
        let caret = edit.range.start + edit.caret;
        text.replace_range(edit.range, &edit.text);
        text.insert(caret, '|');

        assert_eq!(text, expected);
    }
}
