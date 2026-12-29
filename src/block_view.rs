//! Per-block view that swaps between rendered markdown and a raw-text editor.
//! See issues #6 and #42.
//!
//! Focus and edit mode are decoupled (#42): a focused block merely shows a
//! focus ring and stays in `Viewing`. Editing starts only on an explicit
//! trigger — a click on the block body or `enter` on the focused block — and
//! Escape returns to focused-`Viewing`, parking focus on the block itself.
//!
//! Only one block can be in `Editing` at a time — GPUI's focus system enforces
//! this naturally (a single focused leaf). The outline stored on `Page` is the
//! source of truth; the `TextInput`'s buffer is flushed to the outline on every
//! change (and again on blur, when the input is dropped), so there is no hidden
//! state to drift out of sync and every save path sees in-flight edits (#38).

use chrono::{Datelike, Local, NaiveDate};
use gpui::{
    actions, anchored, deferred, div, prelude::*, px, Anchor, AnyElement, App, AppContext, Context,
    Div, ElementId, Entity, EntityInputHandler, EventEmitter, FocusHandle, Focusable, IntoElement,
    KeyBinding, MouseButton, ParentElement, Render, ScrollEvent, ScrollHandle, SharedString,
    Stateful, Styled, Subscription, Window,
};

use crate::assets::{self, ImagePaste};
use crate::block_render::{lower, render_block, theme, BlockNode};
use crate::date_picker::DatePicker;
use crate::goto_word::{self, JumpSource};
use crate::journal;
use crate::outline::{self, BlockId, Outline};
use crate::page::{Page, PageEvent};
use crate::page_completion::{self, CompletionState, Trigger};
use crate::page_links::{LinkIndex, PageLinkExt};
use crate::slash_commands::{self, Action};
use crate::text_input::{
    Backspace, Paste, PendingVerticalPlacement, TextInput, TextInputEvent, VerticalDirection,
    VerticalMovementOutcome,
};

actions!(block_view, [BeginEditing, MoveCaretUp, MoveCaretDown]);

// The popup list's geometry: it shows `LIST_ROWS` rows and scrolls the rest.
const ROW_LINE: f32 = 24.0;
const ROW_PADDING: f32 = 2.0;
const ROW_GAP: f32 = 2.0;
const LIST_ROWS: f32 = 10.0;
const LIST_HEIGHT: f32 = LIST_ROWS * (ROW_LINE + 2.0 * ROW_PADDING + ROW_GAP) - ROW_GAP;

/// Registers block-level key bindings. Enter is limited to viewing mode, while
/// plain Up/Down bubble from the focused input through the editing context.
pub fn bind_keys(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("enter", BeginEditing, Some("BlockView && !editing")),
        KeyBinding::new("up", MoveCaretUp, Some("BlockView && editing")),
        KeyBinding::new("down", MoveCaretDown, Some("BlockView && editing")),
    ]);
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct AdjacentEditRequest {
    pub(crate) direction: VerticalDirection,
    pub(crate) preferred_screen_x: gpui::Pixels,
}

/// Events emitted by `BlockView` to its parent (typically `OutlineView`).
#[derive(Debug, Clone)]
pub(crate) enum BlockViewEvent {
    /// The user pressed Enter and a new sibling was inserted after (or, with
    /// the caret at the start, before) `self.block_id`. The parent should mount the view for the newly
    /// created block and put it into editing.
    FocusRequested(BlockId),
    /// Vertical caret movement passed the first or last visual row. The
    /// outline resolves the adjacent visible block and preserves screen x.
    AdjacentEditRequested(AdjacentEditRequest),
    /// Backspace with the caret at the very start. The outline merges this
    /// block into the previous visible one and edits that at the join.
    MergeIntoPrevious,
}

impl EventEmitter<BlockViewEvent> for BlockView {}

/// What floats at the caret of a block being edited. Only one can be open.
#[derive(Debug, PartialEq)]
pub enum Popup {
    /// The `[[Page]]` list or the `/` command menu.
    Completion(CompletionState),
    /// The languages `/code` offers. Its range is what has been typed to
    /// narrow them down.
    Language(CompletionState),
    Calendar(DatePicker),
}

/// The two display modes for a single block. `Editing` carries the live
/// `TextInput` and the two subscriptions that drive the exit transitions
/// (blur and Escape), so every edit cycle replaces them as a unit — there is
/// no way to have a dangling subscription without an input or vice versa.
pub enum BlockMode {
    Viewing,
    Editing {
        input: Entity<TextInput>,
        /// It lives inside `Editing` so "popup open on a block that isn't
        /// being edited" is unrepresentable and every exit path closes it for
        /// free.
        popup: Option<Popup>,
        /// Where the `/` that may show the command menu sits: one typed
        /// during this edit, not dismissed, that the caret hasn't left. A
        /// slash merely passed over opens nothing.
        slash: Option<usize>,
        /// Drops on edit exit. Fires `end_editing` when focus leaves the input.
        _on_blur: Subscription,
        /// Drops on edit exit. Fires on `TextInputEvent::Cancelled` (Escape)
        /// because the blur listener can lag a frame.
        _on_event: Subscription,
        /// Drops on edit exit. Recomputes the popup. Observes the
        /// input rather than subscribing to `Changed` because caret movement
        /// notifies without changing the text, and moving out of `[[foo`
        /// must close the popup.
        _on_input_notify: Subscription,
        /// Drops on edit exit. Fires when the page is replaced from disk.
        _on_reload: Subscription,
    },
}

pub struct BlockView {
    block_id: BlockId,
    page: Entity<Page>,
    focus_handle: FocusHandle,
    mode: BlockMode,
    /// Where the popup list is scrolled to. It follows the highlighted row
    /// only when the list or that row changes, leaving the wheel alone.
    list_scroll: ScrollHandle,
    /// The one block a zoomed-in or linked-reference view is rooted at, set
    /// by the outline each render. Enter nests new blocks under it, since a
    /// sibling would land outside the view.
    scope_root: bool,
    /// The markdown last shown and what it lowered to. Lowering is a full
    /// parse and `render` runs on every keystroke, so it is redone only when
    /// the text changes.
    lowered: (String, Vec<BlockNode>),
    /// How many times this view has parsed its markdown.
    #[cfg(test)]
    lowerings: usize,
    _on_focus: Subscription,
    /// Re-render on wrapper blur so the focus ring clears (#42).
    _on_self_blur: Subscription,
    _page_sub: Subscription,
    /// Missing/existing page-link styling changes when targets are created.
    _link_index_sub: Option<Subscription>,
}

impl BlockView {
    pub fn new(
        block_id: BlockId,
        page: Entity<Page>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus_handle = cx.focus_handle();
        // Focus only draws the ring (#42) — editing is an explicit
        // transition via click or `enter`, never a focus side effect.
        let on_focus = cx.on_focus(&focus_handle, window, |_, _, cx| cx.notify());
        let on_self_blur = cx.on_blur(&focus_handle, window, |_, _, cx| cx.notify());
        // Re-render when the page outline changes (e.g., another block was
        // edited) so our rendered markdown stays current.
        let page_sub = cx.observe(&page, |_, _, cx| cx.notify());
        let link_index_sub = cx
            .has_global::<LinkIndex>()
            .then(|| cx.observe_global::<LinkIndex>(|_, cx| cx.notify()));

        Self {
            block_id,
            page,
            focus_handle,
            mode: BlockMode::Viewing,
            list_scroll: ScrollHandle::new(),
            scope_root: false,
            lowered: Default::default(),
            #[cfg(test)]
            lowerings: 0,
            _on_focus: on_focus,
            _on_self_blur: on_self_blur,
            _page_sub: page_sub,
            _link_index_sub: link_index_sub,
        }
    }

    pub fn set_scope_root(&mut self, scope_root: bool) {
        self.scope_root = scope_root;
    }

    #[must_use]
    pub fn block_id(&self) -> BlockId {
        self.block_id
    }

    #[must_use]
    pub fn mode(&self) -> &BlockMode {
        &self.mode
    }

    #[must_use]
    pub fn is_editing(&self) -> bool {
        matches!(self.mode, BlockMode::Editing { .. })
    }

    /// Whether this block or its editor holds focus. Compares focus handles
    /// directly rather than using `contains_focused`, which walks the last
    /// *rendered* frame — an editor mounted and focused since then isn't in
    /// it yet.
    #[must_use]
    pub fn holds_focus(&self, window: &Window, cx: &App) -> bool {
        self.focus_handle.is_focused(window)
            || matches!(&self.mode, BlockMode::Editing { input, .. }
                if input.focus_handle(cx).is_focused(window))
    }

    /// Whether this block is being edited with a bare caret at offset 0.
    #[must_use]
    pub fn caret_at_start(&self, cx: &App) -> bool {
        matches!(&self.mode, BlockMode::Editing { input, .. }
            if input.read(cx).selected_range() == (0..0))
    }

    pub(crate) fn begin_editing(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.begin_editing_with_placement(None, window, cx);
    }

    pub(crate) fn begin_editing_at(
        &mut self,
        placement: PendingVerticalPlacement,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.begin_editing_with_placement(Some(placement), window, cx);
    }

    /// Starts editing with `range` of the block's text selected.
    pub(crate) fn begin_editing_selecting(
        &mut self,
        range: std::ops::Range<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.begin_editing(window, cx);
        if let BlockMode::Editing { input, .. } = &self.mode {
            input.update(cx, |input, cx| input.select_range(range, cx));
        }
    }

