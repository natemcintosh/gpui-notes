//! Journals mode: today's journal, then older ones beneath it, newest first,
//! loaded a few days at a time as the list scrolls (like Logseq's Journals
//! page).
//!
//! Each day is an `OutlineScope::Embedded` `OutlineView` over the journal's
//! `Page`, so blocks are edited in place and saved through the registry like
//! any other page, and ends with that day's linked references. Only dates
//! with a journal on disk are listed (plus today), so scrolling never creates
//! empty files for the days in between. When the date changes while the
//! list is shown, the new day is added on top, and journals that arrive from
//! another machine join it where they belong.

use std::io;
use std::time::Duration;

use chrono::NaiveDate;
use gpui::{
    div, point, px, AppContext, BorrowAppContext, Context, Entity, FontWeight, InteractiveElement,
    IntoElement, ParentElement, Pixels, Render, ScrollHandle, StatefulInteractiveElement, Styled,
    Subscription, Task, Window,
};

use crate::autoscroll::{self, RevealBounds};
use crate::errors;
use crate::journal;
use crate::outline_view::OutlineView;
use crate::page::Page;
use crate::registry::{CurrentPage, PageRegistry};
use crate::theme;

/// How many days each load adds to the bottom of the list.
pub const DAYS_PER_LOAD: usize = 3;

/// Load the next batch once less than this much content is left below the
/// viewport, so the next days are usually in place before they scroll in.
const LOAD_MORE_MARGIN: Pixels = px(600.);

/// Today's entry is at least this tall, leaving a large gap above yesterday
/// while today is still short.
const TODAY_MIN_HEIGHT: Pixels = px(400.);

/// How often to check whether the date has changed. Polling, rather than
/// sleeping until midnight, copes with suspend and clock changes.
const NEW_DAY_CHECK_INTERVAL: Duration = Duration::from_secs(60);

struct Day {
    date: NaiveDate,
    page: Entity<Page>,
    view: Entity<OutlineView>,
}

pub struct JournalsView {
    /// The date the list was built for; `None` until journals mode is first
    /// shown. Rebuilt when journals mode is re-entered on a later day.
    today: Option<NaiveDate>,
    days: Vec<Day>,
    /// Dates still to load, oldest first so `pop` yields the next (newer) one.
    pending: Vec<NaiveDate>,
    scroll: ScrollHandle,
    /// A load or re-check is queued; see `load_more_if_near_end`.
    check_scheduled: bool,
    _current_sub: Subscription,
    _new_day_check: Task<()>,
}

