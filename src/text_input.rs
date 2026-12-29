// Ported and trimmed from `crates/gpui/examples/input.rs` in zed-industries/gpui
// at v0.3.0. When bumping gpui (see Cargo.toml), diff against that file
// first — the IME and Element APIs drift between releases.

use std::{ops::Range, rc::Rc};

use gpui::FontFallbacks;
use gpui::{
    actions, anchored, deferred, div, fill, point, prelude::*, px, relative, size, AnyElement, App,
    AvailableSpace, Bounds, ClipboardItem, Context, CursorStyle, ElementId, ElementInputHandler,
    Entity, EntityInputHandler, EventEmitter, FocusHandle, Focusable, GlobalElementId,
    InspectorElementId, KeyBinding, LayoutId, MouseButton, MouseDownEvent, MouseMoveEvent,
    MouseUpEvent, PaintQuad, Pixels, Point, SharedString, Style, TextAlign, TextRun,
    UTF16Selection, UnderlineStyle, Window, WrappedLine,
};
use unicode_segmentation::UnicodeSegmentation;

use crate::autocorrect::{self, Autocorrect};
use crate::spellcheck::SpellChecker;
use crate::{autoscroll, errors, theme};

actions!(
    text_input,
    [
        Backspace,
        DeleteWordLeft,
        Delete,
        Left,
        Right,
        SelectLeft,
        SelectRight,
        WordLeft,
        WordRight,
        SelectWordLeft,
        SelectWordRight,
        SelectAll,
        Home,
        End,
        SelectHome,
        SelectEnd,
        DocumentStart,
        DocumentEnd,
        SelectDocumentStart,
        SelectDocumentEnd,
        Paste,
        Cut,
        Copy,
        Submit,
        SubmitNow,
        Cancel,
        Bold,
        Italic,
        Link,
    ]
);

#[derive(Debug, Clone)]
pub enum TextInputEvent {
    Changed(SharedString),
    Submitted,
    /// `shift-enter`. The block editor breaks the line; single-line owners
    /// treat it like `Submitted`.
    SubmittedNow,
    Cancelled,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Selection {
    anchor: usize,
    head: usize,
}

impl Selection {
    fn collapsed(offset: usize) -> Self {
        Self {
            anchor: offset,
            head: offset,
        }
    }

    fn range(self) -> Range<usize> {
        self.anchor.min(self.head)..self.anchor.max(self.head)
    }

    fn is_empty(self) -> bool {
        self.anchor == self.head
    }

    fn is_reversed(self) -> bool {
        self.head < self.anchor
    }

    fn collapse(&mut self, offset: usize) {
        self.anchor = offset;
        self.head = offset;
    }