    fn begin_editing_with_placement(
        &mut self,
        placement: Option<PendingVerticalPlacement>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if matches!(self.mode, BlockMode::Editing { .. }) {
            return;
        }
        let text = self
            .page
            .read(cx)
            .outline()
            .get(self.block_id)
            .unwrap_or("")
            .to_string();
        let input = cx.new(|cx| {
            let mut input = TextInput::with_wrapped_content(cx, "", text);
            if let Some(placement) = placement {
                input.set_pending_vertical_placement(placement);
            }
            input
        });
        // Each edit session starts its own undo step.
        self.page.update(cx, |p, _| p.end_typing_group());
        let input_focus = input.focus_handle(cx);
        let on_blur = cx.on_blur(&input_focus, window, |this, window, cx| {
            this.end_editing(window, cx);
            // Switching apps blurs too, but leaves focus on the input just
            // dropped, so park it on the block as Escape does.
            if !window.is_window_active() {
                window.focus(&this.focus_handle, cx);
            }
        });
        let on_event = cx.subscribe_in(&input, window, |this, input, event, window, cx| {
            match event {
                // Escape returns to focused-Viewing on this block (#42), so
                // the block stays visibly selected and window-level bindings
                // (ctrl-s etc.) keep dispatching through the focus chain.
                TextInputEvent::Cancelled => {
                    // The completion popup swallows the first Escape: it is a
                    // transient layer over the edit, so dismissing it must not
                    // also throw the user out of the block.
                    if this.close_popup(cx) {
                        return;
                    }
                    this.end_editing_inner(cx);
                    window.focus(&this.focus_handle, cx);
                }
                // Enter finishes the block, except with the caret inside a
                // code fence (closed or not) — there it breaks the line (#62).
                TextInputEvent::Submitted => {
                    if this.accept_popup(cx) {
                        return;
                    }
                    let (content, selection) = {
                        let input = input.read(cx);
                        (input.content().clone(), input.selected_range())
                    };
                    // Enter in front of the text opens a new block above,
                    // pushing this one down; there is no above for a
                    // view's root, so it opens one below instead.
                    if selection == (0..0) && !content.is_empty() {
                        if this.scope_root {
                            this.insert_sibling(cx, |p, id, cx| p.insert_first_child(id, "", cx));
                        } else {
                            this.insert_sibling(cx, |p, id, cx| p.insert_block_before(id, "", cx));
                        }
                    } else if outline::has_open_fence(&content[..selection.start]) {
                        input.update(cx, |input, cx| input.insert_newline(window, cx));
                    } else {
                        this.split_at(selection, cx);
                    }
                }
                // shift-enter always breaks the line.
                TextInputEvent::SubmittedNow => {
                    input.update(cx, |input, cx| input.insert_newline(window, cx));
                }
                // Flush every keystroke to the page so all save paths
                // (ctrl-s, page-switch autosave, quit-save) see the
                // in-flight text (#38). `set_block_text` is a no-op on
                // identical text, so this cannot spuriously dirty the
                // page (#39).
                TextInputEvent::Changed(text) => {
                    let block_id = this.block_id;
                    let text = text.to_string();
                    this.page
                        .update(cx, |p, cx| p.set_block_text(block_id, text, cx));
                    Self::autopair_page_link(input, cx);
                    this.note_typed_slash(input, cx);
                }
            }
        });
        let on_input_notify = cx.observe(&input, |this, input, cx| {
            this.refresh_popup(&input, cx);
        });
        let page = self.page.clone();
        let on_reload = cx.subscribe_in(&page, window, |this, _, event, window, cx| {
            // Not `end_editing`: the editor holds the text from before the
            // outside change, and flushing it would write that back.
            if matches!(event, PageEvent::Reloaded) && this.take_input_on_exit().is_some() {
                window.focus(&this.focus_handle, cx);
                cx.notify();
            }
        });
        window.focus(&input_focus, cx);
        self.mode = BlockMode::Editing {
            input,
            popup: None,
            slash: None,
            _on_blur: on_blur,
            _on_event: on_event,
            _on_input_notify: on_input_notify,
            _on_reload: on_reload,
        };
        cx.notify();
    }

    /// Closes `[[` with `]]` so the link is well-formed the moment the popup
    /// opens, leaving the caret between the pairs.
    ///
    /// Driven from `Changed` rather than the completion refresh so it can only
    /// fire on an actual edit: parking the caret inside an existing `[[foo]]`
    /// also opens a popup with an empty query, and must not insert anything.
    fn autopair_page_link(input: &Entity<TextInput>, cx: &mut Context<Self>) {
        let (content, selection) = {
            let input = input.read(cx);
            (input.content().clone(), input.selected_range())
        };
        if !selection.is_empty() {
            return;
        }
        let caret = selection.start;
        if !content[..caret].ends_with("[[") || content[caret..].starts_with("]]") {
            return;
        }
        input.update(cx, |input, cx| {
            input.replace_range(caret..caret, "]]", 0, cx);
        });
    }

    /// Lets the command menu open for a `/` the edit left the caret after.
    fn note_typed_slash(&mut self, input: &Entity<TextInput>, cx: &mut Context<Self>) {
        let BlockMode::Editing { slash, .. } = &mut self.mode else {
            return;
        };
        let input = input.read(cx);
        let selection = input.selected_range();
        if !selection.is_empty() {
            return;
        }
        if let Some(trigger) = slash_commands::trigger_at(input.content(), selection.start) {
            if trigger.query.is_empty() {
                *slash = Some(trigger.range.start);
            }
        }
    }

    /// Recomputes the popup from the editor's text and caret.
    fn refresh_popup(&mut self, input: &Entity<TextInput>, cx: &mut Context<Self>) {
        let (content, selection) = {
            let input = input.read(cx);
            (input.content().clone(), input.selected_range())
        };
        let BlockMode::Editing { popup, slash, .. } = &mut self.mode else {
            return;
        };
        let previous = match popup {
            Some(Popup::Calendar(picker)) if picker.still_applies(&content, &selection) => return,
            Some(Popup::Completion(state) | Popup::Language(state)) => {
                Some((state.range.clone(), state.selected))
            }
            Some(Popup::Calendar(_)) | None => None,
        };
        // Repainting the input re-notifies without moving the caret; keep the
        // highlighted row so the popup doesn't flick back to the top under the
        // user.
        let keep_selection = |mut state: CompletionState| {
            if let Some((range, selected)) = &previous {
                if *range == state.range {
                    state.selected = (*selected).min(state.candidates.len() - 1);
                }
            }
            state
        };

        let caret = selection.is_empty().then_some(selection.start);
        // The language list stays for as long as a tag is being typed into it.
        let language = match popup {
            Some(Popup::Language(state)) => caret
                .and_then(|caret| slash_commands::language_at(&content, state.range.start, caret)),
            _ => None,
        };
        let next = if let Some(trigger) = language {
            Some(Popup::Language(keep_selection(CompletionState::languages(
                &trigger,
            ))))
        } else {
            let command = caret.and_then(|caret| slash_commands::trigger_at(&content, caret));
            if command.as_ref().map(|trigger| trigger.range.start) != *slash {
                *slash = None;
            }
            // Inside a `[[` the page list wins over the command menu.
            let state = match caret.and_then(|caret| page_completion::trigger_at(&content, caret)) {
                Some(trigger) => CompletionState::new(&trigger, &Self::completion_names(cx)),
                None => command
                    .filter(|_| slash.is_some())
                    .and_then(|trigger| CompletionState::slash(&trigger)),
            };
            state.map(keep_selection).map(Popup::Completion)
        };

        if *popup != next {
            if let Some(Popup::Completion(state) | Popup::Language(state)) = &next {
                self.list_scroll.scroll_to_item(state.selected);
            }
            *popup = next;
            cx.notify();
        }
    }

    /// The page names offered. The index is an optional global — tests that
    /// don't seed it still get the "New page" row.
    fn completion_names(cx: &App) -> Vec<SharedString> {
        cx.try_global::<LinkIndex>()
            .map_or_default(LinkIndex::page_names)
    }

    /// Dismisses the popup. Returns whether there was one to dismiss, which is
    /// how Escape decides between closing the popup and leaving edit mode.
    fn close_popup(&mut self, cx: &mut Context<Self>) -> bool {
        let BlockMode::Editing { popup, slash, .. } = &mut self.mode else {
            return false;
        };
        let had_popup = popup.take().is_some();
        if had_popup {
            *slash = None;
            cx.notify();
        }
        had_popup
    }

    /// Splices the highlighted candidate over the trigger, or runs the
    /// highlighted command. Returns whether a popup was open, which is how
    /// Enter decides between accepting and its usual "finish this block"
    /// meaning. An open calendar takes Enter and stays.
    fn accept_popup(&mut self, cx: &mut Context<Self>) -> bool {
        let BlockMode::Editing {
            input,
            popup,
            slash,
            ..
        } = &mut self.mode
        else {
            return false;
        };
        let state = match popup {
            Some(Popup::Completion(state) | Popup::Language(state)) => state.clone(),
            Some(Popup::Calendar(_)) => return true,
            None => return false,
        };
        let input = input.clone();
        cx.notify();

        if let Some(command) = state.command() {
            *popup = None;
            *slash = None;
            let today = journal::today();
            match command.action(today) {
                Action::Link(date) => self.insert_date_link(&input, state.range, date, cx),
                Action::PickDate => {
                    let text = input.read(cx).content().clone();
                    *popup = Some(Popup::Calendar(DatePicker::new(state.range, text, today)));
                }
                Action::Time => {
                    let time = Local::now().format("%H:%M").to_string();
                    self.insert_as_one_step(&input, state.range, &time, time.len(), cx);
                }
                Action::Restyle(style) => {
                    let content = input.read(cx).content().clone();
                    let (styled, caret) = slash_commands::restyle(&content, &state.range, style);
                    self.insert_as_one_step(&input, 0..content.len(), &styled, caret, cx);
                }
                Action::CalcBlock => self.insert_fence(&input, &state.range, "calc", cx),
                Action::CodeBlock => {
                    // The command goes; what is typed in its place narrows the list.
                    let start = state.range.start;
                    self.list_scroll.scroll_to_item(0);
                    *popup = Some(Popup::Language(CompletionState::languages(&Trigger {
                        range: start..start,
                        query: String::new(),
                    })));
                    input.update(cx, |input, cx| input.replace_range(state.range, "", 0, cx));
                }
            }
            return true;
        }

        if let Some(language) = state.language() {
            *popup = None;
            self.insert_fence(&input, &state.range, language, cx);
            return true;
        }

        *popup = None;
        let Some(insertion) = state.insertion() else {
            return false;
        };

        let mut range = state.range;
        let content = input.read(cx).content().clone();
        // Swallow the auto-paired `]]` so accepting yields `[[Name]]` rather
        // than `[[Name]]]]`.
        if content[range.end..].starts_with("]]") {
            range.end += 2;
        }
        let caret = insertion.len();
        input.update(cx, |input, cx| {
            input.replace_range(range, &insertion, caret, cx);
        });
        true
    }

