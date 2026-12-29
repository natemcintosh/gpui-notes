//! State of the calendar that `/date-picker` opens. `BlockView` renders it.

use std::ops::Range;

use chrono::{Datelike, Days, Months, NaiveDate};
use gpui::{ScrollDelta, SharedString};

/// Touchpad travel that turns one month.
const SCROLL_STEP_PX: f32 = 50.0;

/// Six weeks, enough for any month, so the calendar never changes height.
const GRID_DAYS: u64 = 42;

#[derive(Clone, Debug, PartialEq)]
pub struct DatePicker {
    /// The slash command that a picked day replaces.
    pub range: Range<usize>,
    /// The editor's text when the calendar opened.
    text: SharedString,
    /// First day of the month on show.
    month: NaiveDate,
    /// Touchpad travel not yet worth a month.
    scrolled: f32,
}

impl DatePicker {
    #[must_use]
    pub fn new(range: Range<usize>, text: SharedString, today: NaiveDate) -> Self {
        Self {
            range,
            text,
            month: today.with_day(1).unwrap_or(today),
            scrolled: 0.0,
        }
    }

    #[must_use]
    pub fn month(&self) -> NaiveDate {
        self.month
    }

    /// Whether the editor still has the text and caret the calendar opened
    /// over. Once either changes, `range` can't be trusted.
    #[must_use]
    pub fn still_applies(&self, text: &str, selection: &Range<usize>) -> bool {
        *self.text == *text && *selection == (self.range.end..self.range.end)
    }

    pub fn show_next_month(&mut self) {
        if let Some(month) = self.month.checked_add_months(Months::new(1)) {
            self.month = month;
        }
    }

    pub fn show_previous_month(&mut self) {
        if let Some(month) = self.month.checked_sub_months(Months::new(1)) {
            self.month = month;
        }
    }

    /// Scrolling down moves forward in time. A wheel notch is one month;
    /// touchpad travel adds up until it is worth one.
    pub fn scroll(&mut self, delta: ScrollDelta) {
        let travel = match delta {
            ScrollDelta::Lines(lines) => lines.y * SCROLL_STEP_PX,
            ScrollDelta::Pixels(pixels) => self.scrolled + f32::from(pixels.y),
        };
        if travel.abs() < SCROLL_STEP_PX {
            self.scrolled = travel;
            return;
        }
        self.scrolled = 0.0;
        if travel < 0.0 {
            self.show_next_month();
        } else {
            self.show_previous_month();
        }
    }

    /// The days of the grid, Sunday first, padded with the neighbouring
    /// months' days.
    pub fn days(&self) -> impl Iterator<Item = NaiveDate> {
        let lead = u64::from(self.month.weekday().num_days_from_sunday());
        let first = self.month - Days::new(lead);
        (0..GRID_DAYS).map(move |offset| first + Days::new(offset))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{point, px};

    fn day(y: i32, m: u32, d: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, d).unwrap()
    }

    fn picker(today: NaiveDate) -> DatePicker {
        DatePicker::new(0..1, "/".into(), today)
    }

    #[test]
    fn the_grid_starts_on_the_sunday_on_or_before_the_first() {
        let days: Vec<_> = picker(day(2027, 1, 15)).days().collect();
        assert_eq!(days.len(), 42);
        assert_eq!(days[0], day(2026, 12, 27));
        assert_eq!(days[5], day(2027, 1, 1));
        assert_eq!(days[41], day(2027, 2, 6));
    }

    #[test]
    fn wheel_notches_cross_the_year_in_both_directions() {
        let mut picker = picker(day(2026, 12, 29));
        picker.scroll(ScrollDelta::Lines(point(0.0, -3.0)));
        assert_eq!(picker.month(), day(2027, 1, 1));
        picker.scroll(ScrollDelta::Lines(point(0.0, 1.0)));
        assert_eq!(picker.month(), day(2026, 12, 1));
    }

    #[test]
    fn small_touchpad_movements_add_up() {
        let mut picker = picker(day(2026, 12, 29));
        let nudge = ScrollDelta::Pixels(point(px(0.0), px(-20.0)));
        picker.scroll(nudge);
        picker.scroll(nudge);
        assert_eq!(picker.month(), day(2026, 12, 1));
        picker.scroll(nudge);
        assert_eq!(picker.month(), day(2027, 1, 1));
    }
}