impl JournalsView {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let current_sub = cx.observe_global::<CurrentPage>(Self::refresh_if_shown);
        let new_day_check = cx.spawn(async move |this, cx| loop {
            cx.background_executor().timer(NEW_DAY_CHECK_INTERVAL).await;
            let shown = this.update(cx, |this, cx| this.add_new_day(journal::today(), cx));
            if shown.is_err() {
                break;
            }
        });
        let mut this = Self {
            today: None,
            days: Vec::new(),
            pending: Vec::new(),
            scroll: ScrollHandle::new(),
            check_scheduled: false,
            _current_sub: current_sub,
            _new_day_check: new_day_check,
        };
        this.refresh_if_shown(cx);
        this
    }

    /// Builds the list the first time journals mode is shown, and again if the
    /// date has rolled over since, so today is always on top. Otherwise the
    /// loaded days and scroll position are kept for back/forward.
    fn refresh_if_shown(&mut self, cx: &mut Context<Self>) {
        let today = journal::today();
        if !cx.global::<CurrentPage>().is_journals() || self.today == Some(today) {
            return;
        }
        self.today = Some(today);
        self.pending = Self::dates_on_disk(today, cx);
        self.pending.reverse();
        self.days.clear();
        self.scroll.set_offset(point(px(0.), px(0.)));
        self.load_more(cx);
    }

    /// Puts `today` on top if the date has rolled over while the list is
    /// shown. Unlike `refresh_if_shown`'s rebuild, this keeps the loaded days
    /// and their focus and scroll position, since the user may be mid-edit.
    /// Like any journal, the new day's file is only written once it has
    /// content (#71).
    fn add_new_day(&mut self, today: NaiveDate, cx: &mut Context<Self>) {
        let rolled_over = self.today.is_some_and(|shown| shown < today);
        if !rolled_over || !cx.global::<CurrentPage>().is_journals() {
            return;
        }
        self.today = Some(today);
        if let Some(day) = Self::open_day(today, cx) {
            self.days.insert(0, day);
            cx.notify();
        }
    }

    /// Adds journals that appeared on disk since the list was built, such as
    /// yesterday's arriving from another machine. Like `add_new_day`, this
    /// keeps the loaded days.
    pub fn add_outside_days(&mut self, cx: &mut Context<Self>) {
        let (Some(today), Some(oldest)) = (self.today, self.days.last().map(|day| day.date)) else {
            return;
        };
        let mut dates = Self::dates_on_disk(today, cx);
        let shown = dates.partition_point(|date| *date >= oldest);
        self.pending = dates.split_off(shown);
        self.pending.reverse();
        for date in dates {
            let at = self.days.partition_point(|day| day.date > date);
            if self.days.get(at).is_none_or(|day| day.date != date) {
                if let Some(day) = Self::open_day(date, cx) {
                    self.days.insert(at, day);
                }
            }
        }
        cx.notify();
    }

    /// The dates to list, newest first; see `journal::journal_dates_desc`.
    fn dates_on_disk(today: NaiveDate, cx: &mut Context<Self>) -> Vec<NaiveDate> {
        let on_disk = cx
            .global::<PageRegistry>()
            .list_journals()
            .unwrap_or_else(|err| {
                errors::report(format!("list journals failed: {err}"), cx);
                Vec::new()
            });
        journal::journal_dates_desc(on_disk, today)
    }

    fn load_more(&mut self, cx: &mut Context<Self>) {
        for _ in 0..DAYS_PER_LOAD {
            let Some(date) = self.pending.pop() else {
                break;
            };
            self.days.extend(Self::open_day(date, cx));
        }
        cx.notify();
    }

    /// Opens `date`'s journal as an entry of the list, reporting any error.
    fn open_day(date: NaiveDate, cx: &mut Context<Self>) -> Option<Day> {
        let page = cx.update_global::<PageRegistry, io::Result<Entity<Page>>>(|reg, cx| {
            reg.open_or_create_journal(date, cx)
        });
        match page {
            Ok(page) => {
                let view = cx.new(|cx| OutlineView::embedded(page.clone(), cx));
                Some(Day { date, page, view })
            }
            Err(err) => {
                errors::report(format!("open journal {date} failed: {err}"), cx);
                None
            }
        }
    }

    /// Queues the next batch once the bottom of the list nears the viewport.
    /// Called from `render`, which runs on every scroll (the scroll container
    /// notifies this view).
    fn load_more_if_near_end(&mut self, cx: &mut Context<Self>) {
        if self.pending.is_empty() || self.check_scheduled {
            return;
        }
        // The handle describes the last layout. Until that layout includes
        // every loaded day its extent is stale, so render again once this
        // frame is laid out; that is also what keeps loading while the days
        // fit on screen and there is nothing to scroll. A spawned task runs
        // after the current frame, unlike a deferred effect.
        let stale = self.scroll.children_count() != self.days.len();
        let near_end =
            !stale && self.scroll.max_offset().y + self.scroll.offset().y <= LOAD_MORE_MARGIN;
        if !stale && !near_end {
            return;
        }
        self.check_scheduled = true;
        cx.spawn(async move |this, cx| {
            this.update(cx, |this, cx| {
                this.check_scheduled = false;
                if near_end {
                    this.load_more(cx);
                } else {
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    /// Scrolls back to the top and focuses today's first block. Returns
    /// `false` if there was no day to focus.
    pub fn focus_today(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        // Focus is parked in the same update that switched to journals mode,
        // before the `CurrentPage` observer has built the list.
        self.refresh_if_shown(cx);
        self.scroll.set_offset(point(px(0.), px(0.)));
        let Some(today) = self.days.first() else {
            return false;
        };
        today
            .view
            .update(cx, |view, cx| view.focus_first_block(window, cx));
        true
    }

    /// The loaded journals, newest first.
    pub fn pages(&self) -> impl Iterator<Item = (NaiveDate, &Entity<Page>)> {
        self.days.iter().map(|day| (day.date, &day.page))
    }

    /// See `OutlineView::debug_focus_status`.
    #[must_use]
    pub fn debug_focus_status(
        &self,
        window: &Window,
        cx: &gpui::App,
    ) -> (&'static str, &'static str) {
        self.days
            .iter()
            .map(|day| day.view.read(cx).debug_focus_status(window, cx))
            .find(|(target, _)| *target != "none")
            .unwrap_or(("none", "no block"))
    }
}

impl Render for JournalsView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.load_more_if_near_end(cx);

        // A definite width (see `theme::content_width`): with a percentage
        // one, the next day was drawn over a long one's end, or long lines
        // ran off the screen unwrapped.
        let day_width = theme::content_width(window);

        // Each day is one direct child, which `load_more_if_near_end` relies
        // on when comparing the handle's child count to `days`.
        let mut list = div()
            .id("journals")
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .w_full()
            .overflow_y_scroll()
            .track_scroll(&self.scroll)
            .on_action(cx.listener(|this, action: &RevealBounds, _, cx| {
                if autoscroll::reveal(&this.scroll, action.bounds) {
                    cx.notify();
                }
            }));
        for (i, day) in self.days.iter().enumerate() {
            let title = div()
                .text_size(px(32.))
                .font_weight(FontWeight::BOLD)
                .text_color(theme::fg())
                .child(day.date.format("%Y-%m-%d").to_string());
            let date = day.date;
            let mut entry = div()
                .debug_selector(move || format!("journal-day-{date}"))
                .flex()
                .flex_col()
                .flex_none()
                .w(day_width)
                .mx_auto()
                .gap_3()
                .pb_8()
                .child(title)
                .child(day.view.clone());
            entry = if i == 0 {
                entry.min_h(TODAY_MIN_HEIGHT)
            } else {
                entry
                    .pt_8()
                    .border_t_1()
                    .border_color(theme::heading_rule())
            };
            list = list.child(entry);
        }
        list
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::errors::LastError;
    use crate::history::NavHistory;
    use crate::page_links::LinkIndex;
    use crate::store::NotesStore;
    use crate::{block_view, outline_view, text_input};
    use gpui::{size, TestAppContext};
    use tempfile::TempDir;

    /// A journals list over `root` with today's and yesterday's journals.
    fn journals_window(
        root: std::path::PathBuf,
        cx: &mut TestAppContext,
    ) -> (Entity<JournalsView>, &mut gpui::VisualTestContext) {
        let today = journal::today();
        cx.add_window_view(move |_window, cx| {
            text_input::bind_keys(cx);
            block_view::bind_keys(cx);
            outline_view::bind_keys(cx);
            let store = NotesStore::new(&root).unwrap();
            store.write_journal(today, "- today\n").unwrap();
            store
                .write_journal(today.pred_opt().unwrap(), "- yesterday\n")
                .unwrap();
            cx.set_global(LinkIndex::rebuild_from(&store).unwrap().0);
            cx.set_global(PageRegistry::new(store));
            let mut current = CurrentPage::default();
            current.show_journals();
            cx.set_global(current);
            cx.set_global(LastError::default());
            cx.set_global(NavHistory::default());
            JournalsView::new(cx)
        })
    }

    fn dates(view: &Entity<JournalsView>, cx: &mut gpui::VisualTestContext) -> Vec<NaiveDate> {
        cx.read(|cx| view.read(cx).pages().map(|(date, _)| date).collect())
    }

    #[gpui::test]
    fn a_new_day_goes_on_top_while_shown(cx: &mut TestAppContext) {
        let tmp = TempDir::new().unwrap();
        let today = journal::today();
        let tomorrow = today.succ_opt().unwrap();
        let (view, cx) = journals_window(tmp.path().to_path_buf(), cx);
        cx.run_until_parked();
        let today_view = cx.read(|cx| view.read(cx).days[0].view.clone());

        view.update(cx, |view, cx| view.add_new_day(tomorrow, cx));
        cx.run_until_parked();

        let yesterday = today.pred_opt().unwrap();
        assert_eq!(dates(&view, cx), vec![tomorrow, today, yesterday]);
        let kept = cx.read(|cx| view.read(cx).days[1].view == today_view);
        assert!(kept, "the loaded days are kept, not rebuilt");
        let new_day: &'static str = format!("journal-day-{tomorrow}").leak();
        let old_day: &'static str = format!("journal-day-{today}").leak();
        let new_top = cx.debug_bounds(new_day).expect("new day painted").top();
        let old_top = cx.debug_bounds(old_day).expect("old day painted").top();
        assert!(new_top < old_top, "the new day is drawn above the old one");
        let file = tmp
            .path()
            .join(format!("journals/{}.md", tomorrow.format("%Y_%m_%d")));
        assert!(!file.exists(), "the new day's file waits for content (#71)");
    }

    #[gpui::test]
    fn journals_added_outside_the_app_join_the_list_in_order(cx: &mut TestAppContext) {
        let tmp = TempDir::new().unwrap();
        let store = NotesStore::new(tmp.path()).unwrap();
        let today = journal::today();
        let days_ago = |n| today - chrono::Days::new(n);
        let (view, cx) = journals_window(tmp.path().to_path_buf(), cx);
        cx.run_until_parked();
        let today_view = cx.read(|cx| view.read(cx).days[0].view.clone());

        // Older than every loaded day, so it is left to load on scroll.
        store.write_journal(days_ago(3), "- older\n").unwrap();
        view.update(cx, JournalsView::add_outside_days);
        cx.run_until_parked();
        assert_eq!(dates(&view, cx), [today, days_ago(1), days_ago(3)]);

        store.write_journal(days_ago(2), "- between\n").unwrap();
        view.update(cx, JournalsView::add_outside_days);
        cx.run_until_parked();
        assert_eq!(
            dates(&view, cx),
            [today, days_ago(1), days_ago(2), days_ago(3)]
        );
        let kept = cx.read(|cx| view.read(cx).days[0].view == today_view);
        assert!(kept, "the loaded days are kept, not rebuilt");
    }

    #[gpui::test]
    fn a_new_day_waits_while_a_page_is_shown(cx: &mut TestAppContext) {
        let tmp = TempDir::new().unwrap();
        let today = journal::today();
        let (view, cx) = journals_window(tmp.path().to_path_buf(), cx);
        cx.run_until_parked();
        cx.update(|_, cx| cx.update_global::<CurrentPage, _>(|current, _| current.set(None)));

        view.update(cx, |view, cx| {
            view.add_new_day(today.succ_opt().unwrap(), cx);
        });

        assert_eq!(dates(&view, cx), vec![today, today.pred_opt().unwrap()]);
    }

    #[gpui::test]
    fn a_day_lists_references_to_it_from_another_day(cx: &mut TestAppContext) {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().to_path_buf();
        let today = journal::today();
        let yesterday = today.pred_opt().unwrap();
        let (_view, cx) = cx.add_window_view(move |_window, cx| {
            text_input::bind_keys(cx);
            block_view::bind_keys(cx);
            outline_view::bind_keys(cx);
            let store = NotesStore::new(&root).unwrap();
            store.write_journal(today, "- today\n").unwrap();
            store
                .write_journal(
                    yesterday,
                    &format!("- plan for [[{}]]\n", today.format("%Y-%m-%d")),
                )
                .unwrap();
            cx.set_global(LinkIndex::rebuild_from(&store).unwrap().0);
            cx.set_global(PageRegistry::new(store));
            let mut current = CurrentPage::default();
            current.show_journals();
            cx.set_global(current);
            cx.set_global(LastError::default());
            cx.set_global(NavHistory::default());
            JournalsView::new(cx)
        });
        cx.run_until_parked();
        let label = crate::source::source_label(&crate::source::NoteSource::Journal(yesterday));
        let reference: &'static str = format!("linked-ref-block-{label}-0").leak();
        let today_name: &'static str = format!("journal-day-{today}").leak();
        let day = cx.debug_bounds(today_name).expect("today painted");
        let row = cx
            .debug_bounds(reference)
            .expect("yesterday's reference is listed under today");
        assert!(
            day.contains(&row.origin),
            "the reference sits inside today's entry: day {day:?}, row {row:?}",
        );
    }

    #[gpui::test]
    fn a_long_day_pushes_the_next_day_below_it(cx: &mut TestAppContext) {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().to_path_buf();
        let today = journal::today();
        let yesterday = today.pred_opt().unwrap();
        // Taller than the viewport, with paragraphs that wrap: with a
        // percentage day width, each of them was counted as one line.
        let long = "lorem ipsum dolor sit amet ".repeat(20);
        let body: String = (0..40)
            .map(|i| format!("- line {i}\n"))
            .chain((0..5).map(|_| format!("- {long}\n")))
            .collect();
        let (view, cx) = cx.add_window_view(move |_window, cx| {
            text_input::bind_keys(cx);
            block_view::bind_keys(cx);
            outline_view::bind_keys(cx);
            let store = NotesStore::new(&root).unwrap();
            store.write_journal(today, &body).unwrap();
            store.write_journal(yesterday, "- short\n").unwrap();
            cx.set_global(LinkIndex::rebuild_from(&store).unwrap().0);
            cx.set_global(PageRegistry::new(store));
            let mut current = CurrentPage::default();
            current.show_journals();
            cx.set_global(current);
            cx.set_global(LastError::default());
            cx.set_global(NavHistory::default());
            JournalsView::new(cx)
        });
        cx.simulate_resize(size(px(1920.), px(1000.)));
        cx.run_until_parked();
        let (last_block, next_day) = cx.read(|cx| {
            let view = view.read(cx);
            let today = view.days[0].page.read(cx).outline();
            (today.roots.last().unwrap().id, view.days[1].date)
        });
        let block: &'static str = format!("block-view-{last_block:?}").leak();
        let day: &'static str = format!("journal-day-{next_day}").leak();
        let block_bottom = cx.debug_bounds(block).expect("block painted").bottom();
        let day_top = cx.debug_bounds(day).expect("day painted").top();
        let today_name: &'static str = format!("journal-day-{today}").leak();
        let day_left = cx.debug_bounds(today_name).expect("today painted").left();
        let first = cx.read(|cx| view.read(cx).days[0].page.read(cx).outline().roots[0].id);
        let first: &'static str = format!("block-view-{first:?}").leak();
        let block_left = cx.debug_bounds(first).expect("block painted").left();
        assert!(
            block_left - day_left < px(40.),
            "a top-level block starts at the day's left edge, not centred: \
             day at {day_left:?}, block at {block_left:?}",
        );
        assert!(
            day_top >= block_bottom,
            "next day starts at {day_top:?}, above today's last block ending at {block_bottom:?}",
        );
    }
}