    /// Replaces `range` with a link to `date`'s journal.
    fn insert_date_link(
        &mut self,
        input: &Entity<TextInput>,
        range: std::ops::Range<usize>,
        date: NaiveDate,
        cx: &mut Context<Self>,
    ) {
        let link = format!("[[{}]]", date.format("%Y-%m-%d"));
        self.insert_as_one_step(input, range, &link, link.len(), cx);
    }

    /// Replaces `range` with a `language` code fence and puts the caret in it.
    fn insert_fence(
        &mut self,
        input: &Entity<TextInput>,
        range: &std::ops::Range<usize>,
        language: &str,
        cx: &mut Context<Self>,
    ) {
        let fence = slash_commands::fence(input.read(cx).content(), range, language);
        self.insert_as_one_step(input, fence.range, &fence.text, fence.caret, cx);
    }

    /// Splices `text` over `range` as an undo step of its own rather than part
    /// of the typing around it.
    fn insert_as_one_step(
        &mut self,
        input: &Entity<TextInput>,
        range: std::ops::Range<usize>,
        text: &str,
        caret_in_text: usize,
        cx: &mut Context<Self>,
    ) {
        let content = input.update(cx, |input, cx| {
            input.replace_range(range, text, caret_in_text, cx);
            input.content().to_string()
        });
        // Flushed here, not left to `Changed`, to close the step around it.
        let block_id = self.block_id;
        self.page.update(cx, |p, cx| {
            p.end_typing_group();
            p.set_block_text(block_id, content, cx);
            p.end_typing_group();
        });
    }

    fn accept_completion_row(&mut self, row: usize, cx: &mut Context<Self>) {
        if let BlockMode::Editing {
            popup: Some(Popup::Completion(state) | Popup::Language(state)),
            ..
        } = &mut self.mode
        {
            state.selected = row;
        }
        self.accept_popup(cx);
    }

    fn pick_date(&mut self, date: NaiveDate, cx: &mut Context<Self>) {
        let BlockMode::Editing { input, popup, .. } = &mut self.mode else {
            return;
        };
        let Some(Popup::Calendar(picker)) = popup else {
            return;
        };
        let (input, range) = (input.clone(), picker.range.clone());
        *popup = None;
        self.insert_date_link(&input, range, date, cx);
        cx.notify();
    }

    fn update_calendar(&mut self, cx: &mut Context<Self>, change: impl FnOnce(&mut DatePicker)) {
        if let BlockMode::Editing {
            popup: Some(Popup::Calendar(picker)),
            ..
        } = &mut self.mode
        {
            change(picker);
            cx.notify();
        }
    }

    /// Up/Down drive the popup while it is open; only otherwise do they move
    /// the caret between visual rows.
    fn move_popup_selection(
        &mut self,
        direction: VerticalDirection,
        cx: &mut Context<Self>,
    ) -> bool {
        let BlockMode::Editing {
            popup: Some(popup), ..
        } = &mut self.mode
        else {
            return false;
        };
        if let Popup::Completion(state) | Popup::Language(state) = popup {
            match direction {
                VerticalDirection::Up => state.select_up(),
                VerticalDirection::Down => state.select_down(),
            }
            self.list_scroll.scroll_to_item(state.selected);
            cx.notify();
        }
        true
    }

    fn move_caret_vertical(&mut self, direction: VerticalDirection, cx: &mut Context<Self>) {
        if self.move_popup_selection(direction, cx) {
            return;
        }
        let BlockMode::Editing { input, .. } = &self.mode else {
            return;
        };
        let outcome = input.update(cx, |input, cx| input.move_vertical(direction, cx));
        if let VerticalMovementOutcome::Adjacent {
            direction,
            preferred_screen_x,
        } = outcome
        {
            cx.emit(BlockViewEvent::AdjacentEditRequested(AdjacentEditRequest {
                direction,
                preferred_screen_x,
            }));
        }
    }

    fn end_editing(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        self.end_editing_inner(cx);
    }

    /// Take the live `TextInput` from `mode` (transitioning to `Viewing`) and
    /// return it. Drops the blur/event subscriptions atomically.
    fn take_input_on_exit(&mut self) -> Option<Entity<TextInput>> {
        match std::mem::replace(&mut self.mode, BlockMode::Viewing) {
            BlockMode::Editing { input, .. } => Some(input),
            BlockMode::Viewing => None,
        }
    }

    /// Ends the edit and splits the block at `at`: the text before stays, the
    /// text after moves into a new sibling below (after any children), or a
    /// first child for a view's root, and
    /// the parent view is asked to edit that sibling. Selected text is
    /// dropped, as typing over it would.
    fn split_at(&mut self, at: std::ops::Range<usize>, cx: &mut Context<Self>) {
        let Some(input) = self.take_input_on_exit() else {
            return;
        };
        let content = input.read(cx).content();
        let head = content[..at.start].trim_end().to_string();
        let tail = content[at.end..].trim().to_string();
        let block_id = self.block_id;
        let into_child = self.scope_root;
        let new_id = self.page.update(cx, |p, cx| {
            let new_id = p.split_block(block_id, head, tail, into_child, cx);
            p.split_bullet_lines(block_id, cx);
            new_id
        });
        cx.notify();
        if let Some(new_id) = new_id {
            cx.emit(BlockViewEvent::FocusRequested(new_id));
        }
    }

    /// Flush the in-progress edit, insert an empty sibling next to this block
    /// with `insert` (e.g. `Page::insert_block_before`), and ask the parent
    /// view to focus the new block.
    fn insert_sibling(
        &mut self,
        cx: &mut Context<Self>,
        insert: impl FnOnce(&mut Page, BlockId, &mut Context<Page>) -> Option<BlockId>,
    ) {
        let Some(input) = self.take_input_on_exit() else {
            return;
        };
        let text = finished_text(&input, cx);
        let block_id = self.block_id;
        let new_id = self.page.update(cx, |p, cx| {
            p.set_block_text(block_id, text, cx);
            p.split_bullet_lines(block_id, cx);
            insert(p, block_id, cx)
        });
        cx.notify();
        if let Some(new_id) = new_id {
            cx.emit(BlockViewEvent::FocusRequested(new_id));
        }
    }

    /// Pastes clipboard outline markdown (a copied bullet with its children)
    /// as real blocks: the edit ends, the blocks land in the outline, and this
    /// block keeps focus. Pasted images are saved to `assets/` and their links
    /// typed at the caret. Anything else falls through to the `TextInput`.
    fn paste_blocks(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match assets::paste_from_clipboard(cx) {
            ImagePaste::NotImages => {}
            ImagePaste::Failed => return cx.stop_propagation(),
            ImagePaste::Saved(links) => {
                cx.stop_propagation();
                if let BlockMode::Editing { input, .. } = &self.mode {
                    input.update(cx, |input, cx| {
                        input.replace_text_in_range(None, &links, window, cx);
                    });
                }
                return;
            }
        }
        let Some(pasted) = cx
            .read_from_clipboard()
            .and_then(|item| item.text())
            .and_then(|text| Outline::parse_pasted(&text))
        else {
            return;
        };
        cx.stop_propagation();
        self.end_editing_inner(cx);
        let block_id = self.block_id;
        self.page
            .update(cx, |p, cx| p.paste_blocks(block_id, pasted, cx));
        window.focus(&self.focus_handle, cx);
    }

    pub(crate) fn end_editing_inner(&mut self, cx: &mut Context<Self>) {
        let Some(input) = self.take_input_on_exit() else {
            return;
        };
        let text = finished_text(&input, cx);
        let block_id = self.block_id;
        self.page.update(cx, |p, cx| {
            p.set_block_text(block_id, text, cx);
            p.split_bullet_lines(block_id, cx);
        });
        cx.notify();
    }
}

/// The block's text as an edit leaves it: trailing whitespace is trimmed.
fn finished_text(input: &Entity<TextInput>, cx: &App) -> String {
    input.read(cx).content().trim_end().to_string()
}

impl Focusable for BlockView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl BlockView {
    /// The popup, anchored under the caret. Returns `None` unless one is open.
    ///
    /// The caret rectangle comes from the input's *painted* layout, so on the
    /// frame the popup opens it trails the buffer by the characters just
    /// typed; the next frame corrects it. Before the first paint there is no
    /// rectangle at all, and `anchored` falls back to laying the popup out
    /// where it sits in the tree — directly under the block.
    fn render_popup(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let BlockMode::Editing {
            input,
            popup: Some(popup),
            ..
        } = &self.mode
        else {
            return None;
        };

        let content = match popup {
            Popup::Completion(state) | Popup::Language(state) => self.render_completion(state, cx),
            Popup::Calendar(picker) => Self::render_calendar(picker, cx),
        };

        let caret = input.read(cx).caret_bounds();
        Some(
            deferred(
                anchored()
                    .anchor(Anchor::TopLeft)
                    .snap_to_window_with_margin(px(8.0))
                    .when_some(caret, |el, caret| el.position(caret.bottom_left()))
                    .child(content),
            )
            // Paint above the blocks below this one, and outside the outline's
            // scroll container.
            .with_priority(1)
            .into_any_element(),
        )
    }

    /// The box every popup sits in.
    fn popup_frame() -> Div {
        div()
            .flex()
            .flex_col()
            .gap_0p5()
            .bg(theme::overlay_bg())
            .border_1()
            .border_color(theme::overlay_border())
            .rounded_md()
            .p_1()
            // Keep clicks on the popup from reaching the blocks it covers.
            .occlude()
    }