    fn extend_to(&mut self, offset: usize) {
        self.head = offset;
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum LayoutMode {
    SingleLine,
    SoftWrapped,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum CaretAffinity {
    /// A caret at a soft-wrap boundary is painted at the end of the row above.
    Upstream,
    /// A caret at a soft-wrap boundary is painted at the start of the row below.
    Downstream,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum VerticalDirection {
    Up,
    Down,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum VerticalMovementOutcome {
    Moved,
    Adjacent {
        direction: VerticalDirection,
        preferred_screen_x: Pixels,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PlacementRow {
    First,
    Last,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct PendingVerticalPlacement {
    row: PlacementRow,
    preferred_screen_x: Pixels,
}

impl PendingVerticalPlacement {
    #[must_use]
    pub(crate) fn for_navigation(direction: VerticalDirection, preferred_screen_x: Pixels) -> Self {
        let row = match direction {
            VerticalDirection::Up => PlacementRow::Last,
            VerticalDirection::Down => PlacementRow::First,
        };
        Self {
            row,
            preferred_screen_x,
        }
    }
}

/// One logical line of the buffer (the content split on `\n`), already
/// soft-wrapped into visual rows. Byte offsets and row indices in this struct's
/// methods are *local* to the line; `CachedLayout` maps them to buffer-wide
/// ones using `start` and `first_row`.
struct LineLayout {
    line: WrappedLine,
    /// Byte offset of this line's first character within the buffer.
    start: usize,
    /// Index of this line's first visual row among all rows in the buffer.
    first_row: usize,
}

impl LineLayout {
    fn row_count(&self) -> usize {
        self.line.wrap_boundaries().len() + 1
    }

    fn boundary_index(&self, boundary: usize) -> usize {
        let boundary = self.line.wrap_boundaries()[boundary];
        self.line.runs()[boundary.run_ix].glyphs[boundary.glyph_ix].index
    }

    fn row_start(&self, row: usize) -> usize {
        if row == 0 {
            0
        } else {
            self.boundary_index(row - 1)
        }
    }

    fn row_end(&self, row: usize) -> usize {
        if row + 1 == self.row_count() {
            self.line.len()
        } else {
            self.boundary_index(row)
        }
    }

    fn row_for_caret(&self, index: usize, affinity: CaretAffinity) -> usize {
        self.line
            .wrap_boundaries()
            .iter()
            .enumerate()
            .find_map(|(row, _)| {
                let boundary = self.boundary_index(row);
                if index < boundary || (index == boundary && affinity == CaretAffinity::Upstream) {
                    Some(row)
                } else {
                    None
                }
            })
            .unwrap_or_else(|| self.row_count() - 1)
    }

    fn x_for(&self, index: usize) -> Pixels {
        self.line.unwrapped_layout.x_for_index(index)
    }
}

struct CachedLayout {
    /// Never empty: `shape_text` always yields at least one logical line.
    lines: Vec<LineLayout>,
    line_height: Pixels,
}

impl CachedLayout {
    fn row_count(&self) -> usize {
        self.lines
            .last()
            .map_or(1, |line| line.first_row + line.row_count())
    }

    /// The logical line containing `offset`. A line owns the offsets from its
    /// start through its end inclusive; the `\n` byte itself belongs to no
    /// line, so the two are never ambiguous.
    fn line_for_offset(&self, offset: usize) -> &LineLayout {
        let ix = self
            .lines
            .partition_point(|line| line.start <= offset)
            .saturating_sub(1);
        &self.lines[ix]
    }

    fn line_for_row(&self, row: usize) -> &LineLayout {
        let ix = self
            .lines
            .partition_point(|line| line.first_row <= row)
            .saturating_sub(1);
        &self.lines[ix]
    }

    fn row_start(&self, row: usize) -> usize {
        let line = self.line_for_row(row);
        line.start + line.row_start(row - line.first_row)
    }

    fn row_end(&self, row: usize) -> usize {
        let line = self.line_for_row(row);
        line.start + line.row_end(row - line.first_row)
    }

    fn row_for_caret(&self, index: usize, affinity: CaretAffinity) -> usize {
        let line = self.line_for_offset(index);
        line.first_row + line.row_for_caret(index - line.start, affinity)
    }

    fn row_for_y(&self, y: Pixels) -> usize {
        let mut row = 0;
        while row + 1 < self.row_count() && y >= self.line_height * (row + 1) {
            row += 1;
        }
        row
    }

    fn position_for_caret(&self, index: usize, affinity: CaretAffinity) -> Point<Pixels> {
        let line = self.line_for_offset(index);
        let local = index - line.start;
        let row = line.row_for_caret(local, affinity);
        point(
            line.x_for(local) - line.x_for(line.row_start(row)),
            self.line_height * (line.first_row + row),
        )
    }

    fn caret_for_row_x(&self, row: usize, x: Pixels) -> (usize, CaretAffinity) {
        let row = row.min(self.row_count() - 1);
        let line = self.line_for_row(row);
        let local_row = row - line.first_row;
        let position = point(x, self.line_height * local_row + self.line_height / 2.);
        let index = line
            .line
            .closest_index_for_position(position, self.line_height)
            .unwrap_or_else(|index| index);
        let affinity = if local_row > 0 && index == line.row_start(local_row) {
            CaretAffinity::Downstream
        } else {
            CaretAffinity::Upstream
        };
        (line.start + index, affinity)
    }

    fn selection_quads(&self, selection: Range<usize>, bounds: Bounds<Pixels>) -> Vec<PaintQuad> {
        let mut quads = Vec::new();
        for row in 0..self.row_count() {
            let line = self.line_for_row(row);
            let row_start = self.row_start(row);
            let start = selection.start.max(row_start);
            let end = selection.end.min(self.row_end(row));
            if start >= end {
                continue;
            }
            let start_x = line.x_for(row_start - line.start);
            let selection_left = line.x_for(start - line.start) - start_x;
            let selection_right = line.x_for(end - line.start) - start_x;
            quads.push(fill(
                Bounds::from_corners(
                    point(
                        bounds.left() + selection_left,
                        bounds.top() + self.line_height * row,
                    ),
                    point(
                        bounds.left() + selection_right,
                        bounds.top() + self.line_height * (row + 1),
                    ),
                ),
                theme::input_selection(),
            ));
        }
        quads
    }
}

pub struct TextInput {
    focus_handle: FocusHandle,
    content: SharedString,
    placeholder: SharedString,
    selection: Selection,
    caret_affinity: CaretAffinity,
    preferred_screen_x: Option<Pixels>,
    pending_vertical_placement: Option<PendingVerticalPlacement>,
    layout_mode: LayoutMode,
    marked_range: Option<Range<usize>>,
    last_layout: Option<CachedLayout>,
    last_bounds: Option<Bounds<Pixels>>,
    is_selecting: bool,
    /// Markdown conveniences for the block editor: typing a bracket, quote,
    /// `*` or `~` over a selection wraps it (see `surround_pair`), typing a
    /// bracket or quote without one auto-closes it (`apply_auto_pair`), and
    /// `Bold`/`Italic` wrap it in `**`/`*`. Also turns on spell checking.
    markdown: bool,
    /// Misspelled byte ranges of `content`, recomputed in `render` only when
    /// the content or the `SpellChecker` generation in `misspelled_key`
    /// changes, since the whole window re-renders on every keystroke.
    misspelled: Vec<Range<usize>>,
    misspelled_key: Option<(SharedString, u64)>,
    spell_menu: Option<SpellMenu>,
    /// The caret offset and content the caret was last scrolled into view
    /// for. The caret is revealed only when one of them changes, so scrolling
    /// away with the wheel doesn't snap back.
    revealed: Option<(usize, SharedString)>,
}

/// The menu a right-click on a misspelled word opens: corrections, then
/// "Add to dictionary".
struct SpellMenu {
    word: SharedString,
    /// Where `word` is in `content`, for replacing it with a suggestion.
    range: Range<usize>,
    suggestions: Vec<SharedString>,
    position: Point<Pixels>,
}

impl EventEmitter<TextInputEvent> for TextInput {}

impl TextInput {
    pub fn new(cx: &mut Context<Self>, placeholder: impl Into<SharedString>) -> Self {
        Self::with_content(cx, placeholder, SharedString::default())
    }

    pub fn with_content(
        cx: &mut Context<Self>,
        placeholder: impl Into<SharedString>,
        content: impl Into<SharedString>,
    ) -> Self {
        Self::with_layout(cx, placeholder, content, LayoutMode::SingleLine)
    }

    pub(crate) fn with_wrapped_content(
        cx: &mut Context<Self>,
        placeholder: impl Into<SharedString>,
        content: impl Into<SharedString>,
    ) -> Self {
        let mut input = Self::with_layout(cx, placeholder, content, LayoutMode::SoftWrapped);
        input.markdown = true;
        input
    }

    fn with_layout(
        cx: &mut Context<Self>,
        placeholder: impl Into<SharedString>,
        content: impl Into<SharedString>,
        layout_mode: LayoutMode,
    ) -> Self {
        let content: SharedString = content.into();
        let end = content.len();
        Self {
            focus_handle: cx.focus_handle(),
            content,
            placeholder: placeholder.into(),
            selection: Selection::collapsed(end),
            caret_affinity: CaretAffinity::Upstream,
            preferred_screen_x: None,
            pending_vertical_placement: None,
            layout_mode,
            marked_range: None,
            last_layout: None,
            last_bounds: None,
            is_selecting: false,
            markdown: false,
            misspelled: Vec::new(),
            misspelled_key: None,
            spell_menu: None,
            revealed: None,
        }
    }

    #[must_use]
    pub fn content(&self) -> &SharedString {
        &self.content
    }

    #[must_use]
    pub fn selected_range(&self) -> Range<usize> {
        self.selection.range()
    }

    /// Selects `range`, with the caret at its end.
    pub(crate) fn select_range(&mut self, range: Range<usize>, cx: &mut Context<Self>) {
        self.move_to(range.start, cx);
        self.select_to(range.end, cx);
    }

    pub(crate) fn set_pending_vertical_placement(&mut self, placement: PendingVerticalPlacement) {
        self.preferred_screen_x = Some(placement.preferred_screen_x);
        self.pending_vertical_placement = Some(placement);
    }

    fn left(&mut self, _: &Left, _: &mut Window, cx: &mut Context<Self>) {
        self.move_to(character_left_target(&self.content, self.selection), cx);
    }

    fn right(&mut self, _: &Right, _: &mut Window, cx: &mut Context<Self>) {
        self.move_to(character_right_target(&self.content, self.selection), cx);
    }

    fn select_left(&mut self, _: &SelectLeft, _: &mut Window, cx: &mut Context<Self>) {
        self.select_to(
            previous_grapheme_boundary(&self.content, self.cursor_offset()),
            cx,
        );
    }

    fn select_right(&mut self, _: &SelectRight, _: &mut Window, cx: &mut Context<Self>) {
        self.select_to(
            next_grapheme_boundary(&self.content, self.cursor_offset()),
            cx,
        );
    }

    fn word_left(&mut self, _: &WordLeft, _: &mut Window, cx: &mut Context<Self>) {
        self.move_to(previous_word_start(&self.content, self.cursor_offset()), cx);
    }

    fn word_right(&mut self, _: &WordRight, _: &mut Window, cx: &mut Context<Self>) {
        self.move_to(next_word_end(&self.content, self.cursor_offset()), cx);
    }

    fn select_word_left(&mut self, _: &SelectWordLeft, _: &mut Window, cx: &mut Context<Self>) {
        self.select_to(previous_word_start(&self.content, self.cursor_offset()), cx);
    }

    fn select_word_right(&mut self, _: &SelectWordRight, _: &mut Window, cx: &mut Context<Self>) {
        self.select_to(next_word_end(&self.content, self.cursor_offset()), cx);
    }

    fn select_all(&mut self, _: &SelectAll, _: &mut Window, cx: &mut Context<Self>) {
        self.selection = Selection {
            anchor: 0,
            head: self.content.len(),
        };
        self.caret_affinity = CaretAffinity::Upstream;
        self.preferred_screen_x = None;
        self.pending_vertical_placement = None;
        cx.notify();
    }

    fn home(&mut self, _: &Home, _: &mut Window, cx: &mut Context<Self>) {
        self.move_to(line_start(&self.content, self.selection.head), cx);
    }

    fn end(&mut self, _: &End, _: &mut Window, cx: &mut Context<Self>) {
        self.move_to(line_end(&self.content, self.selection.head), cx);
    }

    fn select_home(&mut self, _: &SelectHome, _: &mut Window, cx: &mut Context<Self>) {
        self.select_to(line_start(&self.content, self.selection.head), cx);
    }

    fn select_end(&mut self, _: &SelectEnd, _: &mut Window, cx: &mut Context<Self>) {
        self.select_to(line_end(&self.content, self.selection.head), cx);
    }

    fn document_start(&mut self, _: &DocumentStart, _: &mut Window, cx: &mut Context<Self>) {
        self.move_to(0, cx);
    }

    fn document_end(&mut self, _: &DocumentEnd, _: &mut Window, cx: &mut Context<Self>) {
        self.move_to(self.content.len(), cx);
    }

    fn select_document_start(
        &mut self,
        _: &SelectDocumentStart,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.select_to(0, cx);
    }

    fn select_document_end(
        &mut self,
        _: &SelectDocumentEnd,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.select_to(self.content.len(), cx);
    }

    fn backspace(&mut self, _: &Backspace, window: &mut Window, cx: &mut Context<Self>) {
        let unpaired = (self.markdown && self.selection.is_empty())
            .then(|| apply_unpair_backspace(&self.content, self.selection.head))
            .flatten();
        let (new_content, new_selection) =
            unpaired.unwrap_or_else(|| apply_backspace(&self.content, self.selection.range()));
        if new_content.as_str() == self.content.as_ref() {
            window.play_system_bell();
            return;
        }
        self.apply_edit(new_content, new_selection, cx);
    }

    fn delete_word_left(
        &mut self,
        _: &DeleteWordLeft,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (new_content, new_selection) =
            apply_delete_word_left(&self.content, self.selection.range());
        if new_content.as_str() == self.content.as_ref() {
            window.play_system_bell();
            return;
        }
        self.apply_edit(new_content, new_selection, cx);
    }

    fn delete(&mut self, _: &Delete, window: &mut Window, cx: &mut Context<Self>) {
        let (new_content, new_selection) = apply_delete(&self.content, self.selection.range());
        if new_content.as_str() == self.content.as_ref() {
            window.play_system_bell();
            return;
        }
        self.apply_edit(new_content, new_selection, cx);
    }

    fn paste(&mut self, _: &Paste, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
            // Newlines are kept, as `insert_newline` would type them; CRLF
            // from a Windows clipboard would otherwise leave stray `\r`s.
            self.replace_text_in_range(None, &text.replace("\r\n", "\n"), window, cx);
        }
    }

    fn copy(&mut self, _: &Copy, _: &mut Window, cx: &mut Context<Self>) {
        let selected_range = self.selection.range();
        if !selected_range.is_empty() {
            cx.write_to_clipboard(ClipboardItem::new_string(
                self.content[selected_range].to_string(),
            ));
        }
    }

    fn cut(&mut self, _: &Cut, window: &mut Window, cx: &mut Context<Self>) {
        let selected_range = self.selection.range();
        if !selected_range.is_empty() {
            cx.write_to_clipboard(ClipboardItem::new_string(
                self.content[selected_range].to_string(),
            ));
            self.replace_text_in_range(None, "", window, cx);
        }
    }

    fn bold(&mut self, _: &Bold, _: &mut Window, cx: &mut Context<Self>) {
        self.toggle_emphasis(Emphasis::Bold, cx);
    }

    fn italic(&mut self, _: &Italic, _: &mut Window, cx: &mut Context<Self>) {
        self.toggle_emphasis(Emphasis::Italic, cx);
    }

    /// Makes the selection the label of a markdown link, with the caret where
    /// the URL goes. With no selection it goes where the label does.
    fn link(&mut self, _: &Link, _: &mut Window, cx: &mut Context<Self>) {
        let selected = self.selection.range();
        let caret = if selected.is_empty() {
            selected.start + "[".len()
        } else {
            selected.end + "[](".len()
        };
        let (content, _) = apply_surround(&self.content, selected, "[", "]()");
        self.apply_edit(content, caret..caret, cx);
    }

    fn toggle_emphasis(&mut self, emphasis: Emphasis, cx: &mut Context<Self>) {
        let (content, selection) =
            apply_toggle_emphasis(&self.content, self.selection.range(), emphasis);
        self.apply_edit(content, selection, cx);
    }

    /// Wraps the selection in `open`/`close`, keeping the original text
    /// selected so a second wrap nests (`*` twice makes `**bold**`). With no
    /// selection the caret lands between the pair.
    fn surround_selection(&mut self, open: &str, close: &str, cx: &mut Context<Self>) {
        let (content, selection) =
            apply_surround(&self.content, self.selection.range(), open, close);
        self.apply_edit(content, selection, cx);
    }

    /// Enter also finishes a word, so it corrects one before an empty
    /// selection first. The queued `Changed` reaches subscribers before
    /// `Submitted`, so the block editor splits the corrected text.
    fn submit(&mut self, _: &Submit, _: &mut Window, cx: &mut Context<Self>) {
        if self.markdown && self.selection.is_empty() {
            if let Some((content, caret)) = self.autocorrected(self.selection.head, "\n", cx) {
                self.apply_edit(content, caret..caret, cx);
            }
        }
        cx.emit(TextInputEvent::Submitted);
    }

    /// The content with the `Autocorrect` rule that ends at `caret` applied,
    /// and the caret after it, when typing `typed` there finishes a word.
    fn autocorrected(&self, caret: usize, typed: &str, cx: &App) -> Option<(String, usize)> {
        if !autocorrect::ends_word(typed) {
            return None;
        }
        cx.try_global::<Autocorrect>()?.apply(&self.content, caret)
    }

    #[allow(clippy::unused_self, clippy::needless_pass_by_ref_mut)]
    fn submit_now(&mut self, _: &SubmitNow, _: &mut Window, cx: &mut Context<Self>) {
        cx.emit(TextInputEvent::SubmittedNow);
    }

    /// Break the line at the caret. Owners that treat Enter as "extend this
    /// buffer" rather than "I'm done" call this from their `Submitted` handler.
    pub fn insert_newline(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.replace_text_in_range(None, "\n", window, cx);
    }

    /// Replaces `range` (byte offsets into `content`) with `text`, leaving the
    /// caret `caret_in_text` bytes into what was inserted. Goes through the
    /// same `apply_edit` path as typing, so subscribers see a normal `Changed`.
    ///
    /// The caret offset is what lets a caller insert a closing delimiter and
    /// stay in front of it — unlike the IME path, which always collapses to the
    /// end of the insertion.
    pub fn replace_range(
        &mut self,
        range: Range<usize>,
        text: &str,
        caret_in_text: usize,
        cx: &mut Context<Self>,
    ) {
        let caret = range.start + caret_in_text;
        let (content, _) = apply_replace(&self.content, range, text);
        self.apply_edit(content, caret..caret, cx);
    }

    #[allow(clippy::unused_self, clippy::needless_pass_by_ref_mut)]
    fn cancel(&mut self, _: &Cancel, _: &mut Window, cx: &mut Context<Self>) {
        cx.emit(TextInputEvent::Cancelled);
    }

    /// Replaces the entire buffer in a headless test. Goes through the same
    /// `apply_edit` path as real user edits, so subscribers receive a normal
    /// `Changed` event.
    #[cfg(test)]
    pub fn test_replace_all(&mut self, new_content: impl Into<String>, cx: &mut Context<Self>) {
        let content: String = new_content.into();
        let end = content.len();
        self.apply_edit(content, end..end, cx);
    }

    fn on_mouse_down(&mut self, event: &MouseDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.is_selecting = true;
        let (offset, affinity) = self.caret_for_mouse_position(event.position);
        if event.modifiers.shift {
            self.select_to_with_affinity(offset, affinity, cx);
        } else {
            self.move_to_with_affinity(offset, affinity, cx);
        }
    }

    fn on_right_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (offset, _) = self.caret_for_mouse_position(event.position);
        let Some(range) = self
            .misspelled
            .iter()
            .find(|word| word.contains(&offset) || word.end == offset)
            .cloned()
        else {
            return;
        };
        let word = &self.content[range.clone()];
        let suggestions = cx
            .try_global::<SpellChecker>()
            .map_or_default(|checker| checker.suggest(word));
        self.spell_menu = Some(SpellMenu {
            word: word.to_string().into(),
            range,
            suggestions: suggestions.into_iter().map(Into::into).collect(),
            position: event.position,
        });
        cx.notify();
    }

    /// Re-checks `content` if it or the dictionary changed since last time.
    fn refresh_misspelled(&mut self, cx: &App) {
        let Some(checker) = cx.try_global::<SpellChecker>().filter(|_| self.markdown) else {
            return;
        };
        let key = (self.content.clone(), checker.generation());
        if self.misspelled_key.as_ref() != Some(&key) {
            self.misspelled = checker.misspelled(&self.content);
            self.misspelled_key = Some(key);
        }
    }

    /// The misspelled words to underline: not the one at the caret, which
    /// may still be being typed, and none if the ranges are stale.
    fn spelling_underlines(&self) -> Vec<Range<usize>> {
        if self.misspelled_key.as_ref().map(|(c, _)| c) != Some(&self.content) {
            return Vec::new();
        }
        let cursor = self.cursor_offset();
        self.misspelled
            .iter()
            .filter(|word| !(word.start..=word.end).contains(&cursor))
            .cloned()
            .collect()
    }

    /// Replaces the menu's word with `suggestion`, unless the text under it
    /// changed while the menu was open.
    fn apply_suggestion(&mut self, suggestion: &str, cx: &mut Context<Self>) {
        let Some(menu) = self.spell_menu.take() else {
            return;
        };
        if self.content.get(menu.range.clone()) == Some(menu.word.as_ref()) {
            self.replace_range(menu.range, suggestion, suggestion.len(), cx);
        }
        cx.notify();
    }

    fn render_spell_menu(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let menu = self.spell_menu.as_ref()?;
        let word = menu.word.clone();
        let item = |id: SharedString| {
            div()
                .id(id.clone())
                .debug_selector(move || id.to_string())
                .cursor_pointer()
                .px_2()
                .py_0p5()
                .rounded_sm()
                .text_color(theme::header_fg())
                .hover(|s| s.bg(theme::row_hover()))
        };
        let suggestions = menu.suggestions.iter().enumerate().map(|(i, suggestion)| {
            let suggestion = suggestion.clone();
            item(format!("spell-menu-suggestion-{i}").into())
                .child(suggestion.clone())
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.apply_suggestion(&suggestion, cx);
                }))
        });
        let list = div()
            .id("spell-menu")
            .flex()
            .flex_col()
            .gap_0p5()
            .bg(theme::overlay_bg())
            .border_1()
            .border_color(theme::overlay_border())
            .rounded_md()
            .p_1()
            // Keep clicks on the menu from reaching the text under it.
            .occlude()
            .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                this.spell_menu = None;
                cx.notify();
            }))
            .children(suggestions)
            .when(!menu.suggestions.is_empty(), |el| {
                el.child(div().h(px(1.)).my_0p5().bg(theme::overlay_border()))
            })
            .child(
                item("spell-menu-add".into())
                    .child(format!("Add \u{201c}{word}\u{201d} to dictionary"))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.spell_menu = None;
                        let saved = cx.update_global::<SpellChecker, _>(|c, _| c.add_word(&word));
                        if let Err(e) = saved {
                            errors::report(
                                format!("couldn't save {word:?} to the dictionary: {e}"),
                                cx,
                            );
                        }
                        cx.notify();
                    })),
            );
        Some(
            deferred(
                anchored()
                    .position(menu.position)
                    .snap_to_window_with_margin(px(8.0))
                    .child(list),
            )
            .with_priority(1)
            .into_any_element(),
        )
    }

    fn on_mouse_up(&mut self, _: &MouseUpEvent, _: &mut Window, _: &mut Context<Self>) {
        self.is_selecting = false;
    }

    fn on_mouse_move(&mut self, event: &MouseMoveEvent, _: &mut Window, cx: &mut Context<Self>) {
        if self.is_selecting {
            let (offset, affinity) = self.caret_for_mouse_position(event.position);
            self.select_to_with_affinity(offset, affinity, cx);
        }
    }

    fn move_to(&mut self, offset: usize, cx: &mut Context<Self>) {
        self.move_to_with_affinity(offset, CaretAffinity::Upstream, cx);
    }

    fn move_to_with_affinity(
        &mut self,
        offset: usize,
        affinity: CaretAffinity,
        cx: &mut Context<Self>,
    ) {
        self.selection.collapse(offset);
        self.caret_affinity = affinity;
        self.preferred_screen_x = None;
        self.pending_vertical_placement = None;
        cx.notify();
    }

    fn cursor_offset(&self) -> usize {
        self.selection.head
    }

    fn select_to(&mut self, offset: usize, cx: &mut Context<Self>) {
        self.select_to_with_affinity(offset, CaretAffinity::Upstream, cx);
    }

    fn select_to_with_affinity(
        &mut self,
        offset: usize,
        affinity: CaretAffinity,
        cx: &mut Context<Self>,
    ) {
        self.selection.extend_to(offset);
        self.caret_affinity = affinity;
        self.preferred_screen_x = None;
        self.pending_vertical_placement = None;
        cx.notify();
    }

    fn caret_for_mouse_position(&self, position: Point<Pixels>) -> (usize, CaretAffinity) {
        if self.content.is_empty() {
            return (0, CaretAffinity::Upstream);
        }
        let (Some(bounds), Some(line)) = (self.last_bounds.as_ref(), self.last_layout.as_ref())
        else {
            return (0, CaretAffinity::Upstream);
        };
        if position.y < bounds.top() {
            return (0, CaretAffinity::Upstream);
        }
        if position.y > bounds.bottom() {
            return (self.content.len(), CaretAffinity::Upstream);
        }
        let row = line.row_for_y(position.y - bounds.top());
        line.caret_for_row_x(row, position.x - bounds.left())
    }

    pub(crate) fn move_vertical(
        &mut self,
        direction: VerticalDirection,
        cx: &mut Context<Self>,
    ) -> VerticalMovementOutcome {
        let Some(bounds) = self.last_bounds else {
            return VerticalMovementOutcome::Moved;
        };
        let Some(layout) = self.last_layout.as_ref() else {
            return VerticalMovementOutcome::Moved;
        };

        // Plain vertical movement always starts at the active head. Unlike
        // horizontal arrows, the selected edge is not chosen by direction.
        self.selection.collapse(self.selection.head);
        let current_position = layout.position_for_caret(self.selection.head, self.caret_affinity);
        let preferred_screen_x = self
            .preferred_screen_x
            .unwrap_or(bounds.left() + current_position.x);
        self.preferred_screen_x = Some(preferred_screen_x);

        let current_row = layout.row_for_caret(self.selection.head, self.caret_affinity);
        let target_row = match direction {
            VerticalDirection::Up => current_row.checked_sub(1),
            VerticalDirection::Down => {
                (current_row + 1 < layout.row_count()).then_some(current_row + 1)
            }
        };

        let Some(target_row) = target_row else {
            cx.notify();
            return VerticalMovementOutcome::Adjacent {
                direction,
                preferred_screen_x,
            };
        };

        let (offset, affinity) =
            layout.caret_for_row_x(target_row, preferred_screen_x - bounds.left());
        self.selection.collapse(offset);
        self.caret_affinity = affinity;
        cx.notify();
        VerticalMovementOutcome::Moved
    }

    /// Resolve a queued cross-block landing spot against the layout of the
    /// frame being drawn. Called from `prepaint`, before the caret quad is
    /// built: a freshly mounted editor starts with its caret at end-of-content,
    /// so applying this any later paints one frame at the wrong column.
    fn apply_pending_vertical_placement(&mut self, layout: &CachedLayout, bounds: Bounds<Pixels>) {
        let Some(placement) = self.pending_vertical_placement.take() else {
            return;
        };
        let row = match placement.row {
            PlacementRow::First => 0,
            PlacementRow::Last => layout.row_count() - 1,
        };
        let (offset, affinity) =
            layout.caret_for_row_x(row, placement.preferred_screen_x - bounds.left());
        self.selection.collapse(offset);
        self.caret_affinity = affinity;
        self.preferred_screen_x = Some(placement.preferred_screen_x);
    }

    fn apply_edit(
        &mut self,
        new_content: String,
        new_selection: Range<usize>,
        cx: &mut Context<Self>,
    ) {
        self.selection = Selection {
            anchor: new_selection.start,
            head: new_selection.end,
        };
        self.caret_affinity = CaretAffinity::Upstream;
        self.preferred_screen_x = None;
        self.pending_vertical_placement = None;
        self.marked_range = None;
        self.set_content_and_emit(new_content, cx);
        cx.notify();
    }

    fn set_content_and_emit(&mut self, new_content: String, cx: &mut Context<Self>) {
        let new_content: SharedString = new_content.into();
        if new_content != self.content {
            self.content = new_content.clone();
            cx.emit(TextInputEvent::Changed(new_content));
        }
    }

    fn offset_from_utf16(&self, offset: usize) -> usize {
        offset_from_utf16_in(&self.content, offset)
    }

    fn offset_to_utf16(&self, offset: usize) -> usize {
        let mut utf16 = 0;
        let mut utf8 = 0;
        for ch in self.content.chars() {
            if utf8 >= offset {
                break;
            }
            utf8 += ch.len_utf8();
            utf16 += ch.len_utf16();
        }
        utf16
    }

    fn range_to_utf16(&self, range: &Range<usize>) -> Range<usize> {
        self.offset_to_utf16(range.start)..self.offset_to_utf16(range.end)
    }

    fn range_from_utf16(&self, range_utf16: &Range<usize>) -> Range<usize> {
        self.offset_from_utf16(range_utf16.start)..self.offset_from_utf16(range_utf16.end)
    }
}

