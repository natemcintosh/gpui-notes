//! The `/` command menu: which commands exist, where typing one starts and
//! the text some of them insert.
//!
//! Pure, like `page_completion`, whose popup state lists the commands and the
//! languages `/code` offers. `BlockView` decides when a list is open and
//! carries out what is picked.

use std::ops::Range;

use chrono::{Datelike, Days, NaiveDate, Weekday};

use crate::outline;
use crate::page_completion::Trigger;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SlashCommand {
    Today,
    Tomorrow,
    Yesterday,
    DatePicker,
    Time,
    Calc,
    Code,
    Style(BlockStyle),
    /// The next such day, a week away when today is one.
    Next(Weekday),
}

/// The markdown that restyles a whole block.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlockStyle {
    Quote,
    Heading1,
    Heading2,
    Heading3,
}

/// What running a command does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    /// Link to that day's journal.
    Link(NaiveDate),
    PickDate,
    /// Insert the time of day.
    Time,
    /// Insert a `calc` code fence.
    CalcBlock,
    /// Ask for a language, then insert a fence tagged with it.
    CodeBlock,
    Restyle(BlockStyle),
}

impl SlashCommand {
    /// Menu order.
    const ALL: [Self; 18] = [
        Self::Today,
        Self::Tomorrow,
        Self::Yesterday,
        Self::DatePicker,
        Self::Time,
        Self::Calc,
        Self::Code,
        Self::Style(BlockStyle::Quote),
        Self::Style(BlockStyle::Heading1),
        Self::Style(BlockStyle::Heading2),
        Self::Style(BlockStyle::Heading3),
        Self::Next(Weekday::Mon),
        Self::Next(Weekday::Tue),
        Self::Next(Weekday::Wed),
        Self::Next(Weekday::Thu),
        Self::Next(Weekday::Fri),
        Self::Next(Weekday::Sat),
        Self::Next(Weekday::Sun),
    ];

    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Today => "Today",
            Self::Tomorrow => "Tomorrow",
            Self::Yesterday => "Yesterday",
            Self::DatePicker => "Date Picker",
            Self::Time => "Time",
            Self::Calc => "Calc Block",
            Self::Code => "Code Block",
            Self::Style(BlockStyle::Quote) => "Quote",
            Self::Style(BlockStyle::Heading1) => "Heading 1",
            Self::Style(BlockStyle::Heading2) => "Heading 2",
            Self::Style(BlockStyle::Heading3) => "Heading 3",
            Self::Next(Weekday::Mon) => "Monday",
            Self::Next(Weekday::Tue) => "Tuesday",
            Self::Next(Weekday::Wed) => "Wednesday",
            Self::Next(Weekday::Thu) => "Thursday",
            Self::Next(Weekday::Fri) => "Friday",
            Self::Next(Weekday::Sat) => "Saturday",
            Self::Next(Weekday::Sun) => "Sunday",
        }
    }

    /// What is typed after the `/` to find the command.
    fn name(self) -> &'static str {
        match self {
            Self::Today => "today",
            Self::Tomorrow => "tomorrow",
            Self::Yesterday => "yesterday",
            Self::DatePicker => "date-picker",
            Self::Time => "time",
            Self::Calc => "calc",
            Self::Code => "code",
            Self::Style(BlockStyle::Quote) => "quote",
            Self::Style(BlockStyle::Heading1) => "h1",
            Self::Style(BlockStyle::Heading2) => "h2",
            Self::Style(BlockStyle::Heading3) => "h3",
            Self::Next(Weekday::Mon) => "monday",
            Self::Next(Weekday::Tue) => "tuesday",
            Self::Next(Weekday::Wed) => "wednesday",
            Self::Next(Weekday::Thu) => "thursday",
            Self::Next(Weekday::Fri) => "friday",
            Self::Next(Weekday::Sat) => "saturday",
            Self::Next(Weekday::Sun) => "sunday",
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
            Self::Time => Action::Time,
            Self::Calc => Action::CalcBlock,
            Self::Code => Action::CodeBlock,
            Self::Style(style) => Action::Restyle(style),
            Self::Next(weekday) => {
                let from = today.weekday().num_days_from_monday();
                let ahead = (weekday.num_days_from_monday() + 6 - from) % 7 + 1;
                link(today.checked_add_days(Days::new(ahead.into())))
            }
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

/// The suggested tags for `query`: an exact match, then prefix, then substring
/// matches. A tag that isn't suggested is offered as typed, after them. An
/// empty query leads with `""`, a fence without a language.
#[must_use]
pub fn languages(query: &str) -> Vec<&str> {
    if query.is_empty() {
        return std::iter::once("").chain(LANGUAGES).collect();
    }
    let needle = query.to_lowercase();
    let mut tags: Vec<&str> = LANGUAGES
        .into_iter()
        .filter(|tag| tag.contains(&needle))
        .collect();
    tags.sort_by_key(|tag| (*tag != needle, !tag.starts_with(&needle)));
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

/// `text` with the command at `command` taken out and `style` applied to the
/// block, and where the caret then goes: where the command was.
///
/// A heading is one line, the first; a quote is every line. Property lines
/// (`key:: value`) stay as they are, or they would stop being properties.
#[must_use]
pub fn restyle(text: &str, command: &Range<usize>, style: BlockStyle) -> (String, usize) {
    let spaces = [' ', '\t'];
    let before = text[..command.start].trim_end_matches(spaces);
    let after = text[command.end..].trim_start_matches(spaces);
    // Keep the words on either side of the command apart.
    let at_edge =
        before.is_empty() || before.ends_with('\n') || after.is_empty() || after.starts_with('\n');
    let gap = if at_edge { "" } else { " " };
    let caret = before.len();
    let text = format!("{before}{gap}{after}");

    let mut styled = String::new();
    let mut new_caret = 0;
    let mut line_start = 0;
    let mut heading_placed = false;
    for line in text.split('\n') {
        let (marker, removed) = if is_property(line) {
            ("", 0)
        } else if let Some(marker) = heading_marker(style) {
            // Only the first line, and never one that opens a code fence.
            if std::mem::replace(&mut heading_placed, true) || line.starts_with("```") {
                ("", 0)
            } else {
                (marker, heading_prefix_len(line))
            }
        } else if line.starts_with('>') {
            ("", 0)
        } else {
            ("> ", 0)
        };
        if !styled.is_empty() || line_start > 0 {
            styled.push('\n');
        }
        if (line_start..=line_start + line.len()).contains(&caret) {
            new_caret = styled.len() + marker.len() + (caret - line_start).saturating_sub(removed);
        }
        styled.push_str(marker);
        styled.push_str(&line[removed..]);
        line_start += line.len() + 1;
    }
    (styled, new_caret)
}

fn heading_marker(style: BlockStyle) -> Option<&'static str> {
    match style {
        BlockStyle::Heading1 => Some("# "),
        BlockStyle::Heading2 => Some("## "),
        BlockStyle::Heading3 => Some("### "),
        BlockStyle::Quote => None,
    }
}

/// The length of the heading marker `line` already starts with.
fn heading_prefix_len(line: &str) -> usize {
    let rest = line.trim_start_matches('#');
    let hashes = line.len() - rest.len();
    match rest.strip_prefix(' ') {
        Some(_) if hashes > 0 => hashes + 1,
        None if rest.is_empty() => hashes,
        _ => 0,
    }
}

fn is_property(line: &str) -> bool {
    line.split_once("::").is_some_and(|(key, value)| {
        !key.is_empty()
            && key
                .chars()
                .all(|c| c.is_alphanumeric() || "-_.".contains(c))
            && (value.is_empty() || value.starts_with(' '))
    })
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
    use BlockStyle::{Heading1, Heading2, Heading3, Quote};
    use SlashCommand::{Calc, Code, DatePicker, Next, Style, Time, Today, Tomorrow, Yesterday};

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
    #[case::everything("", &SlashCommand::ALL)]
    #[case::prefix("to", &[Today, Tomorrow])]
    #[case::prefix_before_substring("t", &[
        Today,
        Tomorrow,
        Time,
        Next(Weekday::Tue),
        Next(Weekday::Thu),
        Yesterday,
        DatePicker,
        Style(Quote),
        Next(Weekday::Sat),
    ])]
    #[case::headings("h", &[
        Style(Heading1),
        Style(Heading2),
        Style(Heading3),
        Next(Weekday::Thu),
    ])]
    #[case::weekday("fr", &[Next(Weekday::Fri)])]
    #[case::prefixes_first("c", &[Calc, Code, DatePicker])]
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
    #[case::prefix("py", &["python", "py"])]
    #[case::exact_first("c", &["c", "css", "cpp", "javascript", "typescript", "roc", "dockerfile"])]
    #[case::ignores_case("Rust", &["rust"])]
    #[case::unlisted("elixir", &["elixir"])]
    fn language_suggestions(#[case] query: &str, #[case] expected: &[&str]) {
        assert_eq!(languages(query), expected);
    }

    #[test]
    fn an_empty_query_lists_every_language_after_none() {
        let tags = languages("");
        assert_eq!(tags.len(), LANGUAGES.len() + 1);
        assert_eq!(tags[..3], ["", "python", "rust"]);
    }

    /// 2026-12-29 is a Tuesday.
    #[rstest]
    #[case::tomorrow(Weekday::Wed, (2026, 12, 30))]
    #[case::into_next_year(Weekday::Fri, (2027, 1, 1))]
    #[case::six_days_off(Weekday::Mon, (2027, 1, 4))]
    #[case::same_day_is_a_week_off(Weekday::Tue, (2027, 1, 5))]
    fn weekdays_link_to_the_next_one(#[case] weekday: Weekday, #[case] (y, m, d): (i32, u32, u32)) {
        let day = |y, m, d| NaiveDate::from_ymd_opt(y, m, d).unwrap();
        assert_eq!(
            Next(weekday).action(day(2026, 12, 29)),
            Action::Link(day(y, m, d))
        );
    }

    #[test]
    fn every_suggested_language_is_highlighted() {
        let plain: Vec<_> = LANGUAGES
            .into_iter()
            .filter(|tag| crate::syntax::highlight(tag, "x\n").is_none())
            .collect();
        assert_eq!(plain, Vec::<&str>::new());
    }

    /// `[` and `]` mark the command; `|` in the result is the caret.
    #[rstest]
    #[case::empty_block("[/h1]", Heading1, "# |")]
    #[case::after_title("Title [/h2]", Heading2, "## Title|")]
    #[case::before_title("[/h3] Title", Heading3, "### |Title")]
    #[case::mid_line("a [/h1] b", Heading1, "# a| b")]
    #[case::changes_level("## Title [/h1]", Heading1, "# Title|")]
    #[case::only_first_line("one\ntwo [/h1]", Heading1, "# one\ntwo|")]
    #[case::hash_tag_kept("#tag [/h1]", Heading1, "# #tag|")]
    #[case::not_a_fence("```\nx\n```\n[/h1]", Heading1, "```\nx\n```\n|")]
    #[case::quote_empty("[/quote]", Quote, "> |")]
    #[case::quote_all_lines("one\ntwo [/quote]", Quote, "> one\n> two|")]
    #[case::already_quoted("> one [/quote]", Quote, "> one|")]
    #[case::keeps_properties("one [/quote]\ncollapsed:: true", Quote, "> one|\ncollapsed:: true")]
    fn styles_apply_to_the_block(
        #[case] marked: &str,
        #[case] style: BlockStyle,
        #[case] expected: &str,
    ) {
        let start = marked.find("[/").expect("test case marks the command");
        let end = start + marked[start..].find(']').expect("closed mark") - 1;
        let text = format!(
            "{}{}{}",
            &marked[..start],
            &marked[start + 1..=end],
            &marked[end + 2..]
        );

        let (mut styled, caret) = restyle(&text, &(start..end), style);
        styled.insert(caret, '|');

        assert_eq!(styled, expected);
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