    fn render_completion(&self, state: &CompletionState, cx: &mut Context<Self>) -> Div {
        let mut list = div()
            .id("completion-list")
            .debug_selector(|| "completion-list".to_string())
            .flex()
            .flex_col()
            .gap(px(ROW_GAP))
            .max_h(px(LIST_HEIGHT))
            .overflow_y_scroll()
            .track_scroll(&self.list_scroll);
        for row in 0..state.candidates.len() {
            let Some(label) = state.label(row) else {
                continue;
            };
            let (bg_color, fg_color) = if row == state.selected {
                (theme::row_selected(), theme::row_selected_fg())
            } else {
                (theme::row_bg(), theme::header_fg())
            };
            list = list.child(
                div()
                    .id(ElementId::Name(SharedString::from(format!(
                        "block-completion-row-{row}"
                    ))))
                    .debug_selector(move || format!("completion-row-{row}"))
                    .cursor_pointer()
                    // Shrinking to fit is what would stop the list scrolling.
                    .flex_shrink_0()
                    .px_2()
                    .py(px(ROW_PADDING))
                    .line_height(px(ROW_LINE))
                    .rounded_sm()
                    .bg(bg_color)
                    .text_color(fg_color)
                    .child(label)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.accept_completion_row(row, cx);
                    })),
            );
        }
        Self::popup_frame()
            .min_w(px(220.0))
            .max_w(px(420.0))
            .child(list)
    }

    fn render_calendar(picker: &DatePicker, cx: &mut Context<Self>) -> Div {
        // Definite widths: percentages misbehave in nested containers.
        const CELL: f32 = 30.0;
        let cell = || div().w(px(CELL)).flex().justify_center().rounded_sm();
        let row = || div().flex().w(px(CELL * 7.0));
        let arrow = |name: &'static str, label: &'static str| -> Stateful<Div> {
            cell()
                .id(name)
                .debug_selector(move || name.to_string())
                .cursor_pointer()
                .text_color(theme::control_fg())
                .hover(|style| style.bg(theme::row_hover()))
                .child(label)
        };

        let header = row()
            .justify_between()
            .child(
                arrow("calendar-previous", "‹").on_click(cx.listener(|this, _, _, cx| {
                    cx.stop_propagation();
                    this.update_calendar(cx, DatePicker::show_previous_month);
                })),
            )
            .child(
                div()
                    .text_color(theme::overlay_title_fg())
                    .child(picker.month().format("%B %Y").to_string()),
            )
            .child(
                arrow("calendar-next", "›").on_click(cx.listener(|this, _, _, cx| {
                    cx.stop_propagation();
                    this.update_calendar(cx, DatePicker::show_next_month);
                })),
            );

        let weekdays = row().children(
            ["Su", "Mo", "Tu", "We", "Th", "Fr", "Sa"]
                .map(|name| cell().text_color(theme::fg_muted()).child(name)),
        );

        let today = journal::today();
        let month = picker.month().month();
        let days: Vec<NaiveDate> = picker.days().collect();
        let weeks = days.chunks(7).map(|week| {
            row().children(week.iter().map(|&date| {
                let fg = if date.month() == month {
                    theme::header_fg()
                } else {
                    theme::fg_muted()
                };
                cell()
                    .id(ElementId::Name(format!("calendar-day-{date}").into()))
                    .debug_selector(move || format!("calendar-day-{date}"))
                    .cursor_pointer()
                    .border_1()
                    .border_color(if date == today {
                        theme::accent()
                    } else {
                        theme::transparent()
                    })
                    .text_color(fg)
                    .hover(|style| style.bg(theme::row_hover()))
                    .child(date.day().to_string())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.pick_date(date, cx);
                    }))
            }))
        });

        Self::popup_frame()
            .debug_selector(|| "calendar".to_string())
            .child(header)
            .child(weekdays)
            .children(weeks)
            .on_scroll(cx.listener(|this, event: &ScrollEvent, _, cx| {
                cx.stop_propagation();
                this.update_calendar(cx, |picker| picker.scroll(event.delta));
            }))
    }
}

impl Render for BlockView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let content: AnyElement = if let BlockMode::Editing { input, .. } = &self.mode {
            input.clone().into_any_element()
        } else {
            let text = self
                .page
                .read(cx)
                .outline()
                .get(self.block_id)
                .unwrap_or("");
            if text.is_empty() {
                div()
                    .text_color(theme::fg_muted())
                    .italic()
                    .child(SharedString::from("(empty — click to edit)"))
                    .into_any_element()
            } else {
                let page_link_ext = PageLinkExt;
                let extensions: [&dyn crate::block_render::InlineExtension; 1] = [&page_link_ext];
                if self.lowered.0 != text {
                    self.lowered = (text.to_string(), lower(text, &extensions));
                    #[cfg(test)]
                    {
                        self.lowerings += 1;
                    }
                }
                let jump = goto_word::is_collecting(cx)
                    .then(|| JumpSource::new(cx.entity().downgrade(), &self.lowered.0));
                render_block(self.lowered.1.clone(), &extensions, jump, window, cx)
            }
        };

        // Focus ring (#42): a focused-but-viewing block is outlined so the
        // selection is visible without mounting an editor. While editing the
        // TextInput holds focus, so the ring drops out on its own. The border
        // is always present (transparent when unfocused) to avoid a 1px
        // layout shift on focus.
        let focused = self.focus_handle.is_focused(window) && !self.is_editing();
        let ring = if focused {
            theme::accent()
        } else {
            theme::transparent()
        };

        // Drive the edit transition directly from the click. `begin_editing`
        // is idempotent — when already editing, the click falls through to
        // the TextInput's own mouse_down (which positions the caret).
        //
        // `window.prevent_default()` suppresses the auto-focus listener that
        // `track_focus` installs on any focusable element (see gpui div.rs:
        // `tracked_focus_handle` auto-focus on bubble). Without it, that
        // listener fires *after* `begin_editing` and re-focuses the wrapper's
        // own handle, stealing focus from the freshly mounted TextInput — the
        // box turns white but the cursor never appears until a second click.
        // The `editing` flag lets outline-op bindings scope themselves to
        // "BlockView && !editing" (#44): the wrapper is an ancestor of the
        // TextInput, so without the flag, structural keys the input doesn't
        // bind could trigger outline ops mid-edit. Plain Up/Down are
        // explicitly rebound for visual-row navigation in edit mode.
        let key_context = if self.is_editing() {
            "BlockView editing"
        } else {
            "BlockView"
        };

        let block_id = self.block_id;
        div()
            // A name for tests to click; `debug_selector` compiles away
            // outside them.
            .debug_selector(move || format!("block-view-{block_id:?}"))
            .track_focus(&self.focus_handle)
            .key_context(key_context)
            .on_action(cx.listener(|this, _: &BeginEditing, window, cx| {
                this.begin_editing(window, cx);
            }))
            // Capture, so a block paste is decided before the input's own
            // plain-text paste runs.
            .capture_action(cx.listener(|this, _: &Paste, window, cx| {
                this.paste_blocks(window, cx);
            }))
            // Capture, so Backspace at the start is decided before the input
            // treats it as a no-op.
            .capture_action(cx.listener(|this, _: &Backspace, _, cx| {
                if this.caret_at_start(cx) {
                    cx.stop_propagation();
                    cx.emit(BlockViewEvent::MergeIntoPrevious);
                }
            }))
            .on_action(cx.listener(|this, _: &MoveCaretUp, _, cx| {
                this.move_caret_vertical(VerticalDirection::Up, cx);
            }))
            .on_action(cx.listener(|this, _: &MoveCaretDown, _, cx| {
                this.move_caret_vertical(VerticalDirection::Down, cx);
            }))
            // A flex column, not gpui's default block display: taffy sizes a
            // block container by fully laying out its children at max-content
            // width, and that layout can survive into the frame, painting the
            // editor unwrapped past the column.
            .flex()
            .flex_col()
            .flex_1()
            .min_w_0()
            .min_h(px(20.0))
            .py_0p5()
            .px_0p5()
            .border_1()
            .border_color(ring)
            .rounded_sm()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| {
                    this.begin_editing(window, cx);
                    window.prevent_default();
                }),
            )
            .child(content)
            .children(self.render_popup(cx))
    }
}

#[cfg(test)]
impl BlockView {
    pub(crate) fn test_end_editing(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.end_editing(window, cx);
    }

    pub(crate) fn input_focus_handle_for_test(&self, cx: &App) -> Option<FocusHandle> {
        match &self.mode {
            BlockMode::Editing { input, .. } => Some(input.focus_handle(cx)),
            BlockMode::Viewing => None,
        }
    }

    pub(crate) fn lowerings_for_test(&self) -> usize {
        self.lowerings
    }

    pub(crate) fn input_entity_for_test(&self) -> Option<Entity<TextInput>> {
        match &self.mode {
            BlockMode::Editing { input, .. } => Some(input.clone()),
            BlockMode::Viewing => None,
        }
    }

    /// The popup's visible rows, or `None` when no list is open.
    pub(crate) fn completion_labels_for_test(&self) -> Option<Vec<SharedString>> {
        let BlockMode::Editing {
            popup: Some(Popup::Completion(state) | Popup::Language(state)),
            ..
        } = &self.mode
        else {
            return None;
        };
        Some(
            (0..state.candidates.len())
                .filter_map(|row| state.label(row))
                .collect(),
        )
    }

    pub(crate) fn completion_selection_for_test(&self) -> Option<usize> {
        match &self.mode {
            BlockMode::Editing {
                popup: Some(Popup::Completion(state)),
                ..
            } => Some(state.selected),
            _ => None,
        }
    }