impl EntityInputHandler for TextInput {
    fn text_for_range(
        &mut self,
        range_utf16: Range<usize>,
        actual_range: &mut Option<Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<String> {
        let range = self.range_from_utf16(&range_utf16);
        actual_range.replace(self.range_to_utf16(&range));
        Some(self.content[range].to_string())
    }

    fn selected_text_range(
        &mut self,
        _: bool,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        let selected_range = self.selection.range();
        Some(UTF16Selection {
            range: self.range_to_utf16(&selected_range),
            reversed: self.selection.is_reversed(),
        })
    }

    fn marked_text_range(&self, _: &mut Window, _: &mut Context<Self>) -> Option<Range<usize>> {
        self.marked_range.as_ref().map(|r| self.range_to_utf16(r))
    }

    fn unmark_text(&mut self, _: &mut Window, _: &mut Context<Self>) {
        self.marked_range = None;
    }

    fn replace_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // A typed character arrives with no explicit range and no IME
        // composition in progress.
        let typed = self.markdown && range_utf16.is_none() && self.marked_range.is_none();
        if typed && !self.selection.is_empty() {
            if let Some((open, close)) = surround_pair(new_text) {
                self.surround_selection(open, close, cx);
                return;
            }
        }
        if typed && self.selection.is_empty() {
            // One edit for the correction and the character, so a closer
            // that is stepped over (`(teh|)` + `)`) still changes the text.
            let caret = self.selection.head;
            let corrected = self.autocorrected(caret, new_text, cx);
            let (content, caret) = corrected
                .as_ref()
                .map_or((self.content.as_ref(), caret), |(c, caret)| (c, *caret));
            let (content, selection) = apply_auto_pair(content, caret, new_text)
                .unwrap_or_else(|| apply_replace(content, caret..caret, new_text));
            self.apply_edit(content, selection, cx);
            return;
        }
        let range = range_utf16
            .as_ref()
            .map(|r| self.range_from_utf16(r))
            .or(self.marked_range.clone())
            .unwrap_or_else(|| self.selection.range());

        let (new_content, new_selection) = apply_replace(&self.content, range, new_text);
        self.apply_edit(new_content, new_selection, cx);
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        new_selected_range_utf16: Option<Range<usize>>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let range = range_utf16
            .as_ref()
            .map(|r| self.range_from_utf16(r))
            .or(self.marked_range.clone())
            .unwrap_or_else(|| self.selection.range());

        let new_content = format!(
            "{}{}{}",
            &self.content[..range.start],
            new_text,
            &self.content[range.end..]
        );
        self.marked_range =
            (!new_text.is_empty()).then(|| range.start..range.start + new_text.len());
        let cursor = new_selected_range_utf16.as_ref().map_or_else(
            || range.start + new_text.len(),
            |relative_range| range.start + offset_from_utf16_in(new_text, relative_range.end),
        );
        self.selection = Selection::collapsed(cursor);
        self.caret_affinity = CaretAffinity::Upstream;
        self.preferred_screen_x = None;
        self.pending_vertical_placement = None;
        self.set_content_and_emit(new_content, cx);
        cx.notify();
    }

    fn bounds_for_range(
        &mut self,
        range_utf16: Range<usize>,
        bounds: Bounds<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let last_layout = self.last_layout.as_ref()?;
        let range = self.range_from_utf16(&range_utf16);
        let (start_affinity, end_affinity) = if range.is_empty() {
            (self.caret_affinity, self.caret_affinity)
        } else {
            (CaretAffinity::Downstream, CaretAffinity::Upstream)
        };
        let start = last_layout.position_for_caret(range.start, start_affinity);
        let end = last_layout.position_for_caret(range.end, end_affinity);
        let top = bounds.top() + start.y;
        let bottom = bounds.top() + end.y + last_layout.line_height;
        if start.y == end.y {
            Some(Bounds::from_corners(
                point(bounds.left() + start.x, top),
                point(bounds.left() + end.x.max(start.x + px(2.)), bottom),
            ))
        } else {
            Some(Bounds::from_corners(
                point(bounds.left(), top),
                point(bounds.right(), bottom),
            ))
        }
    }

    fn character_index_for_point(
        &mut self,
        point: Point<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<usize> {
        let bounds = self.last_bounds?;
        let last_layout = self.last_layout.as_ref()?;
        let row = last_layout.row_for_y(point.y - bounds.top());
        let (utf8_index, _) = last_layout.caret_for_row_x(row, point.x - bounds.left());
        Some(self.offset_to_utf16(utf8_index))
    }
}

struct TextElement {
    input: Entity<TextInput>,
}

/// Everything needed to shape the text, carried from `request_layout` to
/// `prepaint`. Taffy calls the measure closure several times per frame at
/// different widths (min/max-content probes as well as the final one) and
/// may answer the final query from its cache, so the lines from whichever
/// call ran last can belong to the wrong width. `prepaint` therefore shapes
/// again at the width the element was actually given.
struct ShapeRequest {
    text: SharedString,
    runs: Vec<TextRun>,
    font_size: Pixels,
    line_height: Pixels,
    soft_wrap: bool,
}

impl ShapeRequest {
    /// One `WrappedLine` per `\n`-separated logical line, each independently
    /// soft-wrapped at `wrap_width`.
    fn shape(&self, wrap_width: Option<Pixels>, window: &Window) -> Vec<WrappedLine> {
        window
            .text_system()
            .shape_text(
                self.text.clone(),
                self.font_size,
                &self.runs,
                wrap_width,
                None,
            )
            .expect("text shaping should succeed")
            .into_iter()
            .collect()
    }
}

struct PrepaintState {
    layout: Option<CachedLayout>,
    cursor: Option<PaintQuad>,
    selection: Vec<PaintQuad>,
}

impl Element for TextElement {
    type RequestLayoutState = Rc<ShapeRequest>;
    type PrepaintState = PrepaintState;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let input = self.input.read(cx);
        let content = input.content.clone();
        let layout_mode = input.layout_mode;
        let marked_range = input.marked_range.clone();
        let style = window.text_style();
        let (display_text, text_color) = if content.is_empty() {
            (
                input.placeholder.clone(),
                theme::input_placeholder_fg().into(),
            )
        } else {
            (content, style.color)
        };