    /// The month the calendar shows, or `None` when it is closed.
    pub(crate) fn calendar_month_for_test(&self) -> Option<NaiveDate> {
        match &self.mode {
            BlockMode::Editing {
                popup: Some(Popup::Calendar(picker)),
                ..
            } => Some(picker.month()),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::page::Page;
    use crate::text_input;
    use gpui::{point, Modifiers, TestAppContext};

    /// Smuggles the `Page` back out of `add_window_view`, which only returns
    /// the root view.
    struct TestPage(Entity<Page>);
    impl gpui::Global for TestPage {}

    /// Mounts a `BlockView` as the window root and activates the window.
    /// Focus listeners only fire during `Window::draw`, and only propagate when
    /// the window is active — missing either leaves the listener silent.
    fn mount<'a>(
        cx: &'a mut TestAppContext,
        body: &str,
    ) -> (
        Entity<Page>,
        Entity<BlockView>,
        &'a mut gpui::VisualTestContext,
    ) {
        let body = body.to_string();
        let (bv, vcx) = cx.add_window_view(move |window, cx| {
            text_input::bind_keys(cx);
            super::bind_keys(cx);
            let page = cx.new(|cx| Page::new("foo".into(), &body, cx));
            let block_id = page.read(cx).outline().first_block_id().unwrap();
            cx.set_global(TestPage(page));
            BlockView::new(block_id, cx.global::<TestPage>().0.clone(), window, cx)
        });
        vcx.update(|window, _| window.activate_window());
        vcx.run_until_parked();
        let page = vcx.read(|cx| cx.global::<TestPage>().0.clone());
        (page, bv, vcx)
    }

    /// Like `mount`, but seeds the link index so the `[[` popup has something
    /// to offer: pages `ruff` and `rust`.
    fn mount_with_index<'a>(
        cx: &'a mut TestAppContext,
        body: &str,
    ) -> (
        Entity<Page>,
        Entity<BlockView>,
        &'a mut gpui::VisualTestContext,
    ) {
        let body = body.to_string();
        let (bv, vcx) = cx.add_window_view(move |window, cx| {
            text_input::bind_keys(cx);
            super::bind_keys(cx);

            let mut link_index = LinkIndex::default();
            for name in ["ruff", "rust"] {
                let indexed = cx.new(|cx| Page::new(name.into(), "", cx));
                link_index.reindex_page(
                    indexed.read(cx),
                    &crate::source::NoteSource::Page(name.into()),
                );
            }
            cx.set_global(link_index);

            let page = cx.new(|cx| Page::new("foo".into(), &body, cx));
            let block_id = page.read(cx).outline().first_block_id().unwrap();
            cx.set_global(TestPage(page));
            BlockView::new(block_id, cx.global::<TestPage>().0.clone(), window, cx)
        });
        vcx.update(|window, _| window.activate_window());
        vcx.run_until_parked();
        let page = vcx.read(|cx| cx.global::<TestPage>().0.clone());
        (page, bv, vcx)
    }

    /// Puts an empty block into edit mode through the real keyboard path.
    fn edit_empty_block(
        cx: &mut TestAppContext,
    ) -> (
        Entity<Page>,
        Entity<BlockView>,
        &mut gpui::VisualTestContext,
    ) {
        let (page, bv, cx) = mount_with_index(cx, "- \n");
        focus_block(cx, &bv);
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        (page, bv, cx)
    }

    /// The editor holds the old text, so neither leaving it nor typing on may
    /// write that over what was just loaded.
    #[gpui::test]
    fn a_reload_ends_the_edit_without_flushing_it(cx: &mut TestAppContext) {
        let (page, bv, cx) = mount(cx, "- old\n");
        focus_block(cx, &bv);
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert!(cx.read(|cx| bv.read(cx).is_editing()));

        page.update(cx, |p, cx| p.reload("- from logseq\n", cx));
        cx.run_until_parked();
        cx.simulate_input("typed");
        cx.run_until_parked();

        cx.read(|cx| {
            assert!(!bv.read(cx).is_editing());
            let page = page.read(cx);
            assert_eq!(page.outline().serialize(), "- from logseq\n");
            assert!(!page.dirty());
        });
        let focused = cx.update(|window, cx| bv.read(cx).holds_focus(window, cx));
        assert!(focused, "the block stays focused, as after Escape");
    }

    fn block_text(cx: &mut gpui::VisualTestContext, bv: &Entity<BlockView>) -> String {
        cx.read(|cx| {
            let bv = bv.read(cx);
            bv.input_entity_for_test()
                .expect("still editing")
                .read(cx)
                .content()
                .to_string()
        })
    }

    fn caret(cx: &mut gpui::VisualTestContext, bv: &Entity<BlockView>) -> usize {
        cx.read(|cx| {
            bv.read(cx)
                .input_entity_for_test()
                .expect("still editing")
                .read(cx)
                .selected_range()
                .start
        })
    }

    #[gpui::test]
    fn typing_double_bracket_auto_pairs_and_opens_completion(cx: &mut TestAppContext) {
        let (_page, bv, cx) = edit_empty_block(cx);

        cx.simulate_input("[[");
        cx.run_until_parked();

        assert_eq!(block_text(cx, &bv), "[[]]", "the closing pair is inserted");
        assert_eq!(caret(cx, &bv), 2, "the caret stays between the brackets");
        cx.read(|cx| {
            assert_eq!(
                bv.read(cx).completion_labels_for_test(),
                Some(vec!["ruff".into(), "rust".into()]),
                "an empty query lists every page, with no New row",
            );
        });
    }

    #[gpui::test]
    fn typing_narrows_the_candidates_and_offers_a_new_page(cx: &mut TestAppContext) {
        let (_page, bv, cx) = edit_empty_block(cx);

        cx.simulate_input("[[ru");
        cx.run_until_parked();

        cx.read(|cx| {
            assert_eq!(
                bv.read(cx).completion_labels_for_test(),
                Some(vec!["ruff".into(), "rust".into(), "New page: ru".into()]),
            );
        });
    }

    #[gpui::test]
    fn enter_accepts_the_selected_page_without_leaving_the_block(cx: &mut TestAppContext) {
        let (page, bv, cx) = edit_empty_block(cx);

        cx.simulate_input("[[ru");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();

        assert_eq!(
            block_text(cx, &bv),
            "[[ruff]]",
            "the auto-paired `]]` is consumed rather than doubled",
        );
        assert_eq!(caret(cx, &bv), 8, "the caret lands after the link");
        cx.read(|cx| {
            assert!(bv.read(cx).is_editing(), "accepting stays in the block");
            assert!(
                bv.read(cx).completion_labels_for_test().is_none(),
                "the popup closes on accept",
            );
            assert_eq!(
                page.read(cx).outline().roots.len(),
                1,
                "enter must not also insert a sibling",
            );
        });
    }

    #[gpui::test]
    fn enter_on_the_new_page_row_inserts_the_typed_name(cx: &mut TestAppContext) {
        let (_page, bv, cx) = edit_empty_block(cx);

        cx.simulate_input("[[zzz");
        cx.run_until_parked();
        cx.read(|cx| {
            assert_eq!(
                bv.read(cx).completion_labels_for_test(),
                Some(vec!["New page: zzz".into()]),
                "a query matching nothing still offers the new page",
            );
        });

        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert_eq!(block_text(cx, &bv), "[[zzz]]");
    }

    #[gpui::test]
    fn down_moves_the_completion_selection_not_the_caret(cx: &mut TestAppContext) {
        let (_page, bv, cx) = edit_empty_block(cx);

        cx.simulate_input("[[ru");
        cx.simulate_keystrokes("down");
        cx.run_until_parked();

        assert_eq!(caret(cx, &bv), 4, "the caret did not move");
        cx.read(|cx| {
            assert_eq!(bv.read(cx).completion_selection_for_test(), Some(1));
        });

        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert_eq!(block_text(cx, &bv), "[[rust]]");
    }

    #[gpui::test]
    fn escape_closes_the_popup_before_it_leaves_editing(cx: &mut TestAppContext) {
        let (_page, bv, cx) = edit_empty_block(cx);

        cx.simulate_input("[[ru");
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();

        cx.read(|cx| {
            assert!(
                bv.read(cx).completion_labels_for_test().is_none(),
                "the first escape dismisses the popup",
            );
            assert!(
                bv.read(cx).is_editing(),
                "and leaves the block in edit mode"
            );
        });

        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        cx.update(|window, cx| {
            assert!(!bv.read(cx).is_editing(), "the second escape exits editing");
            assert!(
                bv.read(cx).focus_handle.is_focused(window),
                "and parks focus on the block (#42)",
            );
        });
    }

    #[gpui::test]
    fn moving_the_caret_out_of_the_link_closes_the_popup(cx: &mut TestAppContext) {
        let (_page, bv, cx) = edit_empty_block(cx);

        cx.simulate_input("[[ru");
        cx.run_until_parked();
        cx.read(|cx| assert!(bv.read(cx).completion_labels_for_test().is_some()));

        cx.simulate_keystrokes("home");
        cx.run_until_parked();

        cx.read(|cx| {
            assert!(
                bv.read(cx).completion_labels_for_test().is_none(),
                "no `[[` before the caret means no popup",
            );
        });
    }

    /// A click on a popup row must not first blur the `TextInput` — the blur
    /// listener would `end_editing` and drop the popup before the click ever
    /// reached its handler.
    #[gpui::test]
    fn clicking_a_row_accepts_it_without_ending_the_edit(cx: &mut TestAppContext) {
        let (_page, bv, cx) = edit_empty_block(cx);

        cx.simulate_input("[[ru");
        cx.run_until_parked();

        let row = cx
            .debug_bounds("completion-row-1")
            .expect("the second row painted");
        cx.simulate_click(row.center(), Modifiers::default());
        cx.run_until_parked();

        cx.read(|cx| assert!(bv.read(cx).is_editing(), "the click kept the block open"));
        assert_eq!(block_text(cx, &bv), "[[rust]]", "the clicked row was used");
    }

    #[gpui::test]
    fn a_caret_parked_inside_an_existing_link_does_not_add_brackets(cx: &mut TestAppContext) {
        let (_page, bv, cx) = mount_with_index(cx, "- [[ruff]]\n");
        focus_block(cx, &bv);
        cx.simulate_keystrokes("enter home right right");
        cx.run_until_parked();

        assert_eq!(
            block_text(cx, &bv),
            "[[ruff]]",
            "moving the caret past `[[` is not an edit, so nothing is auto-paired",
        );
        cx.read(|cx| {
            assert_eq!(
                bv.read(cx).completion_labels_for_test(),
                Some(vec!["ruff".into(), "rust".into()]),
                "the popup still opens so the link can be retargeted",
            );
        });
    }

    /// Focuses the block wrapper and settles — the "focused, viewing"
    /// starting state for the keyboard tests below.
    fn focus_block(cx: &mut gpui::VisualTestContext, bv: &Entity<BlockView>) {
        cx.update(|window, cx| {
            let handle = bv.read(cx).focus_handle.clone();
            window.focus(&handle, cx);
        });
        cx.run_until_parked();
    }

    /// The core of #42: focus alone must not mount an editor. The block is
    /// focused-but-viewing (the state the focus ring renders in), and only
    /// an explicit `enter` begins editing.
    #[gpui::test]
    fn focus_alone_does_not_enter_editing(cx: &mut TestAppContext) {
        let (_page, bv, cx) = mount(cx, "- hi\n");

        focus_block(cx, &bv);

        cx.update(|window, cx| {
            assert!(
                !bv.read(cx).is_editing(),
                "focus must highlight, not edit (#42)",
            );
            assert!(
                bv.read(cx).focus_handle.is_focused(window),
                "wrapper keeps focus in the viewing state",
            );
        });

        cx.simulate_keystrokes("enter");
        cx.run_until_parked();

        cx.update(|window, cx| {
            assert!(bv.read(cx).is_editing(), "enter begins editing");
            let input_focus = bv
                .read(cx)
                .input_focus_handle_for_test(cx)
                .expect("input mounted after enter");
            assert!(
                input_focus.is_focused(window),
                "TextInput takes focus once editing starts",
            );
        });
    }

    #[gpui::test]
    fn end_editing_flushes_to_outline(cx: &mut TestAppContext) {
        let (page, bv, cx) = mount(cx, "- hi\n");

        focus_block(cx, &bv);
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();

        cx.update(|window, cx| {
            let input = bv
                .read(cx)
                .input_entity_for_test()
                .expect("input mounted after focus");
            input.update(cx, |i, cx| i.test_replace_all("HI", cx));
            bv.update(cx, |b, cx| b.test_end_editing(window, cx));
        });

        cx.read(|cx| {
            assert!(!bv.read(cx).is_editing(), "end_editing drops the input");
            let block_id = bv.read(cx).block_id;
            assert_eq!(page.read(cx).outline().get(block_id), Some("HI"));
            assert!(page.read(cx).dirty());
        });
    }

    /// Opens the editor on a block whose body is an unclosed calc fence — the
    /// state in which Enter must extend the block rather than end it (#62).
    fn edit_open_fence(
        cx: &mut TestAppContext,
    ) -> (
        Entity<Page>,
        Entity<BlockView>,
        &mut gpui::VisualTestContext,
    ) {
        let (page, bv, cx) = mount(cx, "- ```calc\n");
        focus_block(cx, &bv);
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        (page, bv, cx)
    }

    #[test]
    fn enter_extends_only_an_open_fence() {
        assert!(outline::has_open_fence("```calc"));
        assert!(outline::has_open_fence("  ```"));
        assert!(!outline::has_open_fence("two\nlines"));
        // The parser only opens a fence on a line that starts with ``` (#73).
        assert!(!outline::has_open_fence("use ``` for fences"));
        assert!(!outline::has_open_fence("plain"));
    }

    #[gpui::test]
    fn enter_inside_an_open_fence_adds_a_line_not_a_sibling(cx: &mut TestAppContext) {
        let (page, bv, cx) = edit_open_fence(cx);

        cx.simulate_keystrokes("enter");
        cx.simulate_input("1 + 1");
        cx.run_until_parked();

        cx.read(|cx| {
            assert!(bv.read(cx).is_editing(), "still editing the same block");
            let outline = page.read(cx).outline();
            assert_eq!(outline.roots.len(), 1, "no sibling was inserted");
            assert_eq!(outline.get(bv.read(cx).block_id), Some("```calc\n1 + 1"));
        });
    }

    /// Enter inside a closed fence still adds a line; after the closing
    /// fence it ends the block as usual.
    #[gpui::test]
    fn enter_inside_a_closed_fence_adds_a_line(cx: &mut TestAppContext) {
        let (page, bv, cx) = mount(cx, "- ```calc\n  1 + 1\n  ```\n");
        focus_block(cx, &bv);
        cx.simulate_keystrokes("enter left left left left enter");
        cx.simulate_input("2 + 2");
        cx.run_until_parked();

        cx.read(|cx| {
            assert!(bv.read(cx).is_editing(), "still editing the same block");
            let outline = page.read(cx).outline();
            assert_eq!(outline.roots.len(), 1, "no sibling was inserted");
            assert_eq!(
                outline.get(bv.read(cx).block_id),
                Some("```calc\n1 + 1\n2 + 2\n```")
            );
        });

        cx.simulate_keystrokes("down end enter");
        cx.run_until_parked();
        cx.read(|cx| assert_eq!(page.read(cx).outline().roots.len(), 2));
    }

    #[gpui::test]
    fn escape_flushes_the_whole_multi_line_body(cx: &mut TestAppContext) {
        let (page, bv, cx) = edit_open_fence(cx);

        cx.simulate_keystrokes("enter");
        cx.simulate_input("2 * 3");
        cx.simulate_keystrokes("enter");
        cx.simulate_input("```");
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();

        cx.read(|cx| {
            assert!(!bv.read(cx).is_editing(), "escape leaves editing");
            let outline = page.read(cx).outline();
            assert_eq!(
                outline.get(bv.read(cx).block_id),
                Some("```calc\n2 * 3\n```")
            );
            assert_eq!(outline.serialize(), "- ```calc\n  2 * 3\n  ```\n");
        });
    }

    /// A typed `- ` line can only be stored as a child block, so finishing the
    /// edit makes it one now rather than after the next reload.
    #[gpui::test]
    fn escape_turns_a_typed_bullet_line_into_a_child(cx: &mut TestAppContext) {
        let (page, bv, cx) = mount(cx, "- a\n  b\n");
        focus_block(cx, &bv);
        cx.simulate_keystrokes("enter shift-enter");
        cx.simulate_input("- c");
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();

        cx.read(|cx| {
            let outline = page.read(cx).outline();
            assert_eq!(outline.get(bv.read(cx).block_id), Some("a\nb"));
            assert_eq!(outline.roots[0].children.len(), 1);
            assert_eq!(outline.roots[0].children[0].text, "c");
            assert_eq!(outline.serialize(), "- a\n  b\n  - c\n");
        });
    }

    #[gpui::test]
    fn enter_splits_typed_bullets_before_adding_the_sibling(cx: &mut TestAppContext) {
        let (page, bv, cx) = mount(cx, "- a\n  b\n");
        focus_block(cx, &bv);
        cx.simulate_keystrokes("enter shift-enter");
        cx.simulate_input("- c");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();

        cx.read(|cx| {
            assert_eq!(
                page.read(cx).outline().serialize(),
                "- a\n  b\n  - c\n-\n",
                "the typed bullet is a child and the new sibling follows the block",
            );
        });
    }

    #[gpui::test]
    fn shift_enter_breaks_the_line(cx: &mut TestAppContext) {
        let (page, bv, cx) = mount(cx, "- a\n");
        focus_block(cx, &bv);
        cx.simulate_keystrokes("enter shift-enter");
        cx.simulate_input("b");
        cx.run_until_parked();

        cx.read(|cx| {
            assert!(bv.read(cx).is_editing(), "still editing the same block");
            let outline = page.read(cx).outline();
            assert_eq!(outline.roots.len(), 1, "no sibling was inserted");
            assert_eq!(outline.get(bv.read(cx).block_id), Some("a\nb"));
        });
    }

    /// Plain Enter in a multi-line block (fences closed) starts a new block.
    #[gpui::test]
    fn enter_in_a_multi_line_block_inserts_a_sibling(cx: &mut TestAppContext) {
        let (page, bv, cx) = mount(cx, "- a\n  b\n");
        focus_block(cx, &bv);
        cx.simulate_keystrokes("enter enter");
        cx.run_until_parked();

        cx.read(|cx| assert_eq!(page.read(cx).outline().roots.len(), 2));
    }

    /// `begin_editing` is idempotent: clicking a block that is already being
    /// edited must not remount the `TextInput` (that would drop the caret).
    #[gpui::test]
    fn clicking_editing_block_keeps_same_input(cx: &mut TestAppContext) {
        let (_page, bv, cx) = mount(cx, "- hi\n");

        cx.simulate_click(point(px(20.0), px(20.0)), Modifiers::default());
        cx.run_until_parked();

        let first_input_id = cx.read(|cx| {
            bv.read(cx)
                .input_entity_for_test()
                .expect("input mounted")
                .entity_id()
        });

        cx.simulate_click(point(px(20.0), px(20.0)), Modifiers::default());
        cx.run_until_parked();

        cx.read(|cx| {
            let second_input_id = bv
                .read(cx)
                .input_entity_for_test()
                .expect("input still mounted")
                .entity_id();
            assert_eq!(first_input_id, second_input_id, "no new input created");
        });
    }

    /// Regression test: a single click on a view-mode block must both mount
    /// the `TextInput` *and* leave it focused. The framework's `track_focus`
    /// auto-focus listener (see gpui `div.rs` `tracked_focus_handle` mouse
    /// hook) used to fire after our handler and re-focus the wrapper handle,
    /// leaving the input visibly mounted but cursorless until a second click.
    #[gpui::test]
    fn click_focuses_text_input(cx: &mut TestAppContext) {
        let (_page, bv, cx) = mount(cx, "- hi\n");

        cx.read(|cx| assert!(!bv.read(cx).is_editing()));

        cx.simulate_click(point(px(20.0), px(20.0)), Modifiers::default());
        cx.run_until_parked();

        cx.update(|window, cx| {
            assert!(bv.read(cx).is_editing(), "click should enter edit mode");
            let input_focus = bv
                .read(cx)
                .input_focus_handle_for_test(cx)
                .expect("input mounted after click");
            assert!(
                input_focus.is_focused(window),
                "TextInput must hold focus after the click",
            );
        });
    }