        // Attach platform emoji fonts as fallbacks so codepoints the primary
        // font can't render (e.g. 🦀) still paint, in case a parent element
        // hasn't already set them.
        let mut font = style.font();
        font.fallbacks = Some(emoji_font_fallbacks());
        let run = TextRun {
            len: display_text.len(),
            font,
            color: text_color,
            background_color: None,
            underline: None,
            strikethrough: None,
        };
        // The IME's composition underline wins over spelling.
        let underlines: Vec<(Range<usize>, UnderlineStyle)> =
            if let Some(marked_range) = marked_range {
                vec![(
                    marked_range,
                    UnderlineStyle {
                        color: Some(run.color),
                        thickness: px(1.0),
                        wavy: false,
                    },
                )]
            } else {
                input
                    .spelling_underlines()
                    .into_iter()
                    .map(|word| {
                        (
                            word,
                            UnderlineStyle {
                                color: Some(theme::spell_underline().into()),
                                thickness: px(1.0),
                                wavy: true,
                            },
                        )
                    })
                    .collect()
            };
        let runs = underlined_runs(&run, &underlines);

        let font_size = style.font_size.to_pixels(window.rem_size());
        let request = Rc::new(ShapeRequest {
            text: display_text,
            runs,
            font_size,
            line_height: window.line_height(),
            soft_wrap: layout_mode == LayoutMode::SoftWrapped,
        });
        let request_for_layout = request.clone();
        let mut style = Style::default();
        style.size.width = relative(1.).into();
        let layout_id = window.request_measured_layout(
            style,
            move |known_dimensions, available_space, window, _cx| {
                let request = &request_for_layout;
                let wrap_width = if request.soft_wrap {
                    known_dimensions.width.or(match available_space.width {
                        AvailableSpace::Definite(width) => Some(width),
                        _ => None,
                    })
                } else {
                    None
                };
                // The element is as wide as its widest line and as tall as all
                // of them stacked.
                request
                    .shape(wrap_width, window)
                    .iter()
                    .fold(size(px(0.), px(0.)), |acc, line| {
                        let line_size = line.size(request.line_height);
                        size(
                            acc.width.max(line_size.width),
                            acc.height + line_size.height,
                        )
                    })
            },
        );
        (layout_id, request)
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        request: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        let line_height = request.line_height;
        let shaped = request.shape(request.soft_wrap.then_some(bounds.size.width), window);
        let mut start = 0;
        let mut first_row = 0;
        let lines: Vec<LineLayout> = shaped
            .into_iter()
            .map(|line| {
                let laid_out = LineLayout {
                    line,
                    start,
                    first_row,
                };
                // `+ 1` skips the `\n` that separated this line from the next.
                start += laid_out.line.len() + 1;
                first_row += laid_out.row_count();
                laid_out
            })
            .collect();
        let layout = CachedLayout { lines, line_height };
        self.input.update(cx, |input, _| {
            input.apply_pending_vertical_placement(&layout, bounds);
        });
        let input = self.input.read(cx);
        let selected_range = input.selection.range();
        let cursor = input.cursor_offset();
        let cursor_pos = layout.position_for_caret(cursor, input.caret_affinity);
        let (selection, cursor) = if selected_range.is_empty() {
            (
                Vec::new(),
                Some(fill(
                    Bounds::new(bounds.origin + cursor_pos, size(px(2.), line_height)),
                    theme::input_cursor(),
                )),
            )
        } else {
            (layout.selection_quads(selected_range, bounds), None)
        };

        PrepaintState {
            layout: Some(layout),
            cursor,
            selection,
        }
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut Self::RequestLayoutState,
        prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let focus_handle = self.input.read(cx).focus_handle.clone();
        window.handle_input(
            &focus_handle,
            ElementInputHandler::new(bounds, self.input.clone()),
            cx,
        );
        for selection in prepaint.selection.drain(..) {
            window.paint_quad(selection);
        }
        let layout = prepaint.layout.take().unwrap();
        for line in &layout.lines {
            let origin = bounds.origin + point(px(0.), layout.line_height * line.first_row);
            line.line
                .paint(
                    origin,
                    layout.line_height,
                    TextAlign::Left,
                    Some(bounds),
                    window,
                    cx,
                )
                .unwrap();
        }

        let focused = focus_handle.is_focused(window);
        if focused {
            if let Some(cursor) = prepaint.cursor.take() {
                window.paint_quad(cursor);
            }
        }

        let reveal = self.input.update(cx, |input, _| {
            let key = (input.selection.head, input.content.clone());
            let reveal = (focused && input.revealed.as_ref() != Some(&key)).then(|| {
                input.revealed = Some(key);
                let caret = layout.position_for_caret(input.selection.head, input.caret_affinity);
                Bounds::new(bounds.origin + caret, size(px(2.), layout.line_height))
            });
            input.last_layout = Some(layout);
            input.last_bounds = Some(bounds);
            reveal
        });
        if let Some(caret) = reveal {
            autoscroll::request(caret, window, cx);
        }
    }
}

impl Render for TextInput {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.refresh_misspelled(cx);
        // A block editor swaps in place of the rendered markdown inside the
        // same `BlockView` wrapper, so it takes the view row's metrics: no
        // padding of its own and the ambient line height. Any extra inset
        // would shift the text sideways, wrap at a different width, and
        // reflow the outline vertically on every view↔edit crossing. Standalone
        // fields (the page picker) keep the roomier field metrics.
        let single_line = matches!(self.layout_mode, LayoutMode::SingleLine);
        div()
            .flex()
            .w_full()
            .key_context("TextInput")
            .track_focus(&self.focus_handle(cx))
            .cursor(CursorStyle::IBeam)
            .on_action(cx.listener(Self::backspace))
            .on_action(cx.listener(Self::delete_word_left))
            .on_action(cx.listener(Self::delete))
            .on_action(cx.listener(Self::left))
            .on_action(cx.listener(Self::right))
            .on_action(cx.listener(Self::select_left))
            .on_action(cx.listener(Self::select_right))
            .on_action(cx.listener(Self::word_left))
            .on_action(cx.listener(Self::word_right))
            .on_action(cx.listener(Self::select_word_left))
            .on_action(cx.listener(Self::select_word_right))
            .on_action(cx.listener(Self::select_all))
            .on_action(cx.listener(Self::home))
            .on_action(cx.listener(Self::end))
            .on_action(cx.listener(Self::select_home))
            .on_action(cx.listener(Self::select_end))
            .on_action(cx.listener(Self::document_start))
            .on_action(cx.listener(Self::document_end))
            .on_action(cx.listener(Self::select_document_start))
            .on_action(cx.listener(Self::select_document_end))
            .on_action(cx.listener(Self::paste))
            .on_action(cx.listener(Self::cut))
            .on_action(cx.listener(Self::copy))
            .on_action(cx.listener(Self::submit))
            .on_action(cx.listener(Self::submit_now))
            .on_action(cx.listener(Self::cancel))
            .when(self.markdown, |el| {
                el.on_action(cx.listener(Self::bold))
                    .on_action(cx.listener(Self::italic))
                    .on_action(cx.listener(Self::link))
                    .on_mouse_down(MouseButton::Right, cx.listener(Self::on_right_mouse_down))
            })
            .on_mouse_down(MouseButton::Left, cx.listener(Self::on_mouse_down))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_up_out(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_move(cx.listener(Self::on_mouse_move))
            .bg(theme::input_outer_bg())
            .text_color(theme::input_fg())
            .when(single_line, |el| el.line_height(px(28.)))
            .text_size(px(16.))
            .child(
                // Flex, not block: see the note on `BlockView`'s root.
                div()
                    .flex()
                    .flex_col()
                    .w_full()
                    .when(single_line, |el| el.min_h(px(28. + 4. * 2.)).p(px(4.)))
                    .bg(theme::input_bg())
                    .child(TextElement { input: cx.entity() }),
            )
            .children(self.render_spell_menu(cx))
    }
}

impl Focusable for TextInput {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl TextInput {
    /// The caret's rectangle in window coordinates, for anchoring a popup to
    /// it. `None` before the first paint, since the geometry comes from the
    /// layout cached during painting — which also means the value trails the
    /// buffer by one frame right after an edit.
    #[must_use]
    pub fn caret_bounds(&self) -> Option<Bounds<Pixels>> {
        let bounds = self.last_bounds?;
        let layout = self.last_layout.as_ref()?;
        let origin =
            bounds.origin + layout.position_for_caret(self.cursor_offset(), self.caret_affinity);
        Some(Bounds::new(origin, size(px(2.), layout.line_height)))
    }
}

#[cfg(test)]
impl TextInput {
    pub(crate) fn cursor_offset_for_test(&self) -> usize {
        self.cursor_offset()
    }

    pub(crate) fn visual_row_for_test(&self) -> Option<usize> {
        self.last_layout
            .as_ref()
            .map(|layout| layout.row_for_caret(self.cursor_offset(), self.caret_affinity))
    }

    pub(crate) fn visual_row_count_for_test(&self) -> Option<usize> {
        self.last_layout.as_ref().map(CachedLayout::row_count)
    }

    pub(crate) fn visual_row_width_for_test(&self, row: usize) -> Option<Pixels> {
        let layout = self.last_layout.as_ref()?;
        let line = layout.line_for_row(row);
        Some(
            line.x_for(layout.row_end(row) - line.start)
                - line.x_for(layout.row_start(row) - line.start),
        )
    }

    pub(crate) fn cursor_screen_position_for_test(&self) -> Option<Point<Pixels>> {
        self.caret_bounds().map(|bounds| bounds.origin)
    }

    pub(crate) fn layout_bounds_for_test(&self) -> Option<Bounds<Pixels>> {
        self.last_bounds
    }

    pub(crate) fn line_height_for_test(&self) -> Option<Pixels> {
        self.last_layout.as_ref().map(|layout| layout.line_height)
    }

    /// A window point over the character starting at `offset`.
    pub(crate) fn point_for_offset_for_test(&self, offset: usize) -> Option<Point<Pixels>> {
        let bounds = self.last_bounds?;
        let layout = self.last_layout.as_ref()?;
        Some(
            bounds.origin
                + layout.position_for_caret(offset, CaretAffinity::Downstream)
                + point(px(2.), layout.line_height / 2.),
        )
    }
}

/// Platform emoji fonts, ordered so the first installed one wins. GPUI
/// silently skips any family name that isn't present on the system.
#[must_use]
pub fn emoji_font_fallbacks() -> FontFallbacks {
    FontFallbacks::from_fonts(vec![
        "Apple Color Emoji".into(),
        "Noto Color Emoji".into(),
        "Segoe UI Emoji".into(),
    ])
}

/// Register the default keybindings on the `TextInput` context. Call once at
/// startup (see `main.rs`).
pub fn bind_keys(cx: &mut App) {
    // Register the primary native motions before their aliases so the
    // shortcut overlay presents the most familiar spelling first.
    cx.bind_keys([
        KeyBinding::new("left", Left, Some("TextInput")),
        KeyBinding::new("right", Right, Some("TextInput")),
        KeyBinding::new("shift-left", SelectLeft, Some("TextInput")),
        KeyBinding::new("shift-right", SelectRight, Some("TextInput")),
    ]);

    #[cfg(target_os = "macos")]
    cx.bind_keys([
        KeyBinding::new("alt-left", WordLeft, Some("TextInput")),
        KeyBinding::new("alt-right", WordRight, Some("TextInput")),
        KeyBinding::new("alt-shift-left", SelectWordLeft, Some("TextInput")),
        KeyBinding::new("alt-shift-right", SelectWordRight, Some("TextInput")),
        KeyBinding::new("cmd-left", Home, Some("TextInput")),
        KeyBinding::new("cmd-right", End, Some("TextInput")),
        KeyBinding::new("cmd-shift-left", SelectHome, Some("TextInput")),
        KeyBinding::new("cmd-shift-right", SelectEnd, Some("TextInput")),
    ]);

    #[cfg(not(target_os = "macos"))]
    cx.bind_keys([
        KeyBinding::new("ctrl-left", WordLeft, Some("TextInput")),
        KeyBinding::new("ctrl-right", WordRight, Some("TextInput")),
        KeyBinding::new("ctrl-shift-left", SelectWordLeft, Some("TextInput")),
        KeyBinding::new("ctrl-shift-right", SelectWordRight, Some("TextInput")),
        KeyBinding::new("home", Home, Some("TextInput")),
        KeyBinding::new("end", End, Some("TextInput")),
        KeyBinding::new("shift-home", SelectHome, Some("TextInput")),
        KeyBinding::new("shift-end", SelectEnd, Some("TextInput")),
    ]);

    #[cfg(target_os = "macos")]
    cx.bind_keys([
        KeyBinding::new("ctrl-b", Left, Some("TextInput")),
        KeyBinding::new("ctrl-f", Right, Some("TextInput")),
        KeyBinding::new("ctrl-shift-b", SelectLeft, Some("TextInput")),
        KeyBinding::new("ctrl-shift-f", SelectRight, Some("TextInput")),
        KeyBinding::new("ctrl-a", Home, Some("TextInput")),
        KeyBinding::new("ctrl-e", End, Some("TextInput")),
        KeyBinding::new("home", Home, Some("TextInput")),
        KeyBinding::new("end", End, Some("TextInput")),
        KeyBinding::new("cmd-up", DocumentStart, Some("TextInput")),
        KeyBinding::new("cmd-down", DocumentEnd, Some("TextInput")),
        KeyBinding::new("cmd-home", DocumentStart, Some("TextInput")),
        KeyBinding::new("cmd-end", DocumentEnd, Some("TextInput")),
        KeyBinding::new("ctrl-shift-a", SelectHome, Some("TextInput")),
        KeyBinding::new("ctrl-shift-e", SelectEnd, Some("TextInput")),
        KeyBinding::new("shift-home", SelectHome, Some("TextInput")),
        KeyBinding::new("shift-end", SelectEnd, Some("TextInput")),
        KeyBinding::new("cmd-shift-up", SelectDocumentStart, Some("TextInput")),
        KeyBinding::new("cmd-shift-down", SelectDocumentEnd, Some("TextInput")),
        KeyBinding::new("cmd-shift-home", SelectDocumentStart, Some("TextInput")),
        KeyBinding::new("cmd-shift-end", SelectDocumentEnd, Some("TextInput")),
    ]);

    #[cfg(not(target_os = "macos"))]
    cx.bind_keys([
        KeyBinding::new("ctrl-home", DocumentStart, Some("TextInput")),
        KeyBinding::new("ctrl-end", DocumentEnd, Some("TextInput")),
        KeyBinding::new("ctrl-shift-home", SelectDocumentStart, Some("TextInput")),
        KeyBinding::new("ctrl-shift-end", SelectDocumentEnd, Some("TextInput")),
    ]);

    cx.bind_keys([
        KeyBinding::new("backspace", Backspace, Some("TextInput")),
        KeyBinding::new("ctrl-backspace", DeleteWordLeft, Some("TextInput")),
        KeyBinding::new("alt-backspace", DeleteWordLeft, Some("TextInput")),
        KeyBinding::new("delete", Delete, Some("TextInput")),
        KeyBinding::new("enter", Submit, Some("TextInput")),
        KeyBinding::new("shift-enter", SubmitNow, Some("TextInput")),
        KeyBinding::new("escape", Cancel, Some("TextInput")),
        KeyBinding::new(crate::cmd!("a"), SelectAll, Some("TextInput")),
        KeyBinding::new(crate::cmd!("c"), Copy, Some("TextInput")),
        KeyBinding::new(crate::cmd!("v"), Paste, Some("TextInput")),
        KeyBinding::new(crate::cmd!("x"), Cut, Some("TextInput")),
        KeyBinding::new(crate::cmd!("b"), Bold, Some("TextInput")),
        KeyBinding::new(crate::cmd!("i"), Italic, Some("TextInput")),
        KeyBinding::new(crate::cmd!("k"), Link, Some("TextInput")),
    ]);
}

// --- Pure edit core -------------------------------------------------------
// The functions below operate purely on `(content, selection)` pairs, which
// lets us unit-test the edit semantics with no GPUI runtime. View methods
// above delegate to these; view-only concerns (system bell, IME marking,
// clipboard) stay in the methods.

/// Splits `run` (covering the whole text) so each of `underlines` — sorted,
/// non-overlapping byte ranges — gets its own underlined run.
fn underlined_runs(run: &TextRun, underlines: &[(Range<usize>, UnderlineStyle)]) -> Vec<TextRun> {
    let mut runs = Vec::new();
    let mut at = 0;
    for (range, underline) in underlines {
        runs.push(TextRun {
            len: range.start - at,
            ..run.clone()
        });
        runs.push(TextRun {
            len: range.len(),
            underline: Some(*underline),
            ..run.clone()
        });
        at = range.end;
    }
    runs.push(TextRun {
        len: run.len - at,
        ..run.clone()
    });
    runs.retain(|run| run.len > 0);
    runs
}

fn previous_grapheme_boundary(content: &str, offset: usize) -> usize {
    content
        .grapheme_indices(true)
        .rev()
        .find_map(|(index, _)| (index < offset).then_some(index))
        .unwrap_or(0)
}

fn next_grapheme_boundary(content: &str, offset: usize) -> usize {
    content
        .grapheme_indices(true)
        .find_map(|(index, _)| (index > offset).then_some(index))
        .unwrap_or(content.len())
}

/// Start of the hard line (`\n`-delimited) containing `offset`.
fn line_start(content: &str, offset: usize) -> usize {
    content[..offset].rfind('\n').map_or(0, |i| i + 1)
}

/// End of the hard line containing `offset`, before its `\n`.
fn line_end(content: &str, offset: usize) -> usize {
    content[offset..]
        .find('\n')
        .map_or(content.len(), |i| offset + i)
}

fn character_left_target(content: &str, selection: Selection) -> usize {
    if selection.is_empty() {
        previous_grapheme_boundary(content, selection.head)
    } else {
        selection.range().start
    }
}

fn character_right_target(content: &str, selection: Selection) -> usize {
    if selection.is_empty() {
        next_grapheme_boundary(content, selection.head)
    } else {
        selection.range().end
    }
}

fn previous_word_start(content: &str, offset: usize) -> usize {
    content
        .unicode_word_indices()
        .take_while(|(start, _)| *start < offset)
        .map(|(start, _)| start)
        .last()
        .unwrap_or(0)
}

fn next_word_end(content: &str, offset: usize) -> usize {
    content
        .unicode_word_indices()
        .map(|(start, word)| start + word.len())
        .find(|end| *end > offset)
        .unwrap_or(content.len())
}

fn offset_from_utf16_in(content: &str, offset: usize) -> usize {
    let mut utf8 = 0;
    let mut utf16 = 0;
    for ch in content.chars() {
        if utf16 >= offset {
            break;
        }
        utf16 += ch.len_utf16();
        utf8 += ch.len_utf8();
    }
    utf8
}

fn apply_replace(content: &str, range: Range<usize>, new_text: &str) -> (String, Range<usize>) {
    let new_content = format!(
        "{}{}{}",
        &content[..range.start],
        new_text,
        &content[range.end..]
    );
    let end = range.start + new_text.len();
    (new_content, end..end)
}

/// The closing half for a character that wraps a selection when typed over
/// it, or `None` for one that replaces the selection as usual.
fn surround_pair(typed: &str) -> Option<(&'static str, &'static str)> {
    Some(match typed {
        "(" => ("(", ")"),
        "[" => ("[", "]"),
        "{" => ("{", "}"),
        "`" => ("`", "`"),
        "'" => ("'", "'"),
        "\"" => ("\"", "\""),
        "*" => ("*", "*"),
        "~" => ("~", "~"),
        _ => return None,
    })
}

#[derive(Clone, Copy, Debug)]
enum Emphasis {
    Bold,
    Italic,
}

impl Emphasis {
    fn marker(self) -> &'static str {
        match self {
            Self::Bold => "**",
            Self::Italic => "*",
        }
    }

    /// Whether runs of `l` and `r` asterisks on either side of some text
    /// apply this emphasis. Bold and italic share the `*` character, so
    /// italic needs an odd run: `**x**` is bold only, `***x***` is both.
    fn applied(self, l: usize, r: usize) -> bool {
        match self {
            Self::Bold => l >= 2 && r >= 2,
            Self::Italic => l % 2 == 1 && r % 2 == 1,
        }
    }
}

/// Removes `emphasis` from the selection when its markers sit just outside
/// it (`**|hi|**`) or are its own first and last characters (`|**hi**|`);
/// otherwise wraps the selection like `apply_surround`. Either way the
/// returned selection covers the same text without markers.
fn apply_toggle_emphasis(
    content: &str,
    selection: Range<usize>,
    emphasis: Emphasis,
) -> (String, Range<usize>) {
    let marker = emphasis.marker();
    let width = marker.len();
    let leading_stars = |text: &str| text.len() - text.trim_start_matches('*').len();
    let trailing_stars = |text: &str| text.len() - text.trim_end_matches('*').len();

    let before = trailing_stars(&content[..selection.start]);
    let after = leading_stars(&content[selection.end..]);
    if emphasis.applied(before, after) {
        let new_content = format!(
            "{}{}{}",
            &content[..selection.start - width],
            &content[selection.clone()],
            &content[selection.end + width..]
        );
        let start = selection.start - width;
        return (new_content, start..start + selection.len());
    }

    let selected = &content[selection.clone()];
    if selected.len() >= 2 * width
        && emphasis.applied(leading_stars(selected), trailing_stars(selected))
    {
        let inner = &selected[width..selected.len() - width];
        let new_content = format!(
            "{}{inner}{}",
            &content[..selection.start],
            &content[selection.end..]
        );
        return (new_content, selection.start..selection.start + inner.len());
    }

    apply_surround(content, selection, marker, marker)
}

/// Wraps `selection` in `open`/`close`; the returned selection covers the
/// same text, now between the pair.
fn apply_surround(
    content: &str,
    selection: Range<usize>,
    open: &str,
    close: &str,
) -> (String, Range<usize>) {
    let new_content = format!(
        "{}{open}{}{close}{}",
        &content[..selection.start],
        &content[selection.clone()],
        &content[selection.end..]
    );
    let start = selection.start + open.len();
    (new_content, start..start + selection.len())
}

/// Characters typed with no selection that the block editor auto-closes,
/// with their closing half. `*` and `~` are deliberately absent: `*` also
/// starts a list item and a lone `~` is common prose, so pairing them would
/// get in the way more than it helps.
const AUTO_PAIRS: [(char, char); 6] = [
    ('(', ')'),
    ('[', ']'),
    ('{', '}'),
    ('"', '"'),
    ('\'', '\''),
    ('`', '`'),
];

/// What typing `typed` at an empty selection `caret` does beyond a plain
/// insert, or `None` for a plain insert:
///
/// - a closing character that is already the next character is typed over
///   (the caret steps past it), so typing through an auto-closed pair never
///   doubles its closer;
/// - an opening character gets its closer, with the caret between, when the
///   next character is whitespace, the end of the buffer or a closer — so
///   `(` in front of a word stays a lone `(`. A quote must also not follow a
///   word character (`don't`) or the same quote (the third backtick of a
///   ``` fence).
fn apply_auto_pair(content: &str, caret: usize, typed: &str) -> Option<(String, Range<usize>)> {
    let mut chars = typed.chars();
    let (Some(typed), None) = (chars.next(), chars.next()) else {
        return None;
    };
    let next = content[caret..].chars().next();
    let is_closer = AUTO_PAIRS.iter().any(|&(_, close)| close == typed);
    if is_closer && next == Some(typed) {
        let after = caret + typed.len_utf8();
        return Some((content.to_string(), after..after));
    }

    let &(open, close) = AUTO_PAIRS.iter().find(|&&(open, _)| open == typed)?;
    let next_allows =
        next.is_none_or(|c| c.is_whitespace() || AUTO_PAIRS.iter().any(|&(_, close)| close == c));
    let prev = content[..caret].chars().next_back();
    let prev_allows = open != close || prev.is_none_or(|c| !c.is_alphanumeric() && c != open);
    if !(next_allows && prev_allows) {
        return None;
    }
    let mut pair = String::with_capacity(open.len_utf8() + close.len_utf8());
    pair.push(open);
    pair.push(close);
    let (new_content, _) = apply_replace(content, caret..caret, &pair);
    let inside = caret + open.len_utf8();
    Some((new_content, inside..inside))
}