    /// The image is drawn from `assets/`, and like the rest of the block a
    /// click on it opens the editor on the raw link.
    #[gpui::test]
    fn clicking_a_rendered_image_enters_editing(cx: &mut TestAppContext) {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("assets")).unwrap();
        std::fs::copy(
            concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/docs/fixtures/assets/kitchen-sink.png"
            ),
            root.path().join("assets/shot.png"),
        )
        .unwrap();
        let store = crate::store::NotesStore::new(root.path()).unwrap();
        cx.update(|cx| cx.set_global(crate::registry::PageRegistry::new(store)));
        let (_page, bv, cx) = mount(cx, "- ![shot.png](../assets/shot.png)\n");

        let image = cx.debug_bounds("md-image").expect("image rendered");
        assert!(image.size.height > px(0.), "{image:?}");
        cx.simulate_click(image.center(), Modifiers::default());
        cx.run_until_parked();

        assert_eq!(block_text(cx, &bv), "![shot.png](../assets/shot.png)");
    }

    #[gpui::test]
    fn clicking_page_link_does_not_enter_editing(cx: &mut TestAppContext) {
        let (_page, bv, cx) = mount(cx, "- [[Target]] trailing text\n");

        cx.simulate_click(point(px(8.0), px(10.0)), Modifiers::default());
        cx.run_until_parked();

        cx.read(|cx| {
            assert!(
                !bv.read(cx).is_editing(),
                "page-link mouse-down should not bubble into block editing",
            );
        });
    }

    /// Escape exits editing back to focused-Viewing (#42): the input is
    /// dropped and focus parks on the block's own wrapper handle, so the
    /// block stays visibly selected and window-level bindings keep
    /// dispatching. Enter must then be able to re-enter editing.
    #[gpui::test]
    fn escape_returns_to_focused_viewing(cx: &mut TestAppContext) {
        let (_page, bv, cx) = mount(cx, "- hi\n");

        focus_block(cx, &bv);
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert!(
            cx.read(|cx| bv.read(cx).is_editing()),
            "precondition: editing",
        );

        cx.simulate_keystrokes("escape");
        cx.run_until_parked();

        cx.update(|window, cx| {
            assert!(!bv.read(cx).is_editing(), "Escape should exit edit mode");
            assert!(
                bv.read(cx).focus_handle.is_focused(window),
                "Escape must park focus back on the block wrapper",
            );
        });

        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        cx.read(|cx| {
            assert!(
                bv.read(cx).is_editing(),
                "enter re-enters editing from focused-Viewing",
            );
        });
    }

    /// Switching to another app blurs the input and ends the edit, which
    /// drops the focused input. Focus must land on the block, as Escape
    /// does, or nothing is focused on return and no key binding fires.
    #[gpui::test]
    fn switching_apps_mid_edit_returns_to_focused_viewing(cx: &mut TestAppContext) {
        let (_page, bv, cx) = mount(cx, "- hi\n");

        focus_block(cx, &bv);
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert!(
            cx.read(|cx| bv.read(cx).is_editing()),
            "precondition: editing",
        );

        cx.deactivate_window();
        cx.update(|window, _| window.activate_window());
        cx.run_until_parked();

        cx.update(|window, cx| {
            assert!(!bv.read(cx).is_editing(), "leaving the app ends the edit");
            assert!(
                bv.read(cx).focus_handle.is_focused(window),
                "focus must survive the app switch on the block wrapper",
            );
        });
    }

    /// Leaving a block trims its trailing whitespace, whether by Escape or
    /// by Enter into a new block.
    #[gpui::test]
    fn exiting_a_block_trims_trailing_whitespace(cx: &mut TestAppContext) {
        for exit in ["escape", "enter"] {
            let (page, bv, cx) = mount(cx, "- hi\n");
            focus_block(cx, &bv);
            cx.simulate_keystrokes("enter");
            cx.run_until_parked();
            cx.simulate_input(" there  ");
            cx.run_until_parked();

            cx.simulate_keystrokes(exit);
            cx.run_until_parked();

            cx.read(|cx| {
                let block_id = bv.read(cx).block_id;
                assert_eq!(
                    page.read(cx).outline().get(block_id),
                    Some("hi there"),
                    "{exit}",
                );
            });
        }
    }

    /// Regression test for #38: typing must flush to the page's outline on
    /// every `Changed` event, not just on blur/Escape — otherwise ctrl-s and
    /// page-switch autosave persist stale text while the input is focused.
    #[gpui::test]
    fn typing_flushes_to_outline_immediately(cx: &mut TestAppContext) {
        let (page, bv, cx) = mount(cx, "- hi\n");

        focus_block(cx, &bv);
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();

        cx.simulate_input("!!");
        cx.run_until_parked();

        cx.read(|cx| {
            assert!(bv.read(cx).is_editing(), "still mid-edit — no blur yet");
            let block_id = bv.read(cx).block_id;
            assert_eq!(
                page.read(cx).outline().get(block_id),
                Some("hi!!"),
                "outline must reflect the in-flight edit",
            );
            assert!(page.read(cx).dirty(), "typing dirties the page");
        });
    }

    /// Regression test for #39: entering edit mode and leaving it without
    /// typing flushes identical text back to the page, which must not mark
    /// the page dirty (and thus must not trigger a file rewrite).
    #[gpui::test]
    fn edit_and_escape_without_typing_keeps_page_clean(cx: &mut TestAppContext) {
        let (page, bv, cx) = mount(cx, "- hi\n");

        focus_block(cx, &bv);
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert!(
            cx.read(|cx| bv.read(cx).is_editing()),
            "precondition: editing",
        );

        cx.simulate_keystrokes("escape");
        cx.run_until_parked();

        cx.read(|cx| {
            assert!(!bv.read(cx).is_editing(), "escape exits edit mode");
            assert!(
                !page.read(cx).dirty(),
                "untouched edit/escape cycle must not dirty the page",
            );
        });
    }

    fn link(date: NaiveDate) -> String {
        format!("[[{}]]", date.format("%Y-%m-%d"))
    }

    fn labels(
        cx: &mut gpui::VisualTestContext,
        bv: &Entity<BlockView>,
    ) -> Option<Vec<SharedString>> {
        cx.read(|cx| bv.read(cx).completion_labels_for_test())
    }

    fn month(cx: &mut gpui::VisualTestContext, bv: &Entity<BlockView>) -> Option<NaiveDate> {
        cx.read(|cx| bv.read(cx).calendar_month_for_test())
    }

    fn click(cx: &mut gpui::VisualTestContext, selector: &'static str) {
        let bounds = cx.debug_bounds(selector).expect("painted");
        cx.simulate_click(bounds.center(), Modifiers::default());
        cx.run_until_parked();
    }

    #[gpui::test]
    fn a_slash_command_replaces_only_itself_and_undoes_in_one_step(cx: &mut TestAppContext) {
        let (page, bv, cx) = edit_empty_block(cx);

        cx.simulate_input("Follow up /tod");
        cx.run_until_parked();
        assert_eq!(labels(cx, &bv), Some(vec!["Today".into()]));
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();

        let expected = format!("Follow up {}", link(journal::today()));
        assert_eq!(block_text(cx, &bv), expected);
        assert_eq!(caret(cx, &bv), expected.len());
        assert_eq!(labels(cx, &bv), None);

        page.update(cx, Page::undo);
        cx.read(|cx| {
            assert_eq!(page.read(cx).outline().serialize(), "- Follow up /tod\n");
        });
    }

    #[gpui::test]
    fn typing_after_an_inserted_date_is_a_separate_undo_step(cx: &mut TestAppContext) {
        let (page, _bv, cx) = edit_empty_block(cx);

        cx.simulate_input("/today");
        cx.simulate_keystrokes("enter");
        cx.simulate_input("!");
        cx.run_until_parked();

        page.update(cx, Page::undo);
        cx.read(|cx| {
            assert_eq!(
                page.read(cx).outline().serialize(),
                format!("- {}\n", link(journal::today())),
            );
        });
    }

    #[gpui::test]
    fn arrows_pick_another_command_and_clicking_works_too(cx: &mut TestAppContext) {
        let (_page, bv, cx) = edit_empty_block(cx);
        let today = journal::today();

        cx.simulate_input("/to");
        cx.simulate_keystrokes("down enter");
        cx.run_until_parked();
        let tomorrow = link(today.succ_opt().unwrap());
        assert_eq!(block_text(cx, &bv), tomorrow);

        cx.simulate_input(" /yes");
        cx.run_until_parked();
        click(cx, "completion-row-0");
        let yesterday = link(today.pred_opt().unwrap());
        assert_eq!(block_text(cx, &bv), format!("{tomorrow} {yesterday}"));
    }

    #[gpui::test]
    fn ordinary_slashes_and_unknown_commands_leave_enter_alone(cx: &mut TestAppContext) {
        let (page, bv, cx) = edit_empty_block(cx);

        cx.simulate_input("docs/to");
        cx.run_until_parked();
        assert_eq!(labels(cx, &bv), None);
        cx.simulate_input(" /nope");
        cx.run_until_parked();
        assert_eq!(labels(cx, &bv), None);

        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        cx.read(|cx| {
            assert_eq!(page.read(cx).outline().serialize(), "- docs/to /nope\n-\n");
        });
    }

    #[gpui::test]
    fn a_dismissed_menu_stays_closed(cx: &mut TestAppContext) {
        let (_page, bv, cx) = edit_empty_block(cx);

        cx.simulate_input("/to");
        cx.simulate_keystrokes("escape");
        cx.simulate_input("d");
        cx.run_until_parked();

        assert_eq!(labels(cx, &bv), None);
        assert_eq!(block_text(cx, &bv), "/tod", "the text and the editor stay");
    }

    #[gpui::test]
    fn a_slash_already_in_the_text_opens_nothing(cx: &mut TestAppContext) {
        let (_page, bv, cx) = mount(cx, "- see /today\n");
        focus_block(cx, &bv);
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();

        cx.simulate_keystrokes("left right");
        cx.run_until_parked();

        assert_eq!(labels(cx, &bv), None);
    }

    #[gpui::test]
    fn inside_a_link_only_the_page_list_opens(cx: &mut TestAppContext) {
        let (_page, bv, cx) = edit_empty_block(cx);

        cx.simulate_input("[[a /to");
        cx.run_until_parked();

        assert_eq!(labels(cx, &bv), Some(vec!["New page: a /to".into()]));
    }

    #[gpui::test]
    fn a_clicked_day_replaces_the_command_across_a_year_boundary(cx: &mut TestAppContext) {
        let (_page, bv, cx) = mount(cx, "- Meet at noon\n");
        focus_block(cx, &bv);
        cx.simulate_keystrokes("enter home right right right right");
        cx.run_until_parked();
        cx.simulate_input(" /date-picker");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();

        let opened = journal::today().with_day(1).unwrap();
        assert_eq!(month(cx, &bv), Some(opened));
        assert_eq!(block_text(cx, &bv), "Meet /date-picker at noon");

        // Arrow forward to December, then scroll into January.
        for _ in opened.month()..12 {
            click(cx, "calendar-next");
        }
        let position = cx.debug_bounds("calendar").expect("painted").center();
        cx.simulate_event(ScrollEvent {
            position,
            delta: gpui::ScrollDelta::Lines(point(0.0, -1.0)),
            ..Default::default()
        });
        cx.run_until_parked();
        let january = NaiveDate::from_ymd_opt(opened.year() + 1, 1, 1).unwrap();
        assert_eq!(month(cx, &bv), Some(january));

        let third = january.with_day(3).unwrap();
        click(cx, format!("calendar-day-{third}").leak());

        let expected = format!("Meet {}", link(third));
        assert_eq!(block_text(cx, &bv), format!("{expected} at noon"));
        assert_eq!(caret(cx, &bv), expected.len());
        assert_eq!(month(cx, &bv), None);
        let editing = cx.update(|window, cx| bv.read(cx).holds_focus(window, cx));
        assert!(editing, "focus stays in the editor");
    }

    #[gpui::test]
    fn the_calendar_keeps_enter_and_escape_cancels_it(cx: &mut TestAppContext) {
        let (page, bv, cx) = edit_empty_block(cx);

        cx.simulate_input("/date");
        cx.simulate_keystrokes("enter enter up down");
        cx.run_until_parked();
        assert!(month(cx, &bv).is_some());
        cx.read(|cx| assert_eq!(page.read(cx).outline().roots.len(), 1));

        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        assert_eq!(month(cx, &bv), None);
        assert_eq!(labels(cx, &bv), None);
        assert_eq!(block_text(cx, &bv), "/date");
    }

    #[gpui::test]
    fn typing_on_closes_the_calendar(cx: &mut TestAppContext) {
        let (_page, bv, cx) = edit_empty_block(cx);

        cx.simulate_input("/date");
        cx.simulate_keystrokes("enter");
        cx.simulate_input("x");
        cx.run_until_parked();

        assert_eq!(month(cx, &bv), None);
        assert_eq!(block_text(cx, &bv), "/datex");
    }

    #[gpui::test]
    fn calc_puts_the_caret_in_a_fence_that_round_trips(cx: &mut TestAppContext) {
        let (page, bv, cx) = edit_empty_block(cx);

        cx.simulate_input("Budget /calc");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert_eq!(block_text(cx, &bv), "Budget\n```calc\n\n```");
        assert_eq!(caret(cx, &bv), "Budget\n```calc\n".len());
        assert_eq!(labels(cx, &bv), None);

        // Enter stays inside the fence rather than making a sibling.
        cx.simulate_input("a = 2");
        cx.simulate_keystrokes("enter");
        cx.simulate_input("a * 3");
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();

        let saved = "- Budget\n  ```calc\n  a = 2\n  a * 3\n  ```\n";
        cx.read(|cx| {
            let outline = page.read(cx).outline();
            assert_eq!(outline.serialize(), saved);
            assert_eq!(Outline::parse(saved).serialize(), saved);
        });
    }

    #[gpui::test]
    fn an_inserted_fence_is_its_own_undo_step(cx: &mut TestAppContext) {
        let (page, _bv, cx) = edit_empty_block(cx);

        cx.simulate_input("/calc");
        cx.simulate_keystrokes("enter");
        cx.simulate_input("1");
        cx.run_until_parked();

        page.update(cx, Page::undo);
        cx.read(|cx| {
            let empty = "- ```calc\n\n  ```\n";
            assert_eq!(page.read(cx).outline().serialize(), empty);
            let reloaded = Outline::parse(empty);
            let block = reloaded.first_block_id().and_then(|id| reloaded.get(id));
            assert_eq!(block, Some("```calc\n\n```"));
        });
        page.update(cx, Page::undo);
        cx.read(|cx| {
            assert_eq!(page.read(cx).outline().serialize(), "- /calc\n");
        });
    }

    #[gpui::test]
    fn code_narrows_a_language_list_as_it_is_typed(cx: &mut TestAppContext) {
        let (_page, bv, cx) = edit_empty_block(cx);

        cx.simulate_input("/code");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert_eq!(block_text(cx, &bv), "", "the command makes way");
        let all = labels(cx, &bv).expect("the language list is open");
        assert_eq!(all[..2], ["No language", "python"]);

        cx.simulate_input("ru");
        cx.run_until_parked();
        assert_eq!(labels(cx, &bv).unwrap(), ["rust", "ruby", "ru"]);

        cx.simulate_keystrokes("down enter");
        cx.run_until_parked();
        assert_eq!(block_text(cx, &bv), "```ruby\n\n```");
        assert_eq!(caret(cx, &bv), "```ruby\n".len());
        assert_eq!(labels(cx, &bv), None);
    }

    #[gpui::test]
    fn code_without_a_language_is_a_second_enter(cx: &mut TestAppContext) {
        let (_page, bv, cx) = edit_empty_block(cx);

        cx.simulate_input("run /code");
        cx.simulate_keystrokes("enter enter");
        cx.run_until_parked();

        assert_eq!(block_text(cx, &bv), "run\n```\n\n```");
        assert_eq!(caret(cx, &bv), "run\n```\n".len());
    }

    #[gpui::test]
    fn a_language_can_be_clicked_or_typed_from_outside_the_list(cx: &mut TestAppContext) {
        let (_page, bv, cx) = edit_empty_block(cx);

        cx.simulate_input("/code");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        click(cx, "completion-row-2");
        assert_eq!(block_text(cx, &bv), "```rust\n\n```");

        let (_page, bv, cx) = edit_empty_block(cx);
        cx.simulate_input("/code");
        cx.simulate_keystrokes("enter");
        cx.simulate_input("elixir");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert_eq!(block_text(cx, &bv), "```elixir\n\n```");
    }

    #[gpui::test]
    fn the_language_list_closes_on_escape_or_a_space(cx: &mut TestAppContext) {
        let (_page, bv, cx) = edit_empty_block(cx);

        cx.simulate_input("/code");
        cx.simulate_keystrokes("enter");
        cx.simulate_input("py");
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        assert_eq!(labels(cx, &bv), None);
        assert_eq!(block_text(cx, &bv), "py", "the text and the editor stay");

        cx.simulate_input(" /code");
        cx.simulate_keystrokes("enter");
        cx.simulate_input("a ");
        cx.run_until_parked();
        assert_eq!(labels(cx, &bv), None);
        assert_eq!(block_text(cx, &bv), "py a ");
    }

    fn bounds(
        cx: &mut gpui::VisualTestContext,
        selector: &'static str,
    ) -> gpui::Bounds<gpui::Pixels> {
        cx.debug_bounds(selector).expect("painted")
    }

    /// Whether row `row` of the popup list is wholly inside what it shows.
    fn row_in_view(cx: &mut gpui::VisualTestContext, row: usize) -> bool {
        let list = bounds(cx, "completion-list");
        let row = bounds(cx, format!("completion-row-{row}").leak());
        row.top() >= list.top() && row.bottom() <= list.bottom()
    }

    #[gpui::test]
    fn the_menu_shows_ten_rows_and_the_keys_scroll_to_the_rest(cx: &mut TestAppContext) {
        let (_page, bv, cx) = edit_empty_block(cx);

        cx.simulate_input("/");
        cx.run_until_parked();
        assert_eq!(labels(cx, &bv).expect("open").len(), 18);
        assert!(row_in_view(cx, 0) && row_in_view(cx, 9));
        assert!(!row_in_view(cx, 10), "the eleventh row is below the fold");

        // Up from the top wraps to the last row.
        cx.simulate_keystrokes("up");
        cx.run_until_parked();
        assert!(row_in_view(cx, 17));
        assert!(!row_in_view(cx, 0));

        cx.simulate_keystrokes("down");
        cx.run_until_parked();
        assert!(row_in_view(cx, 0));
    }

    #[gpui::test]
    fn the_wheel_scrolls_the_menu_to_a_row_that_can_be_clicked(cx: &mut TestAppContext) {
        let (_page, bv, cx) = edit_empty_block(cx);
        cx.simulate_input("/");
        cx.run_until_parked();

        let position = bounds(cx, "completion-list").center();
        cx.simulate_event(ScrollEvent {
            position,
            delta: gpui::ScrollDelta::Lines(point(0.0, -100.0)),
            ..Default::default()
        });
        cx.run_until_parked();
        assert!(row_in_view(cx, 17), "the wheel's position is kept");

        click(cx, "completion-row-17");
        let sunday = journal::today()
            .iter_days()
            .skip(1)
            .find(|day| day.weekday() == chrono::Weekday::Sun)
            .unwrap();
        assert_eq!(block_text(cx, &bv), link(sunday));
    }

    #[gpui::test]
    fn time_inserts_the_time_of_day(cx: &mut TestAppContext) {
        let (_page, bv, cx) = edit_empty_block(cx);
        let now = || chrono::Local::now().format("%H:%M").to_string();

        cx.simulate_input("at /time");
        let before = now();
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        let after = now();

        let text = block_text(cx, &bv);
        assert!(
            text == format!("at {before}") || text == format!("at {after}"),
            "{text}"
        );
        assert_eq!(caret(cx, &bv), text.len());
    }

    #[gpui::test]
    fn heading_and_quote_restyle_the_block_in_one_undo_step(cx: &mut TestAppContext) {
        let (page, bv, cx) = edit_empty_block(cx);
        let saved =
            |cx: &mut gpui::VisualTestContext| cx.read(|cx| page.read(cx).outline().serialize());

        cx.simulate_input("Title /h2");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert_eq!(block_text(cx, &bv), "## Title");
        assert_eq!(caret(cx, &bv), "## Title".len());

        cx.simulate_input(" /quote");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert_eq!(saved(cx), "- > ## Title\n");

        page.update(cx, Page::undo);
        assert_eq!(saved(cx), "- ## Title /quote\n");
    }
}