/// Backspace with the caret between an empty auto-closable pair (`(|)`)
/// removes both halves, undoing the auto-close in one keystroke.
fn apply_unpair_backspace(content: &str, caret: usize) -> Option<(String, Range<usize>)> {
    let prev = content[..caret].chars().next_back()?;
    let next = content[caret..].chars().next()?;
    if !AUTO_PAIRS.contains(&(prev, next)) {
        return None;
    }
    let start = caret - prev.len_utf8();
    let (new_content, _) = apply_replace(content, start..caret + next.len_utf8(), "");
    Some((new_content, start..start))
}

fn apply_backspace(content: &str, selection: Range<usize>) -> (String, Range<usize>) {
    if selection.is_empty() {
        let prev = previous_grapheme_boundary(content, selection.start);
        if prev == selection.start {
            return (content.to_string(), selection);
        }
        apply_replace(content, prev..selection.end, "")
    } else {
        apply_replace(content, selection, "")
    }
}

/// Delete from the caret back to the start of the previous word, or just the
/// selection when there is one.
fn apply_delete_word_left(content: &str, selection: Range<usize>) -> (String, Range<usize>) {
    if selection.is_empty() {
        let start = previous_word_start(content, selection.start);
        apply_replace(content, start..selection.end, "")
    } else {
        apply_replace(content, selection, "")
    }
}

fn apply_delete(content: &str, selection: Range<usize>) -> (String, Range<usize>) {
    if selection.is_empty() {
        let next = next_grapheme_boundary(content, selection.end);
        if next == selection.end {
            return (content.to_string(), selection);
        }
        apply_replace(content, selection.start..next, "")
    } else {
        apply_replace(content, selection, "")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{size, Entity, Focusable, Modifiers, TestAppContext, VisualTestContext};
    use rstest::rstest;

    #[rstest]
    #[case::single_line("abc", 1, 0, 3)]
    #[case::second_line("ab\ncd", 4, 3, 5)]
    #[case::first_line("ab\ncd", 1, 0, 2)]
    #[case::at_newline("ab\ncd", 2, 0, 2)]
    #[case::start_of_line("ab\ncd", 3, 3, 5)]
    #[case::empty_middle_line("a\n\nb", 2, 2, 2)]
    fn line_bounds(
        #[case] content: &str,
        #[case] offset: usize,
        #[case] start: usize,
        #[case] end: usize,
    ) {
        assert_eq!(line_start(content, offset), start);
        assert_eq!(line_end(content, offset), end);
    }

    #[rstest]
    #[case::ascii("abc", 1, 0, 2)]
    #[case::multibyte("a🦀b", 1, 0, 5)]
    #[case::combining_mark("ae\u{301}b", 1, 0, 4)]
    #[case::at_end("a🦀b", 6, 5, 6)]
    #[case::at_start("a🦀b", 0, 0, 1)]
    fn grapheme_boundaries(
        #[case] content: &str,
        #[case] offset: usize,
        #[case] expected_previous: usize,
        #[case] expected_next: usize,
    ) {
        assert_eq!(
            previous_grapheme_boundary(content, offset),
            expected_previous
        );
        assert_eq!(next_grapheme_boundary(content, offset), expected_next);
    }

    #[test]
    fn grapheme_boundaries_keep_joined_emoji_together() {
        let family = "👩‍👩‍👧‍👦";
        let content = format!("a{family}b");
        let family_start = 1;
        let family_end = family_start + family.len();

        assert_eq!(next_grapheme_boundary(&content, family_start), family_end);
        assert_eq!(
            previous_grapheme_boundary(&content, family_end),
            family_start
        );
    }

    #[rstest]
    #[case::empty("", 0, 0, 0)]
    #[case::only_separators("   ", 1, 0, 3)]
    #[case::leading_whitespace("  hello", 1, 0, 7)]
    #[case::buffer_start("hello world", 0, 0, 5)]
    #[case::inside_word("hello world", 2, 0, 5)]
    #[case::at_word_end("hello world", 5, 0, 11)]
    #[case::between_words("hello,  world", 7, 0, 13)]
    #[case::at_next_word_start("hello,  world", 8, 0, 13)]
    #[case::underscore_word("one_two three", 4, 0, 7)]
    #[case::punctuation("foo—bar", 3, 0, 9)]
    #[case::inside_unicode_word("naïve 東京", 3, 0, 6)]
    #[case::at_unicode_word_start("naïve 東京", 7, 0, 10)]
    #[case::buffer_end("naïve 東京", 13, 10, 13)]
    fn word_boundaries(
        #[case] content: &str,
        #[case] offset: usize,
        #[case] expected_left: usize,
        #[case] expected_right: usize,
    ) {
        assert_eq!(previous_word_start(content, offset), expected_left);
        assert_eq!(next_word_end(content, offset), expected_right);
    }

    #[test]
    fn selection_extends_shrinks_and_crosses_its_anchor() {
        let mut selection = Selection::collapsed(5);

        selection.extend_to(9);
        assert_eq!(selection.range(), 5..9);
        assert!(!selection.is_reversed());

        selection.extend_to(7);
        assert_eq!(selection.range(), 5..7);

        selection.extend_to(3);
        assert_eq!(selection.range(), 3..5);
        assert!(selection.is_reversed());

        selection.extend_to(8);
        assert_eq!(selection.range(), 5..8);
        assert!(!selection.is_reversed());
    }

    #[test]
    fn character_motion_collapses_to_directional_selection_edge() {
        let content = "a🦀b";
        let forward = Selection { anchor: 1, head: 5 };
        let reversed = Selection { anchor: 5, head: 1 };

        assert_eq!(character_left_target(content, forward), 1);
        assert_eq!(character_right_target(content, forward), 5);
        assert_eq!(character_left_target(content, reversed), 1);
        assert_eq!(character_right_target(content, reversed), 5);
    }

    #[rstest]
    #[case::at_start_is_noop("hello", 0..0, "hello", 0..0)]
    #[case::removes_prev_char_when_selection_empty("hello", 3..3, "helo", 2..2)]
    #[case::deletes_selection("hello world", 6..11, "hello ", 6..6)]
    #[case::respects_utf8_boundary("a🦀b", 5..5, "ab", 1..1)]
    #[case::removes_combining_grapheme("ae\u{301}b", 4..4, "ab", 1..1)]
    fn backspace_cases(
        #[case] content: &str,
        #[case] selection: Range<usize>,
        #[case] expected_content: &str,
        #[case] expected_selection: Range<usize>,
    ) {
        let (out, sel) = apply_backspace(content, selection);
        assert_eq!(out, expected_content);
        assert_eq!(sel, expected_selection);
    }

    #[rstest]
    #[case::at_end_is_noop("hello", 5..5, "hello", 5..5)]
    #[case::removes_next_char_when_selection_empty("hello", 2..2, "helo", 2..2)]
    #[case::respects_utf8_boundary("a🦀b", 1..1, "ab", 1..1)]
    #[case::removes_combining_grapheme("ae\u{301}b", 1..1, "ab", 1..1)]
    fn delete_cases(
        #[case] content: &str,
        #[case] selection: Range<usize>,
        #[case] expected_content: &str,
        #[case] expected_selection: Range<usize>,
    ) {
        let (out, sel) = apply_delete(content, selection);
        assert_eq!(out, expected_content);
        assert_eq!(sel, expected_selection);
    }

    #[rstest]
    #[case::inserts_at_cursor("helo", 3..3, "l", "hello", 4..4)]
    #[case::overwrites_selection("hello world", 6..11, "there", "hello there", 11..11)]
    fn replace_cases(
        #[case] content: &str,
        #[case] range: Range<usize>,
        #[case] new_text: &str,
        #[case] expected_content: &str,
        #[case] expected_selection: Range<usize>,
    ) {
        let (out, sel) = apply_replace(content, range, new_text);
        assert_eq!(out, expected_content);
        assert_eq!(sel, expected_selection);
    }

    fn mount_input<'a>(
        cx: &'a mut TestAppContext,
        content: &str,
    ) -> (Entity<TextInput>, &'a mut VisualTestContext) {
        let content = content.to_string();
        let (input, vcx) = cx.add_window_view(move |_window, cx| {
            bind_keys(cx);
            TextInput::with_content(cx, "", content)
        });
        vcx.update(|window, cx| {
            window.activate_window();
            window.focus(&input.focus_handle(cx), cx);
        });
        vcx.run_until_parked();
        (input, vcx)
    }

    fn mount_wrapped_input<'a>(
        cx: &'a mut TestAppContext,
        content: &str,
    ) -> (Entity<TextInput>, &'a mut VisualTestContext) {
        let content = content.to_string();
        let (input, vcx) = cx.add_window_view(move |_window, cx| {
            bind_keys(cx);
            TextInput::with_wrapped_content(cx, "", content)
        });
        vcx.simulate_resize(size(px(220.), px(500.)));
        vcx.update(|window, cx| {
            window.activate_window();
            window.focus(&input.focus_handle(cx), cx);
            window.draw(cx).clear(cx);
        });
        vcx.run_until_parked();
        (input, vcx)
    }

    #[rstest]
    #[case::wraps_selection("a hi b", 2..4, "(", ")", "a (hi) b", 3..5)]
    #[case::double_marker("hi", 0..2, "**", "**", "**hi**", 2..4)]
    #[case::empty_selection_lands_between("ab", 1..1, "**", "**", "a****b", 3..3)]
    #[case::multibyte("🦀", 0..4, "~", "~", "~🦀~", 1..5)]
    fn surround_cases(
        #[case] content: &str,
        #[case] selection: Range<usize>,
        #[case] open: &str,
        #[case] close: &str,
        #[case] expected_content: &str,
        #[case] expected_selection: Range<usize>,
    ) {
        let (out, sel) = apply_surround(content, selection, open, close);
        assert_eq!(out, expected_content);
        assert_eq!(sel, expected_selection);
    }

    #[rstest]
    #[case::paren_at_end("a ", 2, "(", Some(("a ()", 3)))]
    #[case::bracket_before_space("a b", 1, "[", Some(("a[] b", 2)))]
    #[case::brace_before_closer("()", 1, "{", Some(("({})", 2)))]
    #[case::second_bracket_nests("[]", 1, "[", Some(("[[]]", 2)))]
    #[case::quote_after_space("a ", 2, "\"", Some(("a \"\"", 3)))]
    #[case::backtick_at_start("", 0, "`", Some(("``", 1)))]
    #[case::not_before_a_word("word", 0, "(", None)]
    #[case::apostrophe_after_a_word("don", 3, "'", None)]
    #[case::third_backtick_of_a_fence("``", 2, "`", None)]
    #[case::types_over_closer("()", 1, ")", Some(("()", 2)))]
    #[case::types_over_quote("\"x\"", 2, "\"", Some(("\"x\"", 3)))]
    #[case::lone_closer_is_plain("a", 1, ")", None)]
    #[case::other_char_is_plain("a", 1, "x", None)]
    #[case::multi_char_input_is_plain("", 0, "((", None)]
    fn auto_pair_cases(
        #[case] content: &str,
        #[case] caret: usize,
        #[case] typed: &str,
        #[case] expected: Option<(&str, usize)>,
    ) {
        let out = apply_auto_pair(content, caret, typed);
        let expected = expected.map(|(text, caret)| (text.to_string(), caret..caret));
        assert_eq!(out, expected);
    }

    #[rstest]
    #[case::empty_pair("a()", 2, Some(("a", 1)))]
    #[case::empty_quotes("''", 1, Some(("", 0)))]
    #[case::mismatched("(]", 1, None)]
    #[case::non_empty("(x)", 2, None)]
    #[case::at_start("()", 0, None)]
    fn unpair_backspace_cases(
        #[case] content: &str,
        #[case] caret: usize,
        #[case] expected: Option<(&str, usize)>,
    ) {
        let out = apply_unpair_backspace(content, caret);
        let expected = expected.map(|(text, caret)| (text.to_string(), caret..caret));
        assert_eq!(out, expected);
    }

    /// Typing an opener closes it, typing the closer steps over it, and
    /// backspace in an empty pair removes both halves.
    #[gpui::test]
    fn typing_brackets_and_quotes_auto_closes_them(cx: &mut TestAppContext) {
        let (input, cx) = mount_wrapped_input(cx, "");

        cx.simulate_input("(");
        cx.run_until_parked();
        assert_buffer(cx, &input, "()", 1..1);

        cx.simulate_input("x)");
        cx.run_until_parked();
        assert_buffer(cx, &input, "(x)", 3..3);

        cx.simulate_input(" \"");
        cx.run_until_parked();
        assert_buffer(cx, &input, "(x) \"\"", 5..5);

        cx.simulate_keystrokes("backspace");
        cx.run_until_parked();
        assert_buffer(cx, &input, "(x) ", 4..4);

        cx.simulate_input("```");
        cx.run_until_parked();
        assert_buffer(cx, &input, "(x) ```", 7..7);
    }

    /// A plain input (page picker, search) types brackets literally.
    #[gpui::test]
    fn plain_input_does_not_auto_close(cx: &mut TestAppContext) {
        let (input, cx) = mount_input(cx, "");
        cx.simulate_input("(");
        cx.run_until_parked();
        assert_buffer(cx, &input, "(", 1..1);
    }

    fn set_teh_rule(cx: &mut TestAppContext) {
        let mut autocorrect = Autocorrect::new(None);
        autocorrect.set("teh", Some("the")).unwrap();
        cx.set_global(autocorrect);
    }

    /// A space, a stepped-over closer and Enter each finish a word and
    /// correct it. The last `Changed` before `Submitted` carries the
    /// correction, which is what the block editor saves and splits.
    #[gpui::test]
    fn finishing_a_word_autocorrects_it(cx: &mut TestAppContext) {
        set_teh_rule(cx);
        let (input, cx) = mount_wrapped_input(cx, "");
        let events = Rc::new(std::cell::RefCell::new(Vec::new()));
        let _sub = cx.update(|_, cx| {
            let events = events.clone();
            cx.subscribe(&input, move |_, event: &TextInputEvent, _| {
                events.borrow_mut().push(format!("{event:?}"));
            })
        });

        cx.simulate_input("teh ");
        cx.run_until_parked();
        assert_buffer(cx, &input, "the ", 4..4);

        cx.simulate_input("(teh)");
        cx.run_until_parked();
        assert_buffer(cx, &input, "the (the)", 9..9);

        cx.simulate_input("teh");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert_buffer(cx, &input, "the (the)the", 12..12);
        assert_eq!(
            events.borrow()[events.borrow().len() - 2..],
            [r#"Changed("the (the)the")"#, "Submitted"]
        );
    }

    #[gpui::test]
    fn plain_input_does_not_autocorrect(cx: &mut TestAppContext) {
        set_teh_rule(cx);
        let (input, cx) = mount_input(cx, "");
        cx.simulate_input("teh ");
        cx.run_until_parked();
        assert_buffer(cx, &input, "teh ", 4..4);
    }

    #[rstest]
    #[case::wraps_bold("hi", 0..2, Emphasis::Bold, "**hi**", 2..4)]
    #[case::unwraps_bold_around_selection("**hi**", 2..4, Emphasis::Bold, "hi", 0..2)]
    #[case::unwraps_bold_inside_selection("a **hi** b", 2..8, Emphasis::Bold, "a hi b", 2..4)]
    #[case::unwraps_empty_bold_pair("a****b", 3..3, Emphasis::Bold, "ab", 1..1)]
    #[case::wraps_italic("hi", 0..2, Emphasis::Italic, "*hi*", 1..3)]
    #[case::unwraps_italic("*hi*", 1..3, Emphasis::Italic, "hi", 0..2)]
    #[case::unwraps_italic_inside_selection("*hi*", 0..4, Emphasis::Italic, "hi", 0..2)]
    #[case::italic_over_bold_adds("**hi**", 2..4, Emphasis::Italic, "***hi***", 3..5)]
    #[case::bold_over_italic_adds("*hi*", 1..3, Emphasis::Bold, "***hi***", 3..5)]
    #[case::unwraps_italic_from_both("***hi***", 3..5, Emphasis::Italic, "**hi**", 2..4)]
    #[case::unwraps_bold_from_both("***hi***", 3..5, Emphasis::Bold, "*hi*", 1..3)]
    fn toggle_emphasis_cases(
        #[case] content: &str,
        #[case] selection: Range<usize>,
        #[case] emphasis: Emphasis,
        #[case] expected_content: &str,
        #[case] expected_selection: Range<usize>,
    ) {
        let (out, sel) = apply_toggle_emphasis(content, selection, emphasis);
        assert_eq!(out, expected_content);
        assert_eq!(sel, expected_selection);
    }

    fn assert_buffer(
        cx: &mut VisualTestContext,
        input: &Entity<TextInput>,
        content: &str,
        selection: Range<usize>,
    ) {
        input.read_with(cx, |input, _| {
            assert_eq!(input.content().as_ref(), content);
            assert_eq!(input.selected_range(), selection);
        });
    }

    /// Typed brackets, quotes and emphasis markers wrap the selection and keep
    /// it selected, so repeated markers nest (`*` twice is bold).
    #[gpui::test]
    fn typing_a_pair_character_over_a_selection_wraps_it(cx: &mut TestAppContext) {
        let (input, cx) = mount_wrapped_input(cx, "hi");
        let cmd = crate::cmd_key();

        cx.simulate_keystrokes(&format!("{cmd}-a"));
        cx.simulate_input("(");
        cx.run_until_parked();
        assert_buffer(cx, &input, "(hi)", 1..3);

        cx.simulate_input("**");
        cx.run_until_parked();
        assert_buffer(cx, &input, "(**hi**)", 3..5);

        for (typed, wrapped) in [
            ("[", "[hi]"),
            ("{", "{hi}"),
            ("`", "`hi`"),
            ("'", "'hi'"),
            ("\"", "\"hi\""),
            ("~~", "~~hi~~"),
        ] {
            input.update(cx, |input, cx| input.test_replace_all("hi", cx));
            cx.simulate_keystrokes(&format!("{cmd}-a"));
            cx.simulate_input(typed);
            cx.run_until_parked();
            input.read_with(cx, |input, _| assert_eq!(input.content().as_ref(), wrapped));
        }

        // Without a selection the character is just typed.
        cx.simulate_keystrokes("right");
        cx.simulate_input("(");
        cx.run_until_parked();
        assert_buffer(cx, &input, "~~hi(~~", 5..5);
    }

    #[gpui::test]
    fn bold_and_italic_toggle_on_the_selection(cx: &mut TestAppContext) {
        let (input, cx) = mount_wrapped_input(cx, "hi");
        let cmd = crate::cmd_key();

        cx.simulate_keystrokes(&format!("{cmd}-a {cmd}-b"));
        cx.run_until_parked();
        assert_buffer(cx, &input, "**hi**", 2..4);

        cx.simulate_keystrokes(&format!("{cmd}-i"));
        cx.run_until_parked();
        assert_buffer(cx, &input, "***hi***", 3..5);

        // Pressed again, each takes its own markers back off.
        cx.simulate_keystrokes(&format!("{cmd}-b"));
        cx.run_until_parked();
        assert_buffer(cx, &input, "*hi*", 1..3);

        cx.simulate_keystrokes(&format!("{cmd}-i"));
        cx.run_until_parked();
        assert_buffer(cx, &input, "hi", 0..2);

        // With no selection, the caret lands between the markers, and a
        // second press takes the empty pair away.
        cx.simulate_keystrokes(&format!("right {cmd}-b"));
        cx.run_until_parked();
        assert_buffer(cx, &input, "hi****", 4..4);

        cx.simulate_keystrokes(&format!("{cmd}-b"));
        cx.run_until_parked();
        assert_buffer(cx, &input, "hi", 2..2);
    }

    #[gpui::test]
    fn link_wraps_the_selection_and_waits_for_the_url(cx: &mut TestAppContext) {
        let (input, cx) = mount_wrapped_input(cx, "see docs");
        let cmd = crate::cmd_key();

        cx.simulate_keystrokes("end shift-left shift-left shift-left shift-left");
        cx.simulate_keystrokes(&format!("{cmd}-k"));
        cx.run_until_parked();
        assert_buffer(cx, &input, "see [docs]()", 11..11);
    }

    #[gpui::test]
    fn link_without_a_selection_waits_for_the_label(cx: &mut TestAppContext) {
        let (input, cx) = mount_wrapped_input(cx, "ab");
        let cmd = crate::cmd_key();

        cx.simulate_keystrokes(&format!("home right {cmd}-k"));
        cx.run_until_parked();
        assert_buffer(cx, &input, "a[]()b", 2..2);
    }

    /// Single-line fields (the page picker) keep plain replace-the-selection
    /// typing.
    #[gpui::test]
    fn plain_input_replaces_the_selection(cx: &mut TestAppContext) {
        let (input, cx) = mount_input(cx, "hi");
        let cmd = crate::cmd_key();

        cx.simulate_keystrokes(&format!("{cmd}-a"));
        cx.simulate_input("(");
        cx.simulate_keystrokes(&format!("{cmd}-a {cmd}-b"));
        cx.run_until_parked();
        assert_buffer(cx, &input, "(", 0..1);
    }

    #[gpui::test]
    fn new_starts_empty(cx: &mut TestAppContext) {
        let input = cx.new(|cx| TextInput::new(cx, "placeholder"));
        input.read_with(cx, |input, _| {
            assert_eq!(input.content().as_ref(), "");
            assert_eq!(input.selected_range(), 0..0);
        });
    }

    #[gpui::test]
    fn key_motion_preserves_graphemes_and_anchor_semantics(cx: &mut TestAppContext) {
        let (input, cx) = mount_input(cx, "ae\u{301}b");

        cx.simulate_keystrokes("home right right");
        cx.run_until_parked();
        input.read_with(cx, |input, _| {
            assert_eq!(
                input.selected_range(),
                4..4,
                "right crosses the combining sequence as one grapheme",
            );
        });

        cx.simulate_keystrokes("shift-left");
        cx.run_until_parked();
        input.read_with(cx, |input, _| {
            assert_eq!(input.selected_range(), 1..4);
            assert!(input.selection.is_reversed());
        });

        cx.simulate_keystrokes("shift-right shift-right");
        cx.run_until_parked();
        input.read_with(cx, |input, _| {
            assert_eq!(
                input.selected_range(),
                4..5,
                "selection shrinks to its anchor, then grows past it",
            );
            assert!(!input.selection.is_reversed());
        });
    }

    /// Home/End stay on the current line of a multi-line buffer.
    #[gpui::test]
    fn home_and_end_move_within_the_current_line(cx: &mut TestAppContext) {
        let (input, cx) = mount_input(cx, "Here's a thing\n\nand some other stuff");
        let third_line = "Here's a thing\n\n".len();

        cx.simulate_keystrokes("home");
        cx.run_until_parked();
        input.read_with(cx, |input, _| {
            assert_eq!(input.selected_range(), third_line..third_line);
        });

        cx.simulate_keystrokes("right shift-end");
        cx.run_until_parked();
        input.read_with(cx, |input, _| {
            assert_eq!(
                input.selected_range(),
                third_line + 1..input.content().len()
            );
        });

        cx.simulate_keystrokes("left left left end");
        cx.run_until_parked();
        input.read_with(cx, |input, _| {
            assert_eq!(
                input.selected_range(),
                third_line - 1..third_line - 1,
                "End on the blank line stays put",
            );
        });
    }

    #[gpui::test]
    fn ctrl_and_alt_backspace_delete_the_previous_word(cx: &mut TestAppContext) {
        let (input, cx) = mount_input(cx, "one two  three");

        cx.simulate_keystrokes("end ctrl-backspace");
        cx.run_until_parked();
        input.read_with(cx, |input, _| {
            assert_eq!(input.content().as_ref(), "one two  ");
            assert_eq!(input.selected_range(), 9..9);
        });

        cx.simulate_keystrokes("alt-backspace");
        cx.run_until_parked();
        input.read_with(cx, |input, _| {
            assert_eq!(
                input.content().as_ref(),
                "one ",
                "trailing spaces go with the word before them",
            );
        });

        cx.simulate_keystrokes("home shift-right ctrl-backspace");
        cx.run_until_parked();
        input.read_with(cx, |input, _| {
            assert_eq!(
                input.content().as_ref(),
                "ne ",
                "a selection is deleted as-is"
            );
        });
    }

    #[gpui::test]
    fn unmodified_character_motion_collapses_selection_directionally(cx: &mut TestAppContext) {
        let (input, cx) = mount_input(cx, "abcd");

        cx.simulate_keystrokes("home shift-right shift-right left");
        cx.run_until_parked();
        input.read_with(cx, |input, _| {
            assert_eq!(input.selected_range(), 0..0);
        });

        cx.simulate_keystrokes("shift-right shift-right right");
        cx.run_until_parked();
        input.read_with(cx, |input, _| {
            assert_eq!(input.selected_range(), 2..2);
        });
    }

    #[gpui::test]
    fn endpoint_selection_can_reverse_across_anchor(cx: &mut TestAppContext) {
        let (input, cx) = mount_input(cx, "abcd");

        cx.simulate_keystrokes("home right right shift-home");
        cx.run_until_parked();
        input.read_with(cx, |input, _| {
            assert_eq!(input.selected_range(), 0..2);
            assert!(input.selection.is_reversed());
        });

        cx.simulate_keystrokes("shift-end");
        cx.run_until_parked();
        input.read_with(cx, |input, _| {
            assert_eq!(input.selected_range(), 2..4);
            assert!(!input.selection.is_reversed());
        });
    }

    #[cfg(target_os = "macos")]
    #[gpui::test]
    fn macos_native_word_and_alias_bindings(cx: &mut TestAppContext) {
        let (input, cx) = mount_input(cx, "alpha beta");

        cx.simulate_keystrokes("alt-left alt-shift-left");
        cx.run_until_parked();
        input.read_with(cx, |input, _| {
            assert_eq!(input.selected_range(), 0..6);
            assert!(input.selection.is_reversed());
        });

        cx.simulate_keystrokes("cmd-shift-right");
        cx.run_until_parked();
        input.read_with(cx, |input, _| {
            assert_eq!(input.selected_range(), 6..10);
        });

        cx.simulate_keystrokes("ctrl-a ctrl-shift-f");
        cx.run_until_parked();
        input.read_with(cx, |input, _| {
            assert_eq!(input.selected_range(), 0..1);
        });
    }

    #[cfg(not(target_os = "macos"))]
    #[gpui::test]
    fn non_mac_word_and_endpoint_bindings(cx: &mut TestAppContext) {
        let (input, cx) = mount_input(cx, "alpha beta");

        cx.simulate_keystrokes("ctrl-left ctrl-shift-left");
        cx.run_until_parked();
        input.read_with(cx, |input, _| {
            assert_eq!(input.selected_range(), 0..6);
            assert!(input.selection.is_reversed());
        });

        cx.simulate_keystrokes("ctrl-shift-end");
        cx.run_until_parked();
        input.read_with(cx, |input, _| {
            assert_eq!(input.selected_range(), 6..10);
        });
    }

    #[gpui::test]
    fn edits_and_ime_replacements_collapse_selection(cx: &mut TestAppContext) {
        let (input, cx) = mount_input(cx, "abc");

        cx.simulate_keystrokes("home shift-right shift-right");
        cx.simulate_input("X");
        cx.run_until_parked();
        input.read_with(cx, |input, _| {
            assert_eq!(input.content().as_ref(), "Xc");
            assert_eq!(input.selected_range(), 1..1);
        });

        cx.simulate_keystrokes("home shift-right");
        cx.update(|window, cx| {
            input.update(cx, |input, cx| {
                input.replace_and_mark_text_in_range(None, "🦀", Some(2..2), window, cx);
            });
        });
        cx.run_until_parked();
        input.read_with(cx, |input, _| {
            assert_eq!(input.content().as_ref(), "🦀c");
            assert_eq!(input.selected_range(), 4..4);
            assert_eq!(input.marked_range, Some(0..4));
        });

        cx.update(|window, cx| {
            input.update(cx, |input, cx| {
                input.replace_text_in_range(None, "x", window, cx);
            });
        });
        cx.run_until_parked();
        input.read_with(cx, |input, _| {
            assert_eq!(input.content().as_ref(), "xc");
            assert_eq!(input.selected_range(), 1..1);
            assert_eq!(input.marked_range, None);
        });
    }

    #[gpui::test]
    fn wrapped_layout_grows_and_clicks_later_unicode_rows(cx: &mut TestAppContext) {
        let content = "alpha 🦀 e\u{301} beta gamma delta epsilon zeta eta theta iota kappa lambda";
        let (input, cx) = mount_wrapped_input(cx, content);

        let click = input.read_with(cx, |input, _| {
            let rows = input
                .visual_row_count_for_test()
                .expect("wrapped layout painted");
            let bounds = input.layout_bounds_for_test().expect("layout bounds");
            let line_height = input.line_height_for_test().expect("line height");
            assert!(rows > 1, "narrow host should produce visual wrapping");
            assert!(
                bounds.size.height > line_height,
                "wrapped editor height should grow with its visual rows",
            );
            assert_eq!(
                input
                    .last_layout
                    .as_ref()
                    .expect("cached layout")
                    .selection_quads(0..content.len(), bounds)
                    .len(),
                rows,
                "a full selection should paint one highlight per visual row",
            );
            point(
                bounds.left() + px(32.),
                bounds.top() + line_height + line_height / 2.,
            )
        });

        cx.simulate_click(click, Modifiers::default());
        cx.run_until_parked();

        input.read_with(cx, |input, _| {
            let cursor = input.cursor_offset_for_test();
            assert_eq!(
                input.visual_row_for_test(),
                Some(1),
                "click should place the caret on the second visual row",
            );
            assert!(
                cursor == content.len()
                    || content
                        .grapheme_indices(true)
                        .any(|(boundary, _)| boundary == cursor),
                "mouse placement must remain on a Unicode grapheme boundary",
            );
        });
    }

    /// A `\n` in the buffer is a hard row break, and offsets on either side of
    /// it resolve to their own logical line (#62).
    #[gpui::test]
    fn newlines_split_the_buffer_into_stacked_rows(cx: &mut TestAppContext) {
        let (input, cx) = mount_wrapped_input(cx, "ab\ncd\nef");

        cx.update(|_, cx| {
            input.update(cx, |input, _| {
                assert_eq!(input.visual_row_count_for_test(), Some(3));
                let line_height = input.line_height_for_test().expect("line height");
                let bounds = input.layout_bounds_for_test().expect("layout bounds");
                assert!(
                    bounds.size.height >= line_height * 3.,
                    "three logical lines need three rows of height",
                );

                // Offset 2 is the caret *before* the first `\n` (end of "ab");
                // offset 3 is the caret after it (start of "cd").
                input.selection = Selection::collapsed(2);
                assert_eq!(input.visual_row_for_test(), Some(0));
                let end_of_first = input
                    .cursor_screen_position_for_test()
                    .expect("caret position");

                input.selection = Selection::collapsed(3);
                assert_eq!(input.visual_row_for_test(), Some(1));
                let start_of_second = input
                    .cursor_screen_position_for_test()
                    .expect("caret position");

                assert_eq!(start_of_second.x, bounds.left(), "second row starts at x=0");
                assert_eq!(start_of_second.y, end_of_first.y + line_height);

                input.selection = Selection::collapsed(input.content.len());
                assert_eq!(input.visual_row_for_test(), Some(2));
            });
        });
    }

    #[gpui::test]
    fn wrapped_ime_bounds_follow_caret_affinity_at_wrap_boundary(cx: &mut TestAppContext) {
        let (input, cx) = mount_wrapped_input(
            cx,
            "alpha beta gamma delta epsilon zeta eta theta iota kappa lambda",
        );

        cx.update(|window, cx| {
            input.update(cx, |input, cx| {
                let layout = input.last_layout.as_ref().expect("wrapped layout painted");
                assert!(layout.row_count() > 1, "precondition: input wraps");
                let boundary = layout.row_start(1);
                let line_height = layout.line_height;
                let input_bounds = input.last_bounds.expect("input bounds");
                input.selection = Selection::collapsed(boundary);
                input.caret_affinity = CaretAffinity::Downstream;
                let boundary_utf16 = input.offset_to_utf16(boundary);

                let ime_bounds = input
                    .bounds_for_range(boundary_utf16..boundary_utf16, input_bounds, window, cx)
                    .expect("IME bounds");
                assert_eq!(
                    ime_bounds.top(),
                    input_bounds.top() + line_height,
                    "downstream affinity puts the IME caret on the next row",
                );
                assert_eq!(ime_bounds.size.height, line_height);
            });
        });
    }

    /// The block editor renders inside the same wrapper as the rendered
    /// markdown it replaces, so it must add no inset of its own and use the
    /// ambient line height — otherwise entering/leaving edit mode shifts the
    /// text and reflows the outline (the "weird jumps" when crossing blocks).
    #[gpui::test]
    fn wrapped_editor_matches_view_row_metrics(cx: &mut TestAppContext) {
        let (input, cx) = mount_wrapped_input(cx, "hello");
        let ambient_line_height = cx.update(|window, _| window.line_height());

        input.read_with(cx, |input, _| {
            let bounds = input.layout_bounds_for_test().expect("layout bounds");
            assert_eq!(
                bounds.origin,
                point(px(0.), px(0.)),
                "block editor must not inset its text from the row origin",
            );
            assert_eq!(
                input.line_height_for_test(),
                Some(ambient_line_height),
                "block editor rows must match rendered-markdown rows",
            );
        });
    }

    #[gpui::test]
    fn regular_constructor_remains_single_line_when_narrow(cx: &mut TestAppContext) {
        let (input, cx) = mount_input(
            cx,
            "alpha beta gamma delta epsilon zeta eta theta iota kappa lambda",
        );
        cx.simulate_resize(size(px(180.), px(300.)));
        cx.run_until_parked();

        input.read_with(cx, |input, _| {
            assert_eq!(input.visual_row_count_for_test(), Some(1));
            assert_eq!(
                input
                    .layout_bounds_for_test()
                    .map(|bounds| bounds.size.height),
                input.line_height_for_test(),
                "page-picker-style inputs must retain one-line height",
            );
        });
    }

    #[test]
    fn underlined_runs_split_around_each_range() {
        let run = TextRun {
            len: 10,
            font: gpui::font("any"),
            color: gpui::black(),
            background_color: None,
            underline: None,
            strikethrough: None,
        };
        let wavy = UnderlineStyle {
            wavy: true,
            ..UnderlineStyle::default()
        };
        let runs = underlined_runs(&run, &[(0..3, wavy), (5..7, wavy)]);
        let shape: Vec<(usize, bool)> = runs
            .iter()
            .map(|run| (run.len, run.underline.is_some()))
            .collect();
        assert_eq!(shape, [(3, true), (2, false), (2, true), (3, false)]);
    }

    #[gpui::test]
    fn misspelled_words_are_underlined_until_added_to_the_dictionary(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("dictionary.txt");
        cx.update(|cx| cx.set_global(SpellChecker::new(Some(path.clone()))));
        let (input, cx) = mount_wrapped_input(cx, "teh cat");
        let underlined = |cx: &mut VisualTestContext| {
            input.read_with(cx, |input, _| {
                input
                    .spelling_underlines()
                    .into_iter()
                    .map(|word| input.content()[word].to_string())
                    .collect::<Vec<_>>()
            })
        };
        assert_eq!(underlined(cx), ["teh"]);

        cx.simulate_keystrokes("home");
        assert_eq!(
            underlined(cx),
            Vec::<String>::new(),
            "the word at the caret may still be being typed",
        );
        cx.simulate_keystrokes("end");

        let right_click = |cx: &mut VisualTestContext, offset: usize| {
            let at = input.read_with(cx, |input, _| {
                input.point_for_offset_for_test(offset).expect("painted")
            });
            cx.simulate_mouse_down(at, MouseButton::Right, Modifiers::default());
            cx.simulate_mouse_up(at, MouseButton::Right, Modifiers::default());
            cx.run_until_parked();
        };
        right_click(cx, 5);
        assert!(
            cx.debug_bounds("spell-menu-add").is_none(),
            "a correct word opens no menu",
        );

        right_click(cx, 1);
        let add = cx
            .debug_bounds("spell-menu-add")
            .expect("menu open")
            .center();
        cx.simulate_click(add, Modifiers::default());
        cx.run_until_parked();

        assert!(cx.debug_bounds("spell-menu-add").is_none(), "menu closes");
        assert_eq!(underlined(cx), Vec::<String>::new());
        cx.update(|window, cx| {
            let input = input.read(cx);
            assert_eq!(input.content().as_ref(), "teh cat");
            assert!(input.focus_handle.is_focused(window), "still editing");
        });
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "teh\n");
    }

    #[gpui::test]
    fn choosing_a_suggestion_replaces_the_word(cx: &mut TestAppContext) {
        cx.update(|cx| cx.set_global(SpellChecker::new(None)));
        let (input, cx) = mount_wrapped_input(cx, "teh cat");
        let the = cx.update(|_, cx| {
            cx.global::<SpellChecker>()
                .suggest("teh")
                .iter()
                .position(|s| s == "the")
                .expect("`the` is suggested")
        });

        let at = input.read_with(cx, |input, _| {
            input.point_for_offset_for_test(1).expect("painted")
        });
        cx.simulate_mouse_down(at, MouseButton::Right, Modifiers::default());
        cx.simulate_mouse_up(at, MouseButton::Right, Modifiers::default());
        cx.run_until_parked();
        let pick = cx
            .debug_bounds(format!("spell-menu-suggestion-{the}").leak())
            .expect("suggestion listed")
            .center();
        cx.simulate_click(pick, Modifiers::default());
        cx.run_until_parked();

        assert!(cx.debug_bounds("spell-menu-add").is_none(), "menu closes");
        input.read_with(cx, |input, _| {
            assert_eq!(input.content().as_ref(), "the cat");
            assert_eq!(input.cursor_offset_for_test(), 3, "caret after the word");
            assert_eq!(input.spelling_underlines(), Vec::<Range<usize>>::new());
        });
    }
}
