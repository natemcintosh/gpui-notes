//! Outline-level container that composes `BlockView` children with indent +
//! bullet glyphs. See issue #6.
//!
//! `BlockView` entities are cached by `BlockId` so focus state and any
//! mounted `TextInput` survive re-renders. Ids missing from the page's
//! outline (deleted blocks) are pruned at render time.

use std::collections::HashMap;
use std::ops::RangeInclusive;

use gpui::{
    actions, anchored, canvas, deferred, div, prelude::FluentBuilder, px, relative, AnyElement,
    App, AppContext, ClipboardItem, Context, Entity, FocusHandle, Focusable, InteractiveElement,
    IntoElement, KeyBinding, MouseButton, MouseDownEvent, MouseMoveEvent, ParentElement, Pixels,
    Point, Render, ScrollHandle, StatefulInteractiveElement, Styled, Subscription, Window,
};

use crate::assets::{self, ImagePaste};
use crate::autoscroll::{self, RevealBounds};
use crate::block_render::theme;
use crate::block_view::{BlockView, BlockViewEvent};
use crate::history::{NavTarget, OpenTarget};
use crate::linked_refs::LinkedRefsView;
use crate::outline::{Block, BlockId, Outline};
use crate::page::Page;
use crate::registry::PageRegistry;
use crate::text_input::{PendingVerticalPlacement, VerticalDirection};

actions!(
    outline_view,
    [
        FocusUp,
        FocusDown,
        IndentBlock,
        OutdentBlock,
        MoveBlockUp,
        MoveBlockDown,
        ToggleCollapse,
        DeleteBlock,
        Undo,
        Redo,
        ClearBlockSelection,
        ExtendSelectionUp,
        ExtendSelectionDown,
        CopyBlocks,
        CutBlocks,
        PasteBlocks,
        DeleteBlocks,
        IndentBlocks,
        OutdentBlocks
    ]
);

/// Logseq's geometry: each nesting level steps 30px right, and a block's
/// text starts 23px past its bullet column's left edge (this column plus the
/// `BlockView`'s 1px border and 2px padding).
const INDENT_PER_LEVEL: Pixels = px(30.0);
const BULLET_COLUMN_WIDTH: Pixels = px(20.0);
/// Logseq's vertical rhythm: lines at 1.5× the font size, and single-line
/// rows 7px further apart than that — this gap plus the `BlockView`'s 2px
/// padding and 1px border, top and bottom.
const LINE_HEIGHT: f32 = 1.5;
const ROW_GAP: Pixels = px(1.0);
/// The bullet dot sits on the centre of a block's first line of body text:
/// the `BlockView`'s 1px border and 2px padding, plus half a 24px line.
const BULLET_CENTER_Y: f32 = 15.0;
const BULLET_SIZE: f32 = 6.0;
/// The ring drawn behind a folded block's bullet, Logseq-style.
const FOLDED_RING_SIZE: f32 = 16.0;
/// The fold arrow sits just left of the bullet column, in the indent.
const FOLD_TOGGLE_WIDTH: Pixels = px(16.0);
/// Every row is a hover group so its fold arrow can appear on hover.
const ROW_GROUP: &str = "outline-row";
/// How sharply a thread turns from its parent's column into a bullet.
const THREAD_RADIUS: Pixels = px(8.0);

/// The outline navigation/operation keys act on the focused-but-viewing
/// block (#42/#44). The `!editing` guard keeps them from firing while that
/// block's `TextInput` is focused — the wrapper (and its key context) is an
/// ancestor of the input, so without the guard, keys the input doesn't bind
/// (up/down/tab…) would leak into outline ops mid-edit.
const BLOCK_CONTEXT: &str = "BlockView && !editing";
const EDITING_CONTEXT: &str = "BlockView && editing";
/// Block-selection keys: with a selection, focus sits on the outline itself.
/// Shift-arrows also start one from a focused-but-viewing block; mid-edit
/// they stay unbound.
const SELECTION_CONTEXT: &str = "OutlineView && !BlockView";
const EXTEND_CONTEXT: &str = "OutlineView && !TextInput";

pub fn bind_keys(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("up", FocusUp, Some(BLOCK_CONTEXT)),
        KeyBinding::new("down", FocusDown, Some(BLOCK_CONTEXT)),
        KeyBinding::new("tab", IndentBlock, Some(BLOCK_CONTEXT)),
        KeyBinding::new("shift-tab", OutdentBlock, Some(BLOCK_CONTEXT)),
        KeyBinding::new(crate::cmd!("shift-up"), MoveBlockUp, Some(BLOCK_CONTEXT)),
        KeyBinding::new(
            crate::cmd!("shift-down"),
            MoveBlockDown,
            Some(BLOCK_CONTEXT),
        ),
        KeyBinding::new(crate::cmd!("enter"), ToggleCollapse, Some(BLOCK_CONTEXT)),
        KeyBinding::new("backspace", DeleteBlock, Some(BLOCK_CONTEXT)),
        KeyBinding::new("delete", DeleteBlock, Some(BLOCK_CONTEXT)),
        // Undo/redo work mid-edit too: the editor ends, the page steps, and
        // editing resumes on the block the step touched.
        KeyBinding::new(crate::cmd!("z"), Undo, Some("BlockView")),
        KeyBinding::new(crate::cmd!("shift-z"), Redo, Some("BlockView")),
        KeyBinding::new(crate::cmd!("z"), Undo, Some(SELECTION_CONTEXT)),
        KeyBinding::new(crate::cmd!("shift-z"), Redo, Some(SELECTION_CONTEXT)),
        // Mid-edit, Tab indents only from the very start of the block (the
        // handler checks the caret); elsewhere it does nothing.
        KeyBinding::new("tab", IndentBlock, Some(EDITING_CONTEXT)),
        KeyBinding::new("shift-tab", OutdentBlock, Some(EDITING_CONTEXT)),
        KeyBinding::new("escape", ClearBlockSelection, Some("OutlineView")),
        KeyBinding::new("shift-up", ExtendSelectionUp, Some(EXTEND_CONTEXT)),
        KeyBinding::new("shift-down", ExtendSelectionDown, Some(EXTEND_CONTEXT)),
        KeyBinding::new(crate::cmd!("c"), CopyBlocks, Some(SELECTION_CONTEXT)),
        KeyBinding::new(crate::cmd!("c"), CopyBlocks, Some(BLOCK_CONTEXT)),
        KeyBinding::new(crate::cmd!("x"), CutBlocks, Some(SELECTION_CONTEXT)),
        KeyBinding::new(crate::cmd!("x"), CutBlocks, Some(BLOCK_CONTEXT)),
        KeyBinding::new(crate::cmd!("v"), PasteBlocks, Some(SELECTION_CONTEXT)),
        KeyBinding::new(crate::cmd!("v"), PasteBlocks, Some(BLOCK_CONTEXT)),
        KeyBinding::new("backspace", DeleteBlocks, Some(SELECTION_CONTEXT)),
        KeyBinding::new("delete", DeleteBlocks, Some(SELECTION_CONTEXT)),
        KeyBinding::new("tab", IndentBlocks, Some(SELECTION_CONTEXT)),
        KeyBinding::new("shift-tab", OutdentBlocks, Some(SELECTION_CONTEXT)),
    ]);
}

/// Which slice of the page this view renders.
///
/// `Subtree` views back the linked-references rows: they show one block and
/// its descendants from some *other* page, are not their own scroll root, and
/// carry no references section of their own. `Embedded` views back the days
/// in journals mode: the whole page, but likewise inside someone else's
/// scroll container; like `Page`, they end with the page's references.
/// A `Page` view `zoom`ed in on a block shows only that block's subtree,
/// under a breadcrumb back out, and none of the page's references.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OutlineScope {
    Page { zoom: Option<BlockId> },
    Embedded,
    Subtree(BlockId),
}

/// Whole-block selection, made by dragging out of the block a press began in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BlockSelection {
    None,
    /// The left button went down on `anchor`'s row and has not left it, so
    /// any selection is still text inside that block's editor.
    Pressed {
        anchor: BlockId,
    },
    /// Every visible block from `anchor` to `head` in outline order.
    /// `dragging` while the button that made it is still held.
    Blocks {
        anchor: BlockId,
        head: BlockId,
        dragging: bool,
    },
}

/// The menu a right-click on a bullet opens, at the click position.
struct BulletMenu {
    block: BlockId,
    position: Point<Pixels>,
}

pub struct OutlineView {
    page: Entity<Page>,
    scope: OutlineScope,
    /// Fallback focus target (e.g. an empty outline); a block exiting edit
    /// mode parks focus on the block itself (#42), not here.
    focus_handle: FocusHandle,
    blocks: HashMap<BlockId, Entity<BlockView>>,
    /// One subscription per cached `BlockView`, used for sibling-insertion
    /// focus and vertical edit transfers. Pruned alongside `blocks` when ids
    /// disappear from the outline.
    block_subs: HashMap<BlockId, Subscription>,
    /// Attached to the scrolling root (`Page` scope only).
    scroll: ScrollHandle,
    /// The row a keyboard focus or selection move landed on, scrolled into
    /// view by the next frame (see `autoscroll`). Moves into an editor are
    /// left to its caret, which reveals itself.
    reveal_row: Option<BlockId>,
    /// Built on first render (not in `new`: `Page::new` constructs its view
    /// from `cx.entity()` before the page itself exists). `Page` and
    /// `Embedded` scopes only.
    linked_refs: Option<Entity<LinkedRefsView>>,
    bullet_menu: Option<BulletMenu>,
    selection: BlockSelection,
    /// The block the last render threaded to, so tests can see what was drawn.
    #[cfg(test)]
    rendered_active: Option<BlockId>,
    _page_sub: Subscription,
}

impl OutlineView {
    pub fn new(page: Entity<Page>, cx: &mut Context<Self>) -> Self {
        Self::scoped(page, OutlineScope::Page { zoom: None }, cx)
    }

    /// A view over `root` and its descendants only. Edits, indents and moves
    /// still act on `page`, so a linked reference is editable in place.
    pub fn subtree(page: Entity<Page>, root: BlockId, cx: &mut Context<Self>) -> Self {
        Self::scoped(page, OutlineScope::Subtree(root), cx)
    }

    /// The whole page, rendered inside a parent's scroll container (one day
    /// of the journals list).
    pub fn embedded(page: Entity<Page>, cx: &mut Context<Self>) -> Self {
        Self::scoped(page, OutlineScope::Embedded, cx)
    }

    fn scoped(page: Entity<Page>, scope: OutlineScope, cx: &mut Context<Self>) -> Self {
        let sub = cx.observe(&page, |_, _, cx| cx.notify());
        Self {
            page,
            scope,
            focus_handle: cx.focus_handle(),
            blocks: HashMap::new(),
            block_subs: HashMap::new(),
            scroll: ScrollHandle::new(),
            reveal_row: None,
            linked_refs: None,
            bullet_menu: None,
            selection: BlockSelection::None,
            #[cfg(test)]
            rendered_active: None,
            _page_sub: sub,
        }
    }

    /// The roots this view renders and navigates within. Keeping every
    /// traversal behind this one accessor is what stops focus moves and
    /// backspace in a linked reference from escaping into the rest of the
    /// source page.
    fn scoped_roots<'a>(&self, outline: &'a Outline) -> &'a [Block] {
        match self.scope {
            OutlineScope::Page { zoom: None } | OutlineScope::Embedded => &outline.roots,
            // A zoomed-in block that has since gone shows the whole page.
            OutlineScope::Page { zoom: Some(id) } => {
                subtree_slice(outline, id).unwrap_or(&outline.roots)
            }
            OutlineScope::Subtree(id) => subtree_slice(outline, id).unwrap_or(&[]),
        }
    }

    /// The one block a zoomed-in or linked-reference view is rooted at.
    fn scope_root<'a>(&self, outline: &'a Outline) -> Option<&'a Block> {
        match self.scope {
            OutlineScope::Page { zoom: Some(id) } | OutlineScope::Subtree(id) => {
                self.scoped_roots(outline).first().filter(|b| b.id == id)
            }
            OutlineScope::Page { zoom: None } | OutlineScope::Embedded => None,
        }
    }

    /// `(depth, id)` for each row this view draws, in order. A zoomed-in
    /// block shows its children even when folded: zooming in on it is
    /// asking to see inside.
    fn visible_rows(&self, outline: &Outline) -> Vec<(usize, BlockId)> {
        match self.scope_root(outline) {
            Some(root) if self.zoom() == Some(root.id) => {
                let children = flatten_visible(&root.children);
                std::iter::once((0, root.id))
                    .chain(children.into_iter().map(|(depth, id)| (depth + 1, id)))
                    .collect()
            }
            _ => flatten_visible(self.scoped_roots(outline)),
        }
    }

    /// The blocks that can't be outdented: the root's children, which would
    /// become its siblings, outside this view.
    fn pinned_blocks(&self, cx: &App) -> Vec<BlockId> {
        self.scope_root(self.page.read(cx).outline())
            .map_or_default(|root| root.children.iter().map(|c| c.id).collect())
    }

    /// The block a page view is zoomed in on, if any.
    #[must_use]
    pub fn zoom(&self) -> Option<BlockId> {
        match self.scope {
            OutlineScope::Page { zoom } => zoom,
            OutlineScope::Embedded | OutlineScope::Subtree(_) => None,
        }
    }

    /// Zooms a page view in on `block` and its descendants, or back out to
    /// the whole page. Called by `history`, so the move is a back/forward
    /// entry; a bullet click reaches it by dispatching `OpenTarget`.
    pub fn set_zoom(&mut self, block: Option<BlockId>, cx: &mut Context<Self>) {
        let OutlineScope::Page { zoom } = &mut self.scope else {
            return;
        };
        if *zoom == block {
            return;
        }
        // Zooming out scrolls back to the block that was zoomed in on;
        // zooming in starts at the top.
        self.reveal_row = zoom.take();
        if block.is_some() {
            self.scroll.set_offset(Point::default());
        }
        *zoom = block;
        self.selection = BlockSelection::None;
        cx.notify();
    }

    /// Opens this view's page zoomed in on `block`, or the whole page.
    fn open_zoomed(&self, block: Option<BlockId>, window: &mut Window, cx: &mut App) {
        let source = cx.global::<PageRegistry>().source_for_page(&self.page, cx);
        let target = match block {
            Some(block) => NavTarget::Block { source, block },
            None => NavTarget::Page(source),
        };
        window.dispatch_action(Box::new(OpenTarget { target }), cx);
    }

    /// `id`'s bullet: a click zooms in on it, a right-click opens its menu.
    fn row_bullet(
        id: BlockId,
        row_id: gpui::EntityId,
        on_path: bool,
        fold: Fold,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let on_zoom =
            cx.listener(move |this, _, window, cx| this.open_zoomed(Some(id), window, cx));
        let on_menu = cx.listener(move |this, event, window, cx| {
            this.open_bullet_menu(id, event, window, cx);
        });
        bullet(row_id, on_path, fold, on_zoom, on_menu)
    }

    /// The page's references, under a whole page (not a zoomed-in block or
    /// a linked reference).
    fn render_linked_refs(&mut self, cx: &mut Context<Self>) -> Option<gpui::Div> {
        if !matches!(
            self.scope,
            OutlineScope::Page { zoom: None } | OutlineScope::Embedded
        ) {
            return None;
        }
        let page = self.page.clone();
        let refs = self
            .linked_refs
            .get_or_insert_with(|| cx.new(|cx| LinkedRefsView::new(page, cx)));
        Some(div().w_full().child(refs.clone()))
    }

    /// `page › ancestor › …` above a zoomed-in block, each crumb opening
    /// that level. `None` when not zoomed.
    fn render_breadcrumb(&self, cx: &mut Context<Self>) -> Option<gpui::Div> {
        let page = self.page.read(cx);
        let outline = page.outline();
        let path = outline.path_to(self.zoom()?)?;
        let mut crumbs = vec![(page.name().clone(), None)];
        let mut blocks = &outline.roots[..];
        for &i in &path[..path.len() - 1] {
            let block = &blocks[i];
            crumbs.push((crumb_label(&block.text).into(), Some(block.id)));
            blocks = &block.children;
        }
        let mut row = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .gap_1()
            .pb_2()
            .text_sm()
            .text_color(theme::fg_muted());
        for (ix, (label, block)) in crumbs.into_iter().enumerate() {
            if ix > 0 {
                row = row.child("›");
            }
            row = row.child(
                div()
                    .id(("breadcrumb", ix))
                    .debug_selector(move || format!("breadcrumb-{ix}"))
                    .cursor_pointer()
                    .hover(|s| s.text_color(theme::fg()))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.open_zoomed(block, window, cx);
                    }))
                    .child(label),
            );
        }
        Some(row)
    }

    /// Focus the first root block in the outline, creating its `BlockView` if
    /// needed. An empty outline falls back to this view's own focus handle so
    /// the enclosing `RootView` remains in the key dispatch path.
    pub fn focus_first_block(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let first = self
            .scoped_roots(self.page.read(cx).outline())
            .first()
            .map(|block| block.id);
        let Some(first_id) = first else {
            window.focus(&self.focus_handle, cx);
            return;
        };
        let bv = self.get_or_create(first_id, window, cx);
        let handle = bv.focus_handle(cx);
        window.focus(&handle, cx);
    }

    /// Focus `id` and scroll it into view. A block folded away under a
    /// collapsed ancestor focuses that ancestor instead, so revealing a
    /// search hit never changes the page's fold state. Returns `false` (and
    /// focuses nothing) when `id` is not in this view's scope.
    pub fn reveal_block(
        &mut self,
        id: BlockId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let outline = self.page.read(cx).outline();
        let Some(path) = outline.path_to(id) else {
            return false;
        };
        let mut blocks = &outline.roots[..];
        let mut target = None;
        for &i in &path {
            let block = &blocks[i];
            target = Some(block.id);
            if block.collapsed {
                break;
            }
            blocks = &block.children;
        }
        let flat = self.visible_rows(outline);
        let Some(target) = target.filter(|&target| flat.iter().any(|&(_, b)| b == target)) else {
            return false;
        };
        let bv = self.get_or_create(target, window, cx);
        window.focus(&bv.focus_handle(cx), cx);
        self.reveal_row = Some(target);
        cx.notify();
        true
    }

    /// Describes the active page-body focus target for the optional root debug
    /// HUD. `contains_focused` follows the real GPUI focus path, so an active
    /// text input is correctly reported as belonging to its block.
    #[must_use]
    pub fn debug_focus_status(&self, window: &Window, cx: &App) -> (&'static str, &'static str) {
        for block in self.blocks.values() {
            let block = block.read(cx);
            if block.focus_handle(cx).contains_focused(window, cx) {
                return if block.is_editing() {
                    ("block input", "editing")
                } else {
                    ("block", "viewing")
                };
            }
        }
        if self.focus_handle.is_focused(window) {
            ("outline", "no block")
        } else {
            ("none", "no block")
        }
    }

    fn get_or_create(
        &mut self,
        id: BlockId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<BlockView> {
        if let Some(existing) = self.blocks.get(&id) {
            return existing.clone();
        }
        let page = self.page.clone();
        let bv = cx.new(|block_cx| BlockView::new(id, page, window, block_cx));
        let sub = cx.subscribe_in(
            &bv,
            window,
            move |this, _bv, event, window, cx| match event {
                BlockViewEvent::FocusRequested(target) => {
                    let target = *target;
                    let target_bv = this.get_or_create(target, window, cx);
                    // Focus no longer implies editing (#42), so the new sibling
                    // must be put into editing explicitly — the user pressed
                    // Enter to keep typing, in front of any text the split
                    // carried over. `begin_editing` focuses the input.
                    target_bv.update(cx, |bv, cx| bv.begin_editing_selecting(0..0, window, cx));
                }
                BlockViewEvent::AdjacentEditRequested(request) => {
                    this.move_edit_to_adjacent(id, *request, window, cx);
                }
                BlockViewEvent::MergeIntoPrevious => {
                    this.merge_into_previous(id, window, cx);
                }
            },
        );
        self.blocks.insert(id, bv.clone());
        self.block_subs.insert(id, sub);
        bv
    }

    fn move_edit_to_adjacent(
        &mut self,
        source: BlockId,
        request: crate::block_view::AdjacentEditRequest,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let flat = self.visible_rows(self.page.read(cx).outline());
        let Some(source_index) = flat.iter().position(|&(_, id)| id == source) else {
            return;
        };
        let target_index = match request.direction {
            VerticalDirection::Up => source_index.checked_sub(1),
            VerticalDirection::Down => (source_index + 1 < flat.len()).then_some(source_index + 1),
        };
        let Some(target_index) = target_index else {
            // Clamp at the first and last outline entries without blurring
            // the source editor or wrapping around.
            return;
        };
        let target = flat[target_index].1;
        // Close the source editor here rather than leaving it to its blur
        // listener: gpui runs blur listeners after drawing, where `notify`
        // does not schedule a redraw, so the source would stay on screen as
        // an editor until the next input event.
        if let Some(source_bv) = self.blocks.get(&source) {
            source_bv.update(cx, BlockView::end_editing_inner);
        }
        let placement =
            PendingVerticalPlacement::for_navigation(request.direction, request.preferred_screen_x);
        let target_bv = self.get_or_create(target, window, cx);
        target_bv.update(cx, |block, cx| {
            block.begin_editing_at(placement, window, cx);
        });
    }

    /// Merges `source` into the previous visible block and edits that block
    /// with the caret at the join. The first block in scope stays put.
    fn merge_into_previous(
        &mut self,
        source: BlockId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let flat = self.visible_rows(self.page.read(cx).outline());
        let Some(idx) = flat.iter().position(|&(_, id)| id == source) else {
            return;
        };
        let Some(target) = idx.checked_sub(1).map(|i| flat[i].1) else {
            return;
        };
        // Flush the editor first so the merge takes its final text.
        if let Some(source_bv) = self.blocks.get(&source) {
            source_bv.update(cx, BlockView::end_editing_inner);
        }
        let Some(join) = self
            .page
            .update(cx, |page, cx| page.merge_block(source, target, cx))
        else {
            return;
        };
        let target_bv = self.get_or_create(target, window, cx);
        target_bv.update(cx, |block, cx| {
            block.begin_editing_selecting(join..join, window, cx);
        });
    }

    /// The id of the block whose wrapper currently holds focus (i.e. the
    /// focused-but-viewing block the outline keys operate on).
    #[must_use]
    pub fn focused_block_id(&self, window: &Window, cx: &App) -> Option<BlockId> {
        self.blocks.iter().find_map(|(id, bv)| {
            bv.read(cx)
                .focus_handle(cx)
                .is_focused(window)
                .then_some(*id)
        })
    }

    /// The block holding focus, whether viewing or editing — the end of the
    /// highlighted thread.
    fn active_block_id(&self, window: &Window, cx: &App) -> Option<BlockId> {
        self.blocks
            .iter()
            .find_map(|(id, bv)| bv.read(cx).holds_focus(window, cx).then_some(*id))
    }

    /// Whether focus is anywhere in this view: a block, its editor, or the
    /// outline itself (holding a block selection).
    #[must_use]
    pub fn holds_focus(&self, window: &Window, cx: &App) -> bool {
        self.focus_handle.is_focused(window) || self.active_block_id(window, cx).is_some()
    }

    /// Move focus `delta` steps through the visible (collapse-respecting)
    /// flattened order. Clamps at both ends.
    fn move_focus(&mut self, delta: isize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(current) = self.focused_block_id(window, cx) else {
            return;
        };
        let flat = self.visible_rows(self.page.read(cx).outline());
        let Some(idx) = flat.iter().position(|&(_, id)| id == current) else {
            return;
        };
        let Some(new_idx) = idx.checked_add_signed(delta).filter(|i| *i < flat.len()) else {
            return;
        };
        let (_, target) = flat[new_idx];
        let bv = self.get_or_create(target, window, cx);
        let handle = bv.focus_handle(cx);
        window.focus(&handle, cx);
        self.reveal_row = Some(target);
        cx.notify();
    }

    /// Fold or unfold `id` from its arrow. Folding away the block that holds
    /// focus would leave focus on a row that is no longer drawn, so it moves
    /// to the folded block.
    fn toggle_fold(&mut self, id: BlockId, window: &mut Window, cx: &mut Context<Self>) {
        self.page
            .update(cx, |page, cx| page.toggle_collapse(id, cx));
        let Some(active) = self.active_block_id(window, cx) else {
            return;
        };
        let visible = self.visible_rows(self.page.read(cx).outline());
        if !visible.iter().any(|&(_, v)| v == active) {
            let handle = self.get_or_create(id, window, cx).focus_handle(cx);
            window.focus(&handle, cx);
        }
    }

    /// Run one of the `Page` outline ops on the focused block. Focus stays
    /// on the same block — its `BlockView` survives the re-render because
    /// the ops never change block ids.
    fn update_focused_block(
        &mut self,
        window: &Window,
        cx: &mut Context<Self>,
        op: impl FnOnce(&mut Page, BlockId, &mut Context<Page>) -> bool,
    ) {
        let Some(current) = self.focused_block_id(window, cx) else {
            return;
        };
        self.page.update(cx, |page, cx| {
            op(page, current, cx);
        });
    }

    /// Indent/outdent apply to the focused block, or to the block being
    /// edited when its caret sits at the very start.
    fn update_indent_target(
        &mut self,
        window: &Window,
        cx: &mut Context<Self>,
        op: impl FnOnce(&mut Page, BlockId, &mut Context<Page>) -> bool,
    ) {
        let target = self.focused_block_id(window, cx).or_else(|| {
            self.blocks.iter().find_map(|(id, bv)| {
                let bv = bv.read(cx);
                (bv.holds_focus(window, cx) && bv.caret_at_start(cx)).then_some(*id)
            })
        });
        let Some(target) = target else {
            return;
        };
        self.page.update(cx, |page, cx| {
            op(page, target, cx);
        });
    }

    /// Outdents the indent target, unless that would carry it out of this
    /// view (see `pinned_blocks`).
    fn outdent_target(&mut self, window: &Window, cx: &mut Context<Self>) {
        let pinned = self.pinned_blocks(cx);
        self.update_indent_target(window, cx, |page, id, cx| {
            !pinned.contains(&id) && page.outdent_block(id, cx)
        });
    }

    /// Folds or unfolds the focused block. A zoomed-in block always shows
    /// its children (see `visible_rows`), so it has nothing to fold.
    fn toggle_focused_fold(&mut self, window: &Window, cx: &mut Context<Self>) {
        let zoom = self.zoom();
        self.update_focused_block(window, cx, |page, id, cx| {
            zoom != Some(id) && page.toggle_collapse(id, cx)
        });
    }

    /// Deletes the focused block with its subtree; see `remove_block`.
    fn delete_block(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(current) = self.focused_block_id(window, cx) {
            self.remove_block(current, window, cx);
        }
    }

    /// Deletes `current` with its subtree and moves focus to the previous
    /// visible block (or, for the first, the next one after the subtree).
    /// Does nothing when no block would be left to focus.
    fn remove_block(&mut self, current: BlockId, window: &mut Window, cx: &mut Context<Self>) {
        let flat = self.visible_rows(self.page.read(cx).outline());
        let Some(idx) = flat.iter().position(|&(_, id)| id == current) else {
            return;
        };
        let depth = flat[idx].0;
        let after_subtree = flat[idx + 1..]
            .iter()
            .find(|&&(d, _)| d <= depth)
            .map(|&(_, id)| id);
        let Some(neighbor) = idx.checked_sub(1).map(|i| flat[i].1).or(after_subtree) else {
            return;
        };
        self.page.update(cx, |page, cx| {
            page.delete_block(current, cx);
        });
        let handle = self.get_or_create(neighbor, window, cx).focus_handle(cx);
        window.focus(&handle, cx);
    }

    /// Puts `id` and its descendants on the clipboard as markdown.
    fn copy_block(&self, id: BlockId, cx: &mut Context<Self>) {
        if let Some(markdown) = self.page.read(cx).outline().subtree_markdown(id) {
            cx.write_to_clipboard(ClipboardItem::new_string(markdown));
        }
    }

    /// Copies `id` with its descendants, then deletes them (undoable like a
    /// Backspace delete).
    fn cut_block(&mut self, id: BlockId, window: &mut Window, cx: &mut Context<Self>) {
        self.copy_block(id, cx);
        self.remove_block(id, window, cx);
    }

    fn open_bullet_menu(
        &mut self,
        block: BlockId,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Don't let the outline's `track_focus` take focus from a block that
        // is being edited.
        window.prevent_default();
        cx.stop_propagation();
        self.bullet_menu = Some(BulletMenu {
            block,
            position: event.position,
        });
        cx.notify();
    }

    /// The bullet's Copy/Cut menu, if one is open. Any mouse-down outside it
    /// closes it.
    fn render_bullet_menu(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let menu = self.bullet_menu.as_ref()?;
        let id = menu.block;
        let item = |label: &'static str| {
            div()
                .id(label)
                .debug_selector(move || format!("bullet-menu-{label}"))
                .cursor_pointer()
                .px_2()
                .py_0p5()
                .rounded_sm()
                .text_color(theme::header_fg())
                .hover(|s| s.bg(theme::row_hover()))
                .child(label)
        };
        let list = div()
            .id("bullet-menu")
            .flex()
            .flex_col()
            .gap_0p5()
            .bg(theme::overlay_bg())
            .border_1()
            .border_color(theme::overlay_border())
            .rounded_md()
            .p_1()
            .min_w(px(120.0))
            // Keep clicks on the menu from reaching the blocks it covers.
            .occlude()
            .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                this.bullet_menu = None;
                cx.notify();
            }))
            .child(item("Copy").on_click(cx.listener(move |this, _, _, cx| {
                this.bullet_menu = None;
                this.copy_block(id, cx);
                cx.notify();
            })))
            .child(
                item("Cut").on_click(cx.listener(move |this, _, window, cx| {
                    this.bullet_menu = None;
                    this.cut_block(id, window, cx);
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
            // Paint above the rows, and outside the outline's scroll container.
            .with_priority(1)
            .into_any_element(),
        )
    }

    /// A left press on `id`'s row starts a possible block drag and drops any
    /// earlier block selection.
    fn press_row(&mut self, id: BlockId, cx: &mut Context<Self>) {
        if matches!(self.selection, BlockSelection::Blocks { .. }) {
            cx.notify();
        }
        self.selection = BlockSelection::Pressed { anchor: id };
    }

    /// The pointer moved over `id`'s row. A drag that leaves the block it
    /// began in turns into a whole-block selection, which then follows the
    /// pointer row by row.
    fn drag_over_row(
        &mut self,
        id: BlockId,
        event: &MouseMoveEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if event.pressed_button != Some(MouseButton::Left) {
            // The release happened somewhere we didn't hear about.
            self.release_drag();
            return;
        }
        let anchor = match self.selection {
            BlockSelection::Pressed { anchor } if anchor != id => {
                // The editor's text selection gives way to whole blocks. Close
                // it here rather than through its blur listener, which runs
                // after drawing and would leave it on screen (see
                // `move_edit_to_adjacent`).
                if let Some(bv) = self.blocks.get(&anchor) {
                    bv.update(cx, BlockView::end_editing_inner);
                }
                // Park focus on the outline so Escape reaches it.
                window.focus(&self.focus_handle, cx);
                anchor
            }
            BlockSelection::Blocks {
                anchor,
                dragging: true,
                ..
            } => anchor,
            _ => return,
        };
        let next = BlockSelection::Blocks {
            anchor,
            head: id,
            dragging: true,
        };
        if self.selection != next {
            self.selection = next;
            cx.notify();
        }
    }

    /// Ends a drag, keeping whatever blocks it selected.
    fn release_drag(&mut self) {
        self.selection = match self.selection {
            BlockSelection::Blocks { anchor, head, .. } => BlockSelection::Blocks {
                anchor,
                head,
                dragging: false,
            },
            BlockSelection::None | BlockSelection::Pressed { .. } => BlockSelection::None,
        };
    }

    /// Drops the block selection. Returns whether there was one.
    fn clear_block_selection(&mut self, cx: &mut Context<Self>) -> bool {
        let had = matches!(self.selection, BlockSelection::Blocks { .. });
        if had {
            self.selection = BlockSelection::None;
            cx.notify();
        }
        had
    }

    /// The indices into `flat` of the selection's anchor and head. `None`
    /// without a block selection, or when an end of it is no longer visible.
    fn selection_ends(&self, flat: &[(usize, BlockId)]) -> Option<(usize, usize)> {
        let BlockSelection::Blocks { anchor, head, .. } = self.selection else {
            return None;
        };
        let position = |target| flat.iter().position(|&(_, id)| id == target);
        Some((position(anchor)?, position(head)?))
    }

    /// The indices into `flat` of the selected rows: anchor to head, plus the
    /// visible descendants of those blocks, since every operation on a
    /// selected block takes its subtree along.
    fn selected_rows(&self, flat: &[(usize, BlockId)]) -> Option<RangeInclusive<usize>> {
        let (a, h) = self.selection_ends(flat)?;
        let (start, mut end) = (a.min(h), a.max(h));
        // Rows after the range deeper than its shallowest block all descend
        // from the last block at that depth.
        let shallowest = flat[start..=end].iter().map(|&(d, _)| d).min()?;
        while flat.get(end + 1).is_some_and(|&(d, _)| d > shallowest) {
            end += 1;
        }
        Some(start..=end)
    }

    /// The selected blocks whose parent is not selected, in outline order —
    /// what copy, cut and delete act on, each with its whole subtree.
    fn selection_roots(&self, cx: &App) -> Vec<BlockId> {
        let flat = self.visible_rows(self.page.read(cx).outline());
        let Some(rows) = self.selected_rows(&flat) else {
            return Vec::new();
        };
        // A row's parent is in the range iff some earlier row in it is
        // shallower.
        let mut shallowest = usize::MAX;
        flat[rows]
            .iter()
            .filter_map(|&(depth, id)| {
                let root = depth <= shallowest;
                shallowest = shallowest.min(depth);
                root.then_some(id)
            })
            .collect()
    }

    /// Shift-Up/Down. Moves the selection's head one row, starting a
    /// selection on the focused block if there is none. Extending downward
    /// steps past the subtrees already selected, so every press adds a row.
    fn extend_selection(
        &mut self,
        direction: VerticalDirection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !matches!(self.selection, BlockSelection::Blocks { .. }) {
            let Some(focused) = self.focused_block_id(window, cx) else {
                cx.propagate();
                return;
            };
            self.selection = BlockSelection::Blocks {
                anchor: focused,
                head: focused,
                dragging: false,
            };
            window.focus(&self.focus_handle, cx);
        }
        let flat = self.visible_rows(self.page.read(cx).outline());
        let (Some((a, h)), Some(rows), BlockSelection::Blocks { anchor, .. }) = (
            self.selection_ends(&flat),
            self.selected_rows(&flat),
            self.selection,
        ) else {
            return;
        };
        let next = match direction {
            VerticalDirection::Up => h.checked_sub(1),
            VerticalDirection::Down if h < a => Some(h + 1),
            VerticalDirection::Down => Some(rows.end() + 1).filter(|&i| i < flat.len()),
        };
        if let Some(next) = next {
            self.selection = BlockSelection::Blocks {
                anchor,
                head: flat[next].1,
                dragging: false,
            };
            self.reveal_row = Some(flat[next].1);
        }
        cx.notify();
    }

    /// Puts the selected blocks, with their subtrees, on the clipboard as
    /// markdown. Returns whether there was a selection.
    fn copy_selection(&self, cx: &mut Context<Self>) -> bool {
        let roots = self.selection_roots(cx);
        if roots.is_empty() {
            return false;
        }
        let outline = self.page.read(cx).outline();
        let markdown: String = roots
            .iter()
            .filter_map(|&id| outline.subtree_markdown(id))
            .collect();
        cx.write_to_clipboard(ClipboardItem::new_string(markdown));
        true
    }

    /// Pastes clipboard outline markdown as blocks after the selection, or
    /// after the focused-but-viewing block, and focuses the last pasted
    /// block. Pasted images are saved to `assets/` and linked from a new
    /// block. Returns whether the paste was handled.
    fn paste_after_selection(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(target) = self
            .selection_roots(cx)
            .last()
            .copied()
            .or_else(|| self.focused_block_id(window, cx))
        else {
            return false;
        };
        // Images go in as one new bullet holding their links.
        let pasted = match assets::paste_from_clipboard(cx) {
            ImagePaste::Saved(links) => Some(vec![Block::new(links)]),
            ImagePaste::Failed => return true,
            ImagePaste::NotImages => cx
                .read_from_clipboard()
                .and_then(|item| item.text())
                .and_then(|text| Outline::parse_blocks(&text)),
        };
        let Some(pasted) = pasted else {
            return false;
        };
        let last = pasted.last().map(|b| b.id);
        self.selection = BlockSelection::None;
        self.page
            .update(cx, |page, cx| page.paste_blocks(target, pasted, cx));
        // A lone block pasted onto an empty one is absorbed into it.
        let focus = last
            .filter(|&id| self.page.read(cx).outline().get(id).is_some())
            .unwrap_or(target);
        let handle = self.get_or_create(focus, window, cx).focus_handle(cx);
        window.focus(&handle, cx);
        self.reveal_row = Some(focus);
        cx.notify();
        true
    }

    /// Deletes the selected blocks with their subtrees as one undo step, and
    /// focuses the row before them (or, for a selection at the top, the one
    /// after). Like `remove_block`, does nothing when no block would be left.
    /// Returns whether there was a selection.
    fn delete_selection(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let flat = self.visible_rows(self.page.read(cx).outline());
        let Some(rows) = self.selected_rows(&flat) else {
            return false;
        };
        let neighbor = rows
            .start()
            .checked_sub(1)
            .or(Some(rows.end() + 1))
            .and_then(|i| flat.get(i))
            .map(|&(_, id)| id);
        let Some(neighbor) = neighbor else {
            return true;
        };
        let roots = self.selection_roots(cx);
        self.selection = BlockSelection::None;
        self.page
            .update(cx, |page, cx| page.delete_blocks(&roots, cx));
        let handle = self.get_or_create(neighbor, window, cx).focus_handle(cx);
        window.focus(&handle, cx);
        true
    }

    /// Indents or outdents the selected blocks as one undo step, keeping the
    /// selection. Returns whether there was a selection.
    fn reindent_selection(
        &mut self,
        cx: &mut Context<Self>,
        op: fn(&mut Page, &[BlockId], &mut Context<Page>) -> bool,
    ) -> bool {
        let roots = self.selection_roots(cx);
        if roots.is_empty() {
            return false;
        }
        self.page.update(cx, |page, cx| op(page, &roots, cx));
        true
    }

    /// The outline-wide half of the block selection: its keys, and the
    /// presses no row records (see `with_selection_handlers`), which clear it.
    fn with_block_selection_listeners(
        root: gpui::Stateful<gpui::Div>,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        root.on_action(cx.listener(|this, _: &ClearBlockSelection, _, cx| {
            if !this.clear_block_selection(cx) {
                cx.propagate();
            }
        }))
        .on_action(cx.listener(|this, _: &ExtendSelectionUp, window, cx| {
            this.extend_selection(VerticalDirection::Up, window, cx);
        }))
        .on_action(cx.listener(|this, _: &ExtendSelectionDown, window, cx| {
            this.extend_selection(VerticalDirection::Down, window, cx);
        }))
        .on_action(cx.listener(|this, _: &CopyBlocks, window, cx| {
            if this.copy_selection(cx) {
                return;
            }
            match this.focused_block_id(window, cx) {
                Some(id) => this.copy_block(id, cx),
                None => cx.propagate(),
            }
        }))
        .on_action(cx.listener(|this, _: &CutBlocks, window, cx| {
            if this.copy_selection(cx) {
                this.delete_selection(window, cx);
                return;
            }
            match this.focused_block_id(window, cx) {
                Some(id) => this.cut_block(id, window, cx),
                None => cx.propagate(),
            }
        }))
        .on_action(cx.listener(|this, _: &PasteBlocks, window, cx| {
            if !this.paste_after_selection(window, cx) {
                cx.propagate();
            }
        }))
        .on_action(cx.listener(|this, _: &DeleteBlocks, window, cx| {
            if !this.delete_selection(window, cx) {
                cx.propagate();
            }
        }))
        .on_action(cx.listener(|this, _: &IndentBlocks, _, cx| {
            if !this.reindent_selection(cx, Page::indent_blocks) {
                cx.propagate();
            }
        }))
        .on_action(cx.listener(|this, _: &OutdentBlocks, _, cx| {
            let pinned = this.pinned_blocks(cx);
            if this
                .selection_roots(cx)
                .iter()
                .any(|id| pinned.contains(id))
            {
                return;
            }
            if !this.reindent_selection(cx, Page::outdent_blocks) {
                cx.propagate();
            }
        }))
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(|this, _, _, cx| {
                this.clear_block_selection(cx);
            }),
        )
        .on_mouse_down_out(cx.listener(|this, _, _, cx| {
            this.clear_block_selection(cx);
        }))
        .on_mouse_up(
            MouseButton::Left,
            cx.listener(|this, _, _, _| this.release_drag()),
        )
    }

    /// Wires `id`'s row to the block-selection drag.
    fn with_selection_handlers(id: BlockId, row: gpui::Div, cx: &mut Context<Self>) -> gpui::Div {
        row.on_mouse_down(
            MouseButton::Left,
            cx.listener(move |this, _, _, cx| this.press_row(id, cx)),
        )
        .on_mouse_move(cx.listener(move |this, event, window, cx| {
            this.drag_over_row(id, event, window, cx);
        }))
    }

    /// Steps the page's undo history (`Page::undo` or `Page::redo`) and
    /// focuses the block the step touched. A block being edited stops editing
    /// first, so its text is flushed and the step can replace it, then
    /// editing resumes on the focused block. A block selection is dropped,
    /// since focus leaves the outline for a block.
    fn step_history(
        &mut self,
        step: fn(&mut Page, &mut Context<Page>) -> Option<BlockId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let editing = self.blocks.iter().find_map(|(id, bv)| {
            let bv = bv.read(cx);
            (bv.is_editing() && bv.holds_focus(window, cx)).then_some(*id)
        });
        if let Some(id) = editing {
            self.blocks[&id].update(cx, BlockView::end_editing_inner);
        }
        self.clear_block_selection(cx);
        let stepped = self.page.update(cx, step);
        let flat = self.visible_rows(self.page.read(cx).outline());
        let position = |target: Option<BlockId>| {
            target.and_then(|target| flat.iter().position(|&(_, id)| id == target))
        };
        let Some(idx) = position(stepped).or_else(|| position(editing)) else {
            self.focus_first_block(window, cx);
            return;
        };
        let bv = self.get_or_create(flat[idx].1, window, cx);
        if editing.is_some() {
            bv.update(cx, |bv, cx| bv.begin_editing(window, cx));
        } else {
            window.focus(&bv.focus_handle(cx), cx);
            self.reveal_row = Some(flat[idx].1);
            cx.notify();
        }
    }

    /// The blocks the block selection covers, in outline order.
    #[cfg(test)]
    fn selected_ids_for_test(&self, cx: &App) -> Vec<BlockId> {
        let flat = self.visible_rows(self.page.read(cx).outline());
        self.selected_rows(&flat)
            .map_or_default(|rows| flat[rows].iter().map(|&(_, id)| id).collect())
    }

    #[must_use]
    pub fn block_view(&self, id: BlockId) -> Option<&Entity<BlockView>> {
        self.blocks.get(&id)
    }

    /// How many block rows this view has mounted, i.e. how much of the outline
    /// is on screen. Pruned to the scope on every render.
    #[cfg(test)]
    #[must_use]
    pub fn rendered_block_count(&self) -> usize {
        self.blocks.len()
    }

    /// The linked-references section, once it has been rendered at least once.
    #[must_use]
    pub fn linked_refs(&self) -> Option<&Entity<LinkedRefsView>> {
        self.linked_refs.as_ref()
    }
}

/// The one-element slice holding the block at `path`, so a subtree can be
/// handed to the same `&[Block]` traversals the whole outline uses.
fn subtree_slice(outline: &Outline, id: BlockId) -> Option<&[Block]> {
    outline
        .path_to(id)
        .map(|path| block_slice_at(&outline.roots, &path))
}

/// A breadcrumb's text: the block's first line, cut short.
fn crumb_label(text: &str) -> String {
    const MAX_CHARS: usize = 40;
    let line = text.lines().next().unwrap_or_default().trim();
    if line.chars().count() > MAX_CHARS {
        let cut: String = line.chars().take(MAX_CHARS).collect();
        format!("{}…", cut.trim_end())
    } else if line.is_empty() {
        "…".to_string()
    } else {
        line.to_string()
    }
}

fn block_slice_at<'a>(roots: &'a [Block], path: &[usize]) -> &'a [Block] {
    let Some((&last, parents)) = path.split_last() else {
        return &[];
    };
    let mut blocks = roots;
    for &i in parents {
        blocks = &blocks[i].children;
    }
    &blocks[last..=last]
}

fn flatten_visible(roots: &[Block]) -> Vec<(usize, BlockId)> {
    fn walk(blocks: &[Block], depth: usize, out: &mut Vec<(usize, BlockId)>) {
        for b in blocks {
            out.push((depth, b.id));
            if !b.collapsed {
                walk(&b.children, depth + 1, out);
            }
        }
    }
    let mut out = Vec::new();
    walk(roots, 0, &mut out);
    out
}

/// What one row draws of the thread that joins the active block to each of
/// its ancestors, Logseq-style: down from the parent's bullet, through any
/// rows in between, then a curve into the child's bullet.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct RowThread {
    /// This block is the active one or one of its ancestors.
    on_path: bool,
    /// The thread comes down its parent's column and turns into this bullet.
    enters: bool,
    /// The thread leaves this bullet downward, toward a child on the path.
    leaves: bool,
    /// The thread passes straight through this row in that depth's column.
    passes: Option<usize>,
}

/// One `RowThread` per entry of `flat` (a `flatten_visible` result). All
/// default when `active` is `None` or not on screen.
fn thread_rows(flat: &[(usize, BlockId)], active: Option<BlockId>) -> Vec<RowThread> {
    let mut rows = vec![RowThread::default(); flat.len()];
    let Some(active) = active.and_then(|a| flat.iter().position(|&(_, id)| id == a)) else {
        return rows;
    };
    rows[active].on_path = true;
    // Walking back from a block, the first shallower row is its parent;
    // everything before that is a sibling's subtree the thread runs past.
    let mut child = active;
    for row in (0..active).rev() {
        let depth = flat[child].0;
        if depth == 0 {
            break;
        }
        if flat[row].0 < depth {
            rows[child].enters = true;
            rows[row].leaves = true;
            rows[row].on_path = true;
            child = row;
        } else {
            rows[row].passes = Some(depth - 1);
        }
    }
    rows
}

/// The x of the bullet centre for blocks at `depth`, from the row's left edge.
#[allow(clippy::cast_precision_loss)]
fn bullet_x(depth: usize) -> Pixels {
    INDENT_PER_LEVEL * depth as f32 + BULLET_COLUMN_WIDTH / 2.
}

/// A 1px vertical line centred on `depth`'s bullet column, from `top` to the
/// row's bottom — and on across the gap into the next row.
fn vertical_line(depth: usize, top: Pixels, color: gpui::Rgba) -> gpui::Div {
    div()
        .absolute()
        .left(bullet_x(depth) - px(0.5))
        .top(top)
        .bottom(-ROW_GAP)
        .w(px(1.0))
        .bg(color)
}

/// Whether a row's block has children, and if so whether they are folded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Fold {
    Leaf,
    Open,
    Folded,
}

impl Fold {
    fn of(block: &Block) -> Self {
        match (block.children.is_empty(), block.collapsed) {
            (true, _) => Self::Leaf,
            (false, false) => Self::Open,
            (false, true) => Self::Folded,
        }
    }
}

/// One outline row: indent, the fold arrow, the bullet with its guides and
/// thread, and the block itself — highlighted from the bullet on when
/// `selected`.
fn thread_row(
    depth: usize,
    thread: RowThread,
    fold: Fold,
    selected: bool,
    on_toggle: impl Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static,
    bullet: gpui::Stateful<gpui::Div>,
    bv: Entity<BlockView>,
) -> gpui::Div {
    #[allow(clippy::cast_precision_loss)]
    let indent = INDENT_PER_LEVEL * depth as f32;
    // Faint guides down every ancestor's column, then the active
    // thread over them. Both paint before the bullet so it covers
    // their ends.
    let guides = (0..depth).map(|d| vertical_line(d, px(0.), theme::thread_guide()));
    let passes = thread
        .passes
        .map(|d| vertical_line(d, px(0.), theme::accent()));
    let leaves = thread
        .leaves
        .then(|| vertical_line(depth, px(BULLET_CENTER_Y), theme::accent()));
    let enters = thread.enters.then(|| {
        // An L from the parent's column into this bullet: its left and
        // bottom borders, rounded at the corner, the bottom border
        // centred on the bullet.
        div()
            .absolute()
            .left(bullet_x(depth - 1) - px(0.5))
            .top(-ROW_GAP)
            .w(INDENT_PER_LEVEL - px(BULLET_SIZE / 2.))
            .h(ROW_GAP + px(BULLET_CENTER_Y + 0.5))
            .border_l_1()
            .border_b_1()
            .border_color(theme::accent())
            .rounded_bl(THREAD_RADIUS)
    });
    let row_id = bv.entity_id();
    // Hidden until the row (or the arrow itself, which hangs left of a root
    // row's bounds) is hovered.
    let toggle = (fold != Fold::Leaf).then(|| {
        div()
            .id(("fold-toggle", row_id))
            .debug_selector(move || format!("fold-toggle-{row_id}"))
            .absolute()
            .left(indent - FOLD_TOGGLE_WIDTH)
            .top(px(BULLET_CENTER_Y - FOLDED_RING_SIZE / 2.))
            .w(FOLD_TOGGLE_WIDTH)
            .h(px(FOLDED_RING_SIZE))
            .flex()
            .items_center()
            .justify_center()
            .text_xs()
            .text_color(theme::fg_muted())
            .cursor_pointer()
            .opacity(0.)
            .group_hover(ROW_GROUP, |s| s.opacity(1.))
            .hover(|s| s.opacity(1.).text_color(theme::fg()))
            // Don't let the outline's `track_focus` take focus from a block
            // that is being edited.
            .on_mouse_down(MouseButton::Left, |_, window, _| {
                window.prevent_default();
            })
            .on_click(on_toggle)
            .child(if fold == Fold::Folded { "▸" } else { "▾" })
    });
    div()
        .group(ROW_GROUP)
        .relative()
        .flex()
        .flex_row()
        .w_full()
        .min_w_0()
        .items_start()
        .pl(indent)
        .children(guides)
        .children(passes)
        .children(leaves)
        .children(enters)
        .children(toggle)
        .child(
            div()
                .flex()
                .flex_row()
                .flex_1()
                .min_w_0()
                .items_start()
                .rounded_sm()
                .when(selected, |el| el.bg(theme::block_selection()))
                .child(bullet)
                .child(bv),
        )
}

/// Covers a row so its prepaint sees the row's bounds, and asks for them to
/// be scrolled into view.
fn reveal_marker() -> impl IntoElement {
    canvas(autoscroll::request, |_, (), _, _| {})
        .absolute()
        .top_0()
        .left_0()
        .size_full()
}

/// The bullet dot, ringed when its block is folded. A click zooms in on
/// the block; a right-click opens the bullet menu.
fn bullet(
    row_id: gpui::EntityId,
    on_path: bool,
    fold: Fold,
    on_zoom: impl Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static,
    on_bullet_menu: impl Fn(&MouseDownEvent, &mut Window, &mut App) + 'static,
) -> gpui::Stateful<gpui::Div> {
    let bullet_color = if on_path {
        theme::accent()
    } else {
        theme::fg_muted()
    };
    let ring = if fold == Fold::Folded {
        theme::folded_bullet_ring()
    } else {
        theme::transparent()
    };
    div()
        .id(("bullet", row_id))
        .debug_selector(move || format!("bullet-{row_id}"))
        .cursor_pointer()
        .on_click(on_zoom)
        .on_mouse_down(MouseButton::Right, on_bullet_menu)
        .w(BULLET_COLUMN_WIDTH)
        .flex_none()
        .flex()
        .justify_center()
        .pt(px(BULLET_CENTER_Y - FOLDED_RING_SIZE / 2.))
        .child(
            div()
                .size(px(FOLDED_RING_SIZE))
                .flex()
                .items_center()
                .justify_center()
                .rounded_full()
                .bg(ring)
                .child(div().size(px(BULLET_SIZE)).rounded_full().bg(bullet_color)),
        )
}

fn collect_folds(blocks: &[Block], out: &mut HashMap<BlockId, Fold>) {
    for b in blocks {
        out.insert(b.id, Fold::of(b));
        collect_folds(&b.children, out);
    }
}

impl Render for OutlineView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (flat, folds, scope_root) = {
            let outline = self.page.read(cx).outline();
            let mut folds = HashMap::new();
            collect_folds(self.scoped_roots(outline), &mut folds);
            if let Some(zoom) = self.zoom() {
                // No fold arrow or ring: see `visible_rows`.
                folds.insert(zoom, Fold::Leaf);
            }
            let scope_root = self.scope_root(outline).map(|b| b.id);
            (self.visible_rows(outline), folds, scope_root)
        };
        self.blocks.retain(|id, _| folds.contains_key(id));
        self.block_subs.retain(|id, _| folds.contains_key(id));

        // The bindings target the `BlockView` key context (see BLOCK_CONTEXT),
        // but the handlers live here because the ops need the outline-wide
        // view map and traversal order. Actions dispatched from a focused
        // block bubble up through this ancestor node.
        let root = div()
            .id("outline")
            .track_focus(&self.focus_handle)
            .key_context("OutlineView")
            .on_action(cx.listener(|this, _: &FocusUp, window, cx| {
                this.move_focus(-1, window, cx);
            }))
            .on_action(cx.listener(|this, _: &FocusDown, window, cx| {
                this.move_focus(1, window, cx);
            }))
            .on_action(cx.listener(|this, _: &IndentBlock, window, cx| {
                this.update_indent_target(window, cx, Page::indent_block);
            }))
            .on_action(cx.listener(|this, _: &OutdentBlock, window, cx| {
                this.outdent_target(window, cx);
            }))
            .on_action(cx.listener(|this, _: &MoveBlockUp, window, cx| {
                this.update_focused_block(window, cx, Page::move_block_up);
            }))
            .on_action(cx.listener(|this, _: &MoveBlockDown, window, cx| {
                this.update_focused_block(window, cx, Page::move_block_down);
            }))
            .on_action(cx.listener(|this, _: &ToggleCollapse, window, cx| {
                this.toggle_focused_fold(window, cx);
            }))
            .on_action(cx.listener(|this, _: &DeleteBlock, window, cx| {
                this.delete_block(window, cx);
            }))
            .on_action(cx.listener(|this, _: &Undo, window, cx| {
                this.step_history(Page::undo, window, cx);
            }))
            .on_action(cx.listener(|this, _: &Redo, window, cx| {
                this.step_history(Page::redo, window, cx);
            }))
            .flex()
            .flex_col()
            .w_full()
            .line_height(relative(LINE_HEIGHT))
            .gap(ROW_GAP);
        let root = Self::with_block_selection_listeners(root, cx);

        // Only the page-level view scrolls: a subtree view is rendered inside
        // that scroll container, and nesting a second one would trap the wheel.
        let mut root = match self.scope {
            // The column is centred by padding the scroll container, so the
            // rows themselves never carry auto margins (see
            // `theme::content_width`).
            OutlineScope::Page { .. } => root
                .flex_1()
                .min_h_0()
                .px(theme::content_gutter(window))
                .overflow_y_scroll()
                .track_scroll(&self.scroll)
                .on_action(cx.listener(|this, action: &RevealBounds, _, cx| {
                    if autoscroll::reveal(&this.scroll, action.bounds) {
                        cx.notify();
                    }
                })),
            OutlineScope::Embedded | OutlineScope::Subtree(_) => root,
        };
        root = root.children(self.render_breadcrumb(cx));

        let active = self.active_block_id(window, cx);
        #[cfg(test)]
        {
            self.rendered_active = active;
        }
        let threads = thread_rows(&flat, active);
        let selected = self.selected_rows(&flat);
        let reveal_row = self.reveal_row.take();
        for (row, ((depth, id), thread)) in flat.into_iter().zip(threads).enumerate() {
            let bv = self.get_or_create(id, window, cx);
            bv.update(cx, |bv, _| bv.set_scope_root(scope_root == Some(id)));
            let on_toggle =
                cx.listener(move |this, _, window, cx| this.toggle_fold(id, window, cx));
            let bullet = Self::row_bullet(id, bv.entity_id(), thread.on_path, folds[&id], cx);
            let is_selected = selected.as_ref().is_some_and(|rows| rows.contains(&row));
            let row = thread_row(
                depth,
                thread,
                folds[&id],
                is_selected,
                on_toggle,
                bullet,
                bv,
            )
            .when(reveal_row == Some(id), |row| row.child(reveal_marker()));
            root = root.child(Self::with_selection_handlers(id, row, cx));
        }

        root.children(self.render_linked_refs(cx))
            .children(self.render_bullet_menu(cx))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::outline::Block;
    use crate::text_input;
    use gpui::{point, size, Modifiers, TestAppContext, VisualTestContext};

    struct TestPage(Entity<Page>);
    impl gpui::Global for TestPage {}

    /// `flatten_visible` rows of an outline with blocks at these depths.
    fn flat_of(depths: &[usize]) -> Vec<(usize, BlockId)> {
        let mut body = String::new();
        for &d in depths {
            body.push_str(&"\t".repeat(d));
            body.push_str("- x\n");
        }
        let flat = flatten_visible(&Outline::parse(&body).roots);
        assert_eq!(flat.iter().map(|&(d, _)| d).collect::<Vec<_>>(), depths);
        flat
    }

    #[test]
    fn thread_joins_each_ancestor_to_the_next_through_rows_between() {
        // a / a1 / a1x / a2 / a2y — active a2y.
        let flat = flat_of(&[0, 1, 2, 1, 2]);
        let rows = thread_rows(&flat, Some(flat[4].1));
        let none = RowThread::default();
        assert_eq!(
            rows,
            vec![
                RowThread {
                    on_path: true,
                    leaves: true,
                    ..none
                },
                // a1's subtree sits between a and a2: the thread runs past
                // it in a's column.
                RowThread {
                    passes: Some(0),
                    ..none
                },
                RowThread {
                    passes: Some(0),
                    ..none
                },
                RowThread {
                    on_path: true,
                    enters: true,
                    leaves: true,
                    ..none
                },
                RowThread {
                    on_path: true,
                    enters: true,
                    ..none
                },
            ]
        );
    }

    #[test]
    fn thread_stops_at_a_root_and_ignores_later_rows() {
        // a / b / b1 / c — active b: a root, so only its bullet lights up.
        let flat = flat_of(&[0, 0, 1, 0]);
        let rows = thread_rows(&flat, Some(flat[1].1));
        let none = RowThread::default();
        assert_eq!(
            rows,
            vec![
                none,
                RowThread {
                    on_path: true,
                    ..none
                },
                none,
                none
            ]
        );
    }

    #[test]
    fn no_thread_without_an_active_block() {
        let flat = flat_of(&[0, 1]);
        assert_eq!(thread_rows(&flat, None), vec![RowThread::default(); 2]);
    }

    /// Mount an `OutlineView` for `body` as the window root and activate the
    /// window. Same shape as `block_view::tests::mount` — focus and event
    /// dispatch only fire on active windows during `Window::draw`.
    fn mount<'a>(
        cx: &'a mut TestAppContext,
        body: &str,
    ) -> (Entity<Page>, Entity<OutlineView>, &'a mut VisualTestContext) {
        let body = body.to_string();
        let (ov, vcx) = cx.add_window_view(move |_window, cx| {
            text_input::bind_keys(cx);
            crate::block_view::bind_keys(cx);
            super::bind_keys(cx);
            let page = cx.new(|cx| Page::new("foo".into(), &body, cx));
            cx.set_global(TestPage(page));
            OutlineView::new(cx.global::<TestPage>().0.clone(), cx)
        });
        vcx.update(|window, _| window.activate_window());
        vcx.run_until_parked();
        let page = vcx.read(|cx| cx.global::<TestPage>().0.clone());
        (page, ov, vcx)
    }

    /// Same as `mount`, but the view is scoped to the first root's subtree —
    /// the shape the linked-references rows use.
    fn mount_subtree<'a>(
        cx: &'a mut TestAppContext,
        body: &str,
    ) -> (Entity<Page>, Entity<OutlineView>, &'a mut VisualTestContext) {
        let body = body.to_string();
        let (ov, vcx) = cx.add_window_view(move |_window, cx| {
            text_input::bind_keys(cx);
            crate::block_view::bind_keys(cx);
            super::bind_keys(cx);
            let page = cx.new(|cx| Page::new("foo".into(), &body, cx));
            let root = page.read(cx).outline().roots[0].id;
            cx.set_global(TestPage(page));
            OutlineView::subtree(cx.global::<TestPage>().0.clone(), root, cx)
        });
        vcx.update(|window, _| window.activate_window());
        vcx.run_until_parked();
        let page = vcx.read(|cx| cx.global::<TestPage>().0.clone());
        (page, ov, vcx)
    }

    /// Lowering is a markdown parse and every block renders on every
    /// keystroke, so a block whose text is unchanged must reuse its result.
    #[gpui::test]
    fn typing_in_one_block_does_not_lower_the_others_again(cx: &mut TestAppContext) {
        let (page, ov, cx) = mount(cx, "- a\n- b\n");
        let (a, b) = cx.read(|cx| {
            let outline = page.read(cx).outline();
            (outline.roots[0].id, outline.roots[1].id)
        });
        let lowerings = |cx: &mut VisualTestContext, id| {
            cx.read(|cx| {
                let bv = ov.read(cx).block_view(id).expect("row mounted");
                bv.read(cx).lowerings_for_test()
            })
        };
        let (a_before, b_before) = (lowerings(cx, a), lowerings(cx, b));

        focus_block(cx, &ov, a);
        cx.simulate_keystrokes("enter x y z escape");
        cx.run_until_parked();

        assert_eq!(lowerings(cx, a), a_before + 1, "a's new text lowered once");
        assert_eq!(lowerings(cx, b), b_before, "b is unchanged");

        page.update(cx, |p, cx| p.set_block_text(b, "c", cx));
        cx.run_until_parked();
        assert_eq!(lowerings(cx, b), b_before + 1, "b's new text lowered");
    }

    #[gpui::test]
    fn subtree_scope_renders_only_that_block_and_its_descendants(cx: &mut TestAppContext) {
        let (page, ov, cx) = mount_subtree(cx, "- a\n\t- a1\n- b\n");

        let (a, a1, b) = cx.read(|cx| {
            let outline = page.read(cx).outline();
            (
                outline.roots[0].id,
                outline.roots[0].children[0].id,
                outline.roots[1].id,
            )
        });

        cx.read(|cx| {
            let view = ov.read(cx);
            assert!(view.block_view(a).is_some(), "root of the subtree renders");
            assert!(view.block_view(a1).is_some(), "descendants render");
            assert!(
                view.block_view(b).is_none(),
                "a sibling outside the subtree must not render",
            );
        });
    }

    #[gpui::test]
    fn subtree_focus_clamps_at_its_own_last_block(cx: &mut TestAppContext) {
        let (page, ov, cx) = mount_subtree(cx, "- a\n\t- a1\n- b\n");

        let a1 = cx.read(|cx| page.read(cx).outline().roots[0].children[0].id);

        // Focus is precondition setup here; the behaviour under test is the key.
        cx.update(|window, cx| {
            let bv = ov
                .read(cx)
                .block_view(a1)
                .cloned()
                .expect("descendant rendered");
            window.focus(&bv.focus_handle(cx), cx);
        });
        cx.run_until_parked();

        cx.simulate_keystrokes("down");
        cx.run_until_parked();

        cx.update(|window, cx| {
            let bv = ov.read(cx).block_view(a1).cloned().expect("still cached");
            assert!(
                bv.read(cx).focus_handle(cx).is_focused(window),
                "down must not escape the subtree into the next root block",
            );
        });
    }

    #[gpui::test]
    fn enter_creates_sibling_at_same_depth(cx: &mut TestAppContext) {
        let (page, ov, cx) = mount(cx, "- a\n- b\n");

        let first_id = cx.read(|cx| page.read(cx).outline().roots[0].id);

        cx.update(|window, cx| {
            let bv = ov
                .read(cx)
                .block_view(first_id)
                .cloned()
                .unwrap_or_else(|| ov.update(cx, |o, cx| o.get_or_create(first_id, window, cx)));
            window.focus(&bv.focus_handle(cx), cx);
        });
        cx.run_until_parked();

        // First enter begins editing the focused block (#42); the second,
        // now dispatched to the TextInput, submits and creates the sibling.
        cx.simulate_keystrokes("enter enter");
        cx.run_until_parked();

        // Outline now has 3 roots in order: a, <new>, b.
        let (roots, new_id) = cx.read(|cx| {
            let outline = page.read(cx).outline();
            let roots: Vec<(BlockId, String)> = outline
                .roots
                .iter()
                .map(|b| (b.id, b.text.clone()))
                .collect();
            let new_id = outline.roots[1].id;
            (roots, new_id)
        });
        assert_eq!(roots.len(), 3, "expected new sibling inserted: {roots:?}");
        assert_eq!(roots[0].1, "a");
        assert_eq!(roots[1].1, "");
        assert_eq!(roots[2].1, "b");

        // The new block's BlockView should be mounted, editing, and focused.
        cx.update(|window, cx| {
            let new_bv = ov
                .read(cx)
                .block_view(new_id)
                .expect("new block view mounted")
                .clone();
            assert!(new_bv.read(cx).is_editing(), "new block should be editing");
            // Focus advanced to the mounted TextInput, not the wrapper handle.
            let input_focus = new_bv
                .read(cx)
                .input_focus_handle_for_test(cx)
                .expect("input mounted");
            assert!(
                input_focus.is_focused(window),
                "new block's TextInput should hold focus",
            );
        });

        assert!(cx.read(|cx| page.read(cx).dirty()));
    }

    #[gpui::test]
    fn new_block_edits_flush_back_to_outline(cx: &mut TestAppContext) {
        let (page, ov, cx) = mount(cx, "- a\n");

        let first_id = cx.read(|cx| page.read(cx).outline().roots[0].id);
        cx.update(|window, cx| {
            let bv = ov.update(cx, |o, cx| o.get_or_create(first_id, window, cx));
            window.focus(&bv.focus_handle(cx), cx);
        });
        cx.run_until_parked();

        cx.simulate_keystrokes("enter enter");
        cx.run_until_parked();

        // Write into the new block's TextInput directly, then drive the blur
        // path that mounts back to the outline. simulate_input would route
        // through the dispatch tree, which depends on draw timing this test
        // doesn't want to assert.
        let new_id = cx.read(|cx| page.read(cx).outline().roots[1].id);
        cx.update(|window, cx| {
            let new_bv = ov
                .read(cx)
                .block_view(new_id)
                .expect("new block mounted")
                .clone();
            let input = new_bv
                .read(cx)
                .input_entity_for_test()
                .expect("input mounted");
            input.update(cx, |i, cx| i.test_replace_all("hello", cx));
            new_bv.update(cx, |b, cx| b.test_end_editing(window, cx));
        });

        cx.read(|cx| {
            assert_eq!(page.read(cx).outline().get(new_id), Some("hello"));
        });
    }

    #[gpui::test]
    fn enter_on_nested_block_creates_sibling_at_same_depth(cx: &mut TestAppContext) {
        let (page, ov, cx) = mount(cx, "- a\n  - child\n");

        let child_id = cx.read(|cx| page.read(cx).outline().roots[0].children[0].id);
        cx.update(|window, cx| {
            let bv = ov.update(cx, |o, cx| o.get_or_create(child_id, window, cx));
            window.focus(&bv.focus_handle(cx), cx);
        });
        cx.run_until_parked();

        cx.simulate_keystrokes("enter enter");
        cx.run_until_parked();

        cx.read(|cx| {
            let outline = page.read(cx).outline();
            assert_eq!(outline.roots.len(), 1, "still one root");
            let children = &outline.roots[0].children;
            assert_eq!(children.len(), 2, "child got a sibling");
            assert_eq!(children[0].text, "child");
            assert_eq!(children[1].text, "");
        });
    }

    /// Editing → Viewing via blur. Realized as "focus another block": when
    /// block 2 takes focus, block 1's input loses focus, its `on_blur`
    /// listener fires, and block 1 flushes back to view mode.
    ///
    /// Done through `OutlineView` rather than `BlockView` directly because
    /// `BlockView` test setups have no second focusable element to receive
    /// focus, and `Window::blur` alone does not drive `on_blur` reliably
    /// in the headless dispatch.
    #[gpui::test]
    fn transition_editing_to_viewing_via_blur_across_blocks(cx: &mut TestAppContext) {
        use crate::block_view::BlockMode;
        let (page, ov, cx) = mount(cx, "- one\n- two\n");

        let (first_id, second_id) = cx.read(|cx| {
            let outline = page.read(cx).outline();
            (outline.roots[0].id, outline.roots[1].id)
        });

        cx.update(|window, cx| {
            let bv = ov.update(cx, |o, cx| o.get_or_create(first_id, window, cx));
            window.focus(&bv.focus_handle(cx), cx);
        });
        cx.run_until_parked();
        // Focus no longer implies editing (#42) — enter starts the edit.
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        cx.update(|window, cx| {
            // Force a draw so the input's focus_id is captured in the
            // rendered_frame focus path. Without this, the next focus
            // change can't be detected as a blur — the focus listener
            // compares against the rendered_frame's path.
            window.draw(cx).clear(cx);
        });
        cx.run_until_parked();
        cx.read(|cx| {
            let bv = ov.read(cx).block_view(first_id).expect("first mounted");
            assert!(bv.read(cx).is_editing(), "precondition: first is editing");
        });

        // Move focus to the second block; this naturally blurs the first
        // block's TextInput.
        cx.update(|window, cx| {
            let other = ov.update(cx, |o, cx| o.get_or_create(second_id, window, cx));
            window.focus(&other.focus_handle(cx), cx);
            window.draw(cx).clear(cx);
        });
        cx.run_until_parked();

        cx.read(|cx| {
            let bv = ov
                .read(cx)
                .block_view(first_id)
                .expect("first still cached");
            assert!(
                matches!(bv.read(cx).mode(), BlockMode::Viewing),
                "blurring the first block should exit its edit mode",
            );
        });
    }

    /// The page-switch mechanism for #42: `RootView::focus_current` lands on
    /// `focus_first_block`, which must leave the block focused-but-viewing —
    /// no `TextInput` mounts and the page cannot be touched by the switch.
    #[gpui::test]
    fn focus_first_block_does_not_mount_editor(cx: &mut TestAppContext) {
        let (page, ov, cx) = mount(cx, "- a\n- b\n");

        cx.update(|window, cx| {
            ov.update(cx, |o, cx| o.focus_first_block(window, cx));
        });
        cx.run_until_parked();

        cx.update(|window, cx| {
            let first_id = page.read(cx).outline().roots[0].id;
            let bv = ov
                .read(cx)
                .block_view(first_id)
                .expect("first block view cached")
                .clone();
            assert!(
                !bv.read(cx).is_editing(),
                "focus_first_block must not mount an editor (#42)",
            );
            assert!(
                bv.read(cx).focus_handle(cx).is_focused(window),
                "first block holds focus in viewing mode",
            );
        });
    }

    /// Focuses the block with `id` (mounting its view if needed) and settles.
    fn focus_block(cx: &mut VisualTestContext, ov: &Entity<OutlineView>, id: BlockId) {
        cx.update(|window, cx| {
            let bv = ov.update(cx, |o, cx| o.get_or_create(id, window, cx));
            window.focus(&bv.focus_handle(cx), cx);
        });
        cx.run_until_parked();
    }

    fn focused_id(cx: &mut VisualTestContext, ov: &Entity<OutlineView>) -> Option<BlockId> {
        cx.update(|window, cx| ov.read(cx).focused_block_id(window, cx))
    }

    fn editing_input(
        cx: &mut VisualTestContext,
        ov: &Entity<OutlineView>,
        id: BlockId,
    ) -> Entity<crate::text_input::TextInput> {
        cx.read(|cx| {
            ov.read(cx)
                .block_view(id)
                .expect("block view mounted")
                .read(cx)
                .input_entity_for_test()
                .expect("block should be editing")
        })
    }

    /// Holds the outline to the window's height, as `RootView` does, so it
    /// scrolls instead of growing.
    struct WindowSized(Entity<OutlineView>);
    impl Render for WindowSized {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div().size_full().flex().flex_col().child(self.0.clone())
        }
    }

    /// A page of `n` one-line blocks in a window too short to show them all.
    fn mount_tall(
        cx: &mut TestAppContext,
        n: usize,
    ) -> (Vec<BlockId>, Entity<OutlineView>, &mut VisualTestContext) {
        let body = (0..n)
            .map(|i| format!("- block {i}\n"))
            .collect::<Vec<_>>()
            .concat();
        let (root, vcx) = cx.add_window_view(move |_window, cx| {
            text_input::bind_keys(cx);
            crate::block_view::bind_keys(cx);
            super::bind_keys(cx);
            let page = cx.new(|cx| Page::new("foo".into(), &body, cx));
            WindowSized(cx.new(|cx| OutlineView::new(page, cx)))
        });
        vcx.update(|window, _| window.activate_window());
        vcx.simulate_resize(size(px(600.), px(200.)));
        vcx.run_until_parked();
        let ov = vcx.read(|cx| root.read(cx).0.clone());
        let ids = vcx.read(|cx| {
            let page = ov.read(cx).page.read(cx);
            page.outline().roots.iter().map(|b| b.id).collect()
        });
        (ids, ov, vcx)
    }

    /// Perf baseline (#23): redraw a page of 1000 plain-text blocks, as every
    /// keystroke does. Headless, so this times render and layout but not the
    /// GPU. Run with
    /// `cargo nextest run --release --run-ignored only --no-capture redraw_1000`.
    #[gpui::test]
    #[ignore = "timing baseline, not a pass/fail check"]
    fn redraw_1000_plain_blocks_baseline(cx: &mut TestAppContext) {
        const FRAMES: u32 = 20;
        let body = (0..1000)
            .map(|i| format!("- plain text block number {i}\n"))
            .collect::<Vec<_>>()
            .concat();
        let (_page, _ov, cx) = mount(cx, &body);
        let start = std::time::Instant::now();
        for _ in 0..FRAMES {
            // A test app draws every dirty window when the update ends.
            cx.update(|window, _| window.refresh());
        }
        let per_frame = start.elapsed() / FRAMES;
        println!("1000 plain blocks: {per_frame:?} per redraw (target < 16ms)");
    }

    fn assert_on_screen(cx: &mut VisualTestContext, id: BlockId) {
        let block = cx
            .debug_bounds(format!("block-view-{id:?}").leak())
            .expect("block painted");
        let height = cx.update(|window, _| window.viewport_size().height);
        assert!(
            block.top() >= px(0.) && block.bottom() <= height,
            "{block:?} is outside a {height:?} window",
        );
    }

    /// The block's last line, where a caret at the end of its text sits, is
    /// on screen, even if the block is taller than the window.
    fn assert_last_line_on_screen(cx: &mut VisualTestContext, id: BlockId) {
        let block = cx
            .debug_bounds(format!("block-view-{id:?}").leak())
            .expect("block painted");
        let height = cx.update(|window, _| window.viewport_size().height);
        assert!(
            block.bottom() - px(24.) >= px(0.) && block.bottom() <= height,
            "{block:?}'s last line is outside a {height:?} window",
        );
    }

    #[gpui::test]
    fn arrowing_past_the_bottom_scrolls_the_focused_block_into_view(cx: &mut TestAppContext) {
        let (ids, ov, cx) = mount_tall(cx, 30);
        focus_block(cx, &ov, ids[0]);
        for _ in 0..20 {
            cx.simulate_keystrokes("down");
        }
        cx.run_until_parked();
        assert_eq!(focused_id(cx, &ov), Some(ids[20]));
        assert_on_screen(cx, ids[20]);

        for _ in 0..20 {
            cx.simulate_keystrokes("up");
        }
        cx.run_until_parked();
        assert_on_screen(cx, ids[0]);
    }

    #[gpui::test]
    fn typing_keeps_the_caret_line_in_view(cx: &mut TestAppContext) {
        let (ids, ov, cx) = mount_tall(cx, 30);
        // Focused directly, so only the editor's caret can scroll to it.
        focus_block(cx, &ov, ids[20]);
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert_on_screen(cx, ids[20]);

        // Wrap onto several more lines below the bottom of the window.
        cx.simulate_input(&" and more words".repeat(8));
        cx.run_until_parked();
        assert_last_line_on_screen(cx, ids[20]);

        // Enter starts a new block below; its editor reveals itself too.
        cx.simulate_keystrokes("end enter");
        cx.run_until_parked();
        let new_id = cx.read(|cx| {
            ov.read(cx)
                .page
                .read(cx)
                .outline()
                .roots
                .get(21)
                .map(|b| b.id)
        });
        let new_id = new_id.expect("enter inserted a block");
        assert_ne!(new_id, ids[21]);
        assert_on_screen(cx, new_id);
    }

    #[gpui::test]
    fn rows_match_logseq_vertical_rhythm(cx: &mut TestAppContext) {
        let (page, _ov, cx) = mount(cx, "- a\n- b\n");
        cx.run_until_parked();
        let (a, b) = cx.read(|cx| {
            let outline = page.read(cx).outline();
            (outline.roots[0].id, outline.roots[1].id)
        });
        let mut top = |id: BlockId| {
            // `debug_bounds` wants a `'static` name; leaking one is fine in a test.
            let name: &'static str = format!("block-view-{id:?}").leak();
            cx.debug_bounds(name).expect("block painted").top()
        };
        let pitch = top(b) - top(a);
        assert_eq!(pitch, px(31.), "Logseq steps single-line rows 31px apart");
    }

    // ── #44: keyboard navigation and block operations ──────────────────

    #[gpui::test]
    fn up_down_move_focus_through_visible_blocks(cx: &mut TestAppContext) {
        let (page, ov, cx) = mount(cx, "- a\n- b\n");
        let (a, b) = cx.read(|cx| {
            let outline = page.read(cx).outline();
            (outline.roots[0].id, outline.roots[1].id)
        });

        focus_block(cx, &ov, a);

        cx.simulate_keystrokes("down");
        cx.run_until_parked();
        assert_eq!(focused_id(cx, &ov), Some(b), "down moves to next block");

        cx.simulate_keystrokes("down");
        cx.run_until_parked();
        assert_eq!(
            focused_id(cx, &ov),
            Some(b),
            "down clamps at the last block"
        );

        cx.simulate_keystrokes("up");
        cx.run_until_parked();
        assert_eq!(focused_id(cx, &ov), Some(a), "up moves back to the first");

        cx.simulate_keystrokes("up");
        cx.run_until_parked();
        assert_eq!(focused_id(cx, &ov), Some(a), "up clamps at the first block");
    }

    #[gpui::test]
    fn vertical_arrows_move_visual_rows_and_collapse_active_selection(cx: &mut TestAppContext) {
        let body = format!("- {}\n", "alpha beta gamma delta ".repeat(12));
        let (page, ov, cx) = mount(cx, &body);
        cx.simulate_resize(size(px(240.), px(600.)));
        cx.run_until_parked();
        let block = cx.read(|cx| page.read(cx).outline().roots[0].id);

        focus_block(cx, &ov, block);
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        let input = editing_input(cx, &ov, block);
        let (row_count, input_bounds) = cx.read(|cx| {
            let input = input.read(cx);
            (
                input.visual_row_count_for_test(),
                input.layout_bounds_for_test(),
            )
        });
        assert!(
            row_count.is_some_and(|rows| rows > 2),
            "precondition: editor wraps to several visual rows; \
             rows={row_count:?}, bounds={input_bounds:?}",
        );

        cx.simulate_keystrokes("home shift-right shift-right down");
        cx.run_until_parked();
        cx.read(|cx| {
            let input = input.read(cx);
            assert!(
                input.selected_range().is_empty(),
                "plain Down clears an active selection",
            );
            assert_eq!(
                input.visual_row_for_test(),
                Some(1),
                "movement continues from the active selection head",
            );
        });

        let before_shifted = cx.read(|cx| {
            let input = input.read(cx);
            (input.cursor_offset_for_test(), input.visual_row_for_test())
        });
        cx.simulate_keystrokes("shift-down shift-up");
        cx.run_until_parked();
        cx.read(|cx| {
            let input = input.read(cx);
            assert_eq!(
                (input.cursor_offset_for_test(), input.visual_row_for_test(),),
                before_shifted,
                "Shift-Up/Down remain unbound in block editors",
            );
        });
    }

    #[gpui::test]
    #[allow(clippy::too_many_lines)] // One end-to-end scenario verifies sticky x before, during, and after transfer.
    fn vertical_arrows_cross_blocks_and_preserve_sticky_screen_column(cx: &mut TestAppContext) {
        let root_text = format!("{}alpha beta x", "alpha beta gamma delta ".repeat(9));
        let child_text = "one two three four five six ".repeat(10);
        let body = format!("- {root_text}\n  - {child_text}\n");
        let (page, ov, cx) = mount(cx, &body);
        cx.simulate_resize(size(px(280.), px(700.)));
        cx.run_until_parked();
        let (root, child) = cx.read(|cx| {
            let outline = page.read(cx).outline();
            (outline.roots[0].id, outline.roots[0].children[0].id)
        });

        focus_block(cx, &ov, root);
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        let root_input = editing_input(cx, &ov, root);
        let (click, rows) = cx.read(|cx| {
            let input = root_input.read(cx);
            let bounds = input.layout_bounds_for_test().expect("root layout");
            let line_height = input.line_height_for_test().expect("line height");
            (
                point(bounds.left() + px(200.), bounds.top() + line_height / 2.),
                input.visual_row_count_for_test().expect("row count"),
            )
        });
        assert!(rows > 2, "precondition: root wraps");
        cx.simulate_click(click, Modifiers::default());
        cx.run_until_parked();
        let preferred_x = cx.read(|cx| {
            root_input
                .read(cx)
                .cursor_screen_position_for_test()
                .expect("cursor position")
                .x
        });

        for _ in 1..rows {
            cx.simulate_keystrokes("down");
            cx.run_until_parked();
        }
        assert!(
            cx.read(|cx| root_input.read(cx).visual_row_for_test()) == Some(rows - 1),
            "caret should reach the root's last visual row before crossing",
        );
        let clamped_x = cx.read(|cx| {
            root_input
                .read(cx)
                .cursor_screen_position_for_test()
                .expect("cursor on last root row")
                .x
        });
        let (first_width, last_width) = cx.read(|cx| {
            let input = root_input.read(cx);
            (
                input.visual_row_width_for_test(0),
                input.visual_row_width_for_test(rows - 1),
            )
        });
        assert!(
            clamped_x + px(8.) < preferred_x,
            "precondition: the short last row clamps the sticky column; \
             preferred={preferred_x:?}, clamped={clamped_x:?}, \
             first_width={first_width:?}, last_width={last_width:?}",
        );

        cx.simulate_keystrokes("down");
        cx.run_until_parked();
        let child_input = editing_input(cx, &ov, child);
        cx.update(|window, cx| {
            let root_view = ov.read(cx).block_view(root).expect("root cached").read(cx);
            let child_view = ov
                .read(cx)
                .block_view(child)
                .expect("child cached")
                .read(cx);
            assert!(!root_view.is_editing(), "source exits edit mode normally");
            assert!(child_view.is_editing(), "destination enters edit mode");
            assert!(
                child_input.focus_handle(cx).is_focused(window),
                "destination TextInput receives focus",
            );
        });
        cx.read(|cx| {
            let input = child_input.read(cx);
            assert_eq!(
                input.visual_row_for_test(),
                Some(0),
                "Down enters the next block on its first visual row",
            );
            let destination_x = input
                .cursor_screen_position_for_test()
                .expect("destination cursor")
                .x;
            assert!(
                (destination_x - preferred_x).abs() <= px(8.),
                "absolute screen column should survive indentation: \
                 preferred={preferred_x:?}, destination={destination_x:?}",
            );
        });

        cx.simulate_keystrokes("up");
        cx.run_until_parked();
        let root_input = editing_input(cx, &ov, root);
        cx.read(|cx| {
            let input = root_input.read(cx);
            assert_eq!(
                input.visual_row_for_test(),
                input
                    .visual_row_count_for_test()
                    .map(|row_count| row_count - 1),
                "Up enters the previous block on its last visual row",
            );
            let destination_x = input
                .cursor_screen_position_for_test()
                .expect("destination cursor")
                .x;
            assert!(
                (destination_x - clamped_x).abs() <= px(8.),
                "Up lands on the sticky column, clamped by the short last row: \
                 clamped={clamped_x:?}, destination={destination_x:?}",
            );
        });
    }

    #[gpui::test]
    fn thread_follows_a_vertical_edit_move_on_the_same_frame(cx: &mut TestAppContext) {
        let (page, ov, cx) = mount(cx, "- a\n\t- b\n\t- c\n");
        let (b, c) = cx.read(|cx| {
            let outline = page.read(cx).outline();
            (
                outline.roots[0].children[0].id,
                outline.roots[0].children[1].id,
            )
        });

        focus_block(cx, &ov, c);
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert_eq!(cx.read(|cx| ov.read(cx).rendered_active), Some(c));

        // The move mounts b's editor and focuses it in one go: the render
        // that follows must already thread to b, not wait for another frame.
        cx.simulate_keystrokes("up");
        assert_eq!(cx.read(|cx| ov.read(cx).rendered_active), Some(b));
    }

    #[gpui::test]
    fn vertical_edit_move_closes_the_source_editor_on_the_same_frame(cx: &mut TestAppContext) {
        let (page, ov, cx) = mount(cx, "- a\n- b\n");
        let (a, b) = cx.read(|cx| {
            let outline = page.read(cx).outline();
            (outline.roots[0].id, outline.roots[1].id)
        });

        focus_block(cx, &ov, b);
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();

        // The source's blur listener runs in gpui's post-draw focus phase,
        // where `notify` does not schedule a redraw, so b stayed on screen as
        // an editor until the next keystroke. The move itself must close it,
        // before any frame — hence asserting inside the same update, which a
        // simulated keystroke (it draws, running the blur listener) cannot.
        cx.update(|window, cx| {
            ov.update(cx, |ov, cx| {
                let request = crate::block_view::AdjacentEditRequest {
                    direction: VerticalDirection::Up,
                    preferred_screen_x: px(0.),
                };
                ov.move_edit_to_adjacent(b, request, window, cx);
                let view = |id| ov.block_view(id).expect("mounted").read(cx);
                assert!(view(a).is_editing(), "destination enters edit mode");
                assert!(!view(b).is_editing(), "source leaves edit mode at once");
            });
        });
    }

    #[gpui::test]
    fn vertical_edit_navigation_respects_collapse_and_outline_boundaries(cx: &mut TestAppContext) {
        let (page, ov, cx) = mount(cx, "- parent\n  - hidden\n- next\n");
        let (parent, hidden, next) = cx.read(|cx| {
            let outline = page.read(cx).outline();
            (
                outline.roots[0].id,
                outline.roots[0].children[0].id,
                outline.roots[1].id,
            )
        });

        focus_block(cx, &ov, parent);
        cx.simulate_keystrokes(&format!("{}-enter", crate::cmd_key()));
        cx.run_until_parked();
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        cx.simulate_keystrokes("home up");
        cx.run_until_parked();
        assert!(
            cx.read(|cx| ov
                .read(cx)
                .block_view(parent)
                .expect("parent mounted")
                .read(cx)
                .is_editing()),
            "Up clamps at the first visible block without leaving edit mode",
        );

        cx.simulate_keystrokes("end down");
        cx.run_until_parked();
        assert!(
            cx.read(|cx| ov
                .read(cx)
                .block_view(next)
                .expect("next mounted")
                .read(cx)
                .is_editing()),
            "collapsed descendants must be skipped",
        );
        assert!(
            cx.read(|cx| ov
                .read(cx)
                .block_view(hidden)
                .is_none_or(|view| !view.read(cx).is_editing())),
            "hidden child must not receive the edit transfer",
        );

        cx.simulate_keystrokes("end down");
        cx.run_until_parked();
        assert!(
            cx.read(|cx| ov
                .read(cx)
                .block_view(next)
                .expect("next mounted")
                .read(cx)
                .is_editing()),
            "Down clamps at the last visible block without leaving edit mode",
        );
    }

    #[gpui::test]
    fn tab_indents_focused_block(cx: &mut TestAppContext) {
        let (page, ov, cx) = mount(cx, "- a\n- b\n");
        let b = cx.read(|cx| page.read(cx).outline().roots[1].id);

        focus_block(cx, &ov, b);
        cx.simulate_keystrokes("tab");
        cx.run_until_parked();

        cx.read(|cx| {
            let outline = page.read(cx).outline();
            assert_eq!(outline.roots.len(), 1, "b indented under a");
            assert_eq!(outline.roots[0].children[0].text, "b");
            assert!(page.read(cx).dirty(), "structural edit dirties the page");
        });
        assert_eq!(focused_id(cx, &ov), Some(b), "focus stays on the block");
    }

    #[gpui::test]
    fn shift_tab_outdents_focused_block(cx: &mut TestAppContext) {
        let (page, ov, cx) = mount(cx, "- a\n  - b\n");
        let b = cx.read(|cx| page.read(cx).outline().roots[0].children[0].id);

        focus_block(cx, &ov, b);
        cx.simulate_keystrokes("shift-tab");
        cx.run_until_parked();

        cx.read(|cx| {
            let outline = page.read(cx).outline();
            assert_eq!(outline.roots.len(), 2, "b raised to root level");
            assert_eq!(outline.roots[1].text, "b");
        });
    }

    #[gpui::test]
    fn cmd_shift_up_down_move_block_among_siblings(cx: &mut TestAppContext) {
        let (page, ov, cx) = mount(cx, "- a\n- b\n");
        let a = cx.read(|cx| page.read(cx).outline().roots[0].id);

        focus_block(cx, &ov, a);
        cx.simulate_keystrokes(&format!("{}-shift-down", crate::cmd_key()));
        cx.run_until_parked();

        cx.read(|cx| {
            let outline = page.read(cx).outline();
            assert_eq!(outline.roots[0].text, "b");
            assert_eq!(outline.roots[1].text, "a");
        });

        cx.simulate_keystrokes(&format!("{}-shift-up", crate::cmd_key()));
        cx.run_until_parked();

        cx.read(|cx| {
            let outline = page.read(cx).outline();
            assert_eq!(outline.roots[0].text, "a", "cmd-shift-up moves it back");
        });
    }

    /// Right-clicks `id`'s bullet, then clicks `item` in the menu it opens.
    fn bullet_menu_click(
        cx: &mut VisualTestContext,
        ov: &Entity<OutlineView>,
        id: BlockId,
        item: &str,
    ) {
        let entity = cx.read(|cx| ov.read(cx).block_view(id).expect("row mounted").entity_id());
        let bullet = cx
            .debug_bounds(format!("bullet-{entity}").leak())
            .expect("bullet painted")
            .center();
        cx.simulate_mouse_down(bullet, MouseButton::Right, Modifiers::default());
        cx.simulate_mouse_up(bullet, MouseButton::Right, Modifiers::default());
        cx.run_until_parked();
        let item = cx
            .debug_bounds(format!("bullet-menu-{item}").leak())
            .expect("menu open")
            .center();
        cx.simulate_click(item, Modifiers::default());
        cx.run_until_parked();
        assert!(
            cx.debug_bounds("bullet-menu-Copy").is_none(),
            "choosing an item closes the menu",
        );
    }

    fn clipboard(cx: &mut VisualTestContext) -> Option<String> {
        cx.update(|_, cx| cx.read_from_clipboard().and_then(|item| item.text()))
    }

    #[gpui::test]
    fn bullet_menu_copy_puts_the_subtree_on_the_clipboard(cx: &mut TestAppContext) {
        let body = "- a\n- b\n  - c\n- d\n";
        let (page, ov, cx) = mount(cx, body);
        let b = cx.read(|cx| page.read(cx).outline().roots[1].id);

        bullet_menu_click(cx, &ov, b, "Copy");

        assert_eq!(clipboard(cx).as_deref(), Some("- b\n  - c\n"));
        cx.read(|cx| {
            assert_eq!(
                page.read(cx).outline().serialize(),
                body,
                "copy changes nothing"
            );
            assert!(!page.read(cx).dirty());
        });
    }

    #[gpui::test]
    fn bullet_menu_cut_copies_then_deletes_undoably(cx: &mut TestAppContext) {
        let body = "- a\n  - b\n    - c\n- d\n";
        let (page, ov, cx) = mount(cx, body);
        let (a, b) = cx.read(|cx| {
            let outline = page.read(cx).outline();
            (outline.roots[0].id, outline.roots[0].children[0].id)
        });

        bullet_menu_click(cx, &ov, b, "Cut");

        assert_eq!(clipboard(cx).as_deref(), Some("- b\n  - c\n"));
        cx.read(|cx| assert_eq!(page.read(cx).outline().serialize(), "- a\n- d\n"));
        assert_eq!(focused_id(cx, &ov), Some(a), "previous block takes focus");

        cx.simulate_keystrokes(&format!("{}-z", crate::cmd_key()));
        cx.run_until_parked();
        cx.read(|cx| assert_eq!(page.read(cx).outline().serialize(), body));
    }

    /// Copy a bullet, then paste into an empty block: the same tree comes
    /// back as blocks, not as one line of markdown.
    #[gpui::test]
    fn pasting_a_copied_bullet_recreates_its_children(cx: &mut TestAppContext) {
        let tree = "- # h1\n  - ## h2\n    - ### h3\n      - #### h4\n";
        let (page, ov, cx) = mount(cx, &format!("{tree}-\n"));
        let (h1, empty) = cx.read(|cx| {
            let outline = page.read(cx).outline();
            (outline.roots[0].id, outline.roots[1].id)
        });

        bullet_menu_click(cx, &ov, h1, "Copy");
        focus_block(cx, &ov, empty);
        cx.simulate_keystrokes("enter");
        cx.simulate_keystrokes(&format!("{}-v", crate::cmd_key()));
        cx.run_until_parked();

        cx.read(|cx| {
            assert_eq!(page.read(cx).outline().serialize(), format!("{tree}{tree}"));
        });
        assert_eq!(
            focused_id(cx, &ov),
            Some(empty),
            "the pasted-into block keeps focus"
        );
        cx.read(|cx| {
            let bv = ov.read(cx).block_view(empty).unwrap();
            assert!(!bv.read(cx).is_editing(), "the paste ends the edit");
        });
    }

    #[gpui::test]
    fn plain_text_still_pastes_into_the_editor(cx: &mut TestAppContext) {
        let (page, ov, cx) = mount(cx, "- a\n");
        let a = cx.read(|cx| page.read(cx).outline().roots[0].id);
        cx.update(|_, cx| cx.write_to_clipboard(gpui::ClipboardItem::new_string("bc".into())));

        focus_block(cx, &ov, a);
        cx.simulate_keystrokes("enter");
        cx.simulate_keystrokes(&format!("{}-v", crate::cmd_key()));
        cx.run_until_parked();

        cx.read(|cx| assert_eq!(page.read(cx).outline().serialize(), "- abc\n"));
    }

    /// Gives the test a graph to save pasted images into; returns the one
    /// link a paste should produce once `assets/` holds a single file.
    fn with_graph(cx: &mut TestAppContext) -> tempfile::TempDir {
        let root = tempfile::tempdir().unwrap();
        let store = crate::store::NotesStore::new(root.path()).unwrap();
        cx.update(|cx| {
            cx.set_global(PageRegistry::new(store));
            cx.set_global(crate::errors::LastError::default());
        });
        root
    }

    fn only_asset_link(root: &std::path::Path, alt: &str) -> String {
        let names: Vec<String> = std::fs::read_dir(root.join("assets"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names.len(), 1, "one file saved: {names:?}");
        format!("![{alt}](../assets/{})", names[0])
    }

    fn copy_png(cx: &mut VisualTestContext) {
        let image = gpui::Image::from_bytes(gpui::ImageFormat::Png, b"png".to_vec());
        cx.update(|_, cx| cx.write_to_clipboard(gpui::ClipboardItem::new_image(&image)));
    }

    #[gpui::test]
    fn pasting_an_image_mid_edit_links_it_at_the_caret(cx: &mut TestAppContext) {
        let root = with_graph(cx);
        let (page, ov, cx) = mount(cx, "- ab\n");
        let a = cx.read(|cx| page.read(cx).outline().roots[0].id);
        copy_png(cx);

        focus_block(cx, &ov, a);
        cx.simulate_keystrokes("enter left");
        cx.simulate_keystrokes(&format!("{}-v", crate::cmd_key()));
        cx.run_until_parked();

        let link = only_asset_link(root.path(), "image.png");
        assert!(link.starts_with("![image.png](../assets/image_"), "{link}");
        cx.read(|cx| {
            assert_eq!(page.read(cx).outline().roots[0].text, format!("a{link}b"));
        });
    }

    #[gpui::test]
    fn pasting_an_image_onto_a_viewed_block_adds_a_bullet(cx: &mut TestAppContext) {
        let root = with_graph(cx);
        let (page, ov, cx) = mount(cx, "- a\n- b\n");
        let a = cx.read(|cx| page.read(cx).outline().roots[0].id);
        copy_png(cx);

        focus_block(cx, &ov, a);
        cx.simulate_keystrokes(&format!("{}-v", crate::cmd_key()));
        cx.run_until_parked();

        let link = only_asset_link(root.path(), "image.png");
        cx.read(|cx| {
            assert_eq!(
                page.read(cx).outline().serialize(),
                format!("- a\n- {link}\n- b\n")
            );
        });
    }

    #[gpui::test]
    fn pasting_a_copied_image_file_copies_it_into_assets(cx: &mut TestAppContext) {
        let root = with_graph(cx);
        let src = root.path().join("shot.jpg");
        std::fs::write(&src, b"jpg").unwrap();
        let (page, ov, cx) = mount(cx, "- \n");
        let a = cx.read(|cx| page.read(cx).outline().roots[0].id);
        cx.update(|_, cx| {
            cx.write_to_clipboard(gpui::ClipboardItem {
                entries: vec![
                    gpui::ClipboardEntry::ExternalPaths(gpui::ExternalPaths(
                        [src.clone()].into_iter().collect(),
                    )),
                    "shot.jpg".to_string().into(),
                ],
            });
        });

        focus_block(cx, &ov, a);
        cx.simulate_keystrokes("enter");
        cx.simulate_keystrokes(&format!("{}-v", crate::cmd_key()));
        cx.run_until_parked();

        let link = only_asset_link(root.path(), "shot.jpg");
        cx.read(|cx| assert_eq!(page.read(cx).outline().roots[0].text, link));
        assert!(src.exists(), "the original stays where it was");
    }

    /// Multi-line plain text keeps its line breaks instead of being joined
    /// onto one line (#79).
    #[gpui::test]
    fn plain_text_paste_keeps_newlines(cx: &mut TestAppContext) {
        let (page, ov, cx) = mount(cx, "- a\n");
        let a = cx.read(|cx| page.read(cx).outline().roots[0].id);
        cx.update(|_, cx| {
            cx.write_to_clipboard(gpui::ClipboardItem::new_string("b\r\nc".into()));
        });

        focus_block(cx, &ov, a);
        cx.simulate_keystrokes("enter");
        cx.simulate_keystrokes(&format!("{}-v", crate::cmd_key()));
        cx.run_until_parked();

        cx.read(|cx| assert_eq!(page.read(cx).outline().roots[0].text, "ab\nc"));
    }

    #[gpui::test]
    fn clicking_outside_the_bullet_menu_closes_it(cx: &mut TestAppContext) {
        let (page, ov, cx) = mount(cx, "- a\n- b\n");
        let a = cx.read(|cx| page.read(cx).outline().roots[0].id);
        let entity = cx.read(|cx| ov.read(cx).block_view(a).unwrap().entity_id());
        let bullet = cx
            .debug_bounds(format!("bullet-{entity}").leak())
            .unwrap()
            .center();
        cx.simulate_mouse_down(bullet, MouseButton::Right, Modifiers::default());
        cx.simulate_mouse_up(bullet, MouseButton::Right, Modifiers::default());
        cx.run_until_parked();
        assert!(cx.debug_bounds("bullet-menu-Copy").is_some(), "menu open");

        cx.simulate_click(point(px(1.), px(1.)), Modifiers::default());
        cx.run_until_parked();
        assert!(cx.debug_bounds("bullet-menu-Copy").is_none(), "menu closed");
    }

    /// Right-clicking a misspelled word mid-edit opens the spelling menu
    /// without the block or outline taking focus and ending the edit.
    #[gpui::test]
    fn spelling_menu_keeps_the_block_editing(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("dictionary.txt");
        cx.update(|cx| {
            cx.set_global(crate::spellcheck::SpellChecker::new(Some(path.clone())));
        });
        let (page, ov, cx) = mount(cx, "- teh cat\n");
        let a = cx.read(|cx| page.read(cx).outline().roots[0].id);
        focus_block(cx, &ov, a);
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();

        let bv = cx.read(|cx| ov.read(cx).block_view(a).unwrap().clone());
        let input = cx.read(|cx| bv.read(cx).input_entity_for_test().expect("editing"));
        let word = cx.read(|cx| {
            input
                .read(cx)
                .point_for_offset_for_test(1)
                .expect("painted")
        });
        cx.simulate_mouse_down(word, MouseButton::Right, Modifiers::default());
        cx.simulate_mouse_up(word, MouseButton::Right, Modifiers::default());
        cx.run_until_parked();
        let add = cx
            .debug_bounds("spell-menu-add")
            .expect("menu open")
            .center();
        cx.read(|cx| assert!(bv.read(cx).is_editing(), "right-click keeps editing"));

        cx.simulate_click(add, Modifiers::default());
        cx.run_until_parked();
        cx.read(|cx| assert!(bv.read(cx).is_editing(), "choosing the item keeps editing"));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "teh\n");
    }

    /// Clicks the fold arrow on `id`'s row.
    fn click_fold_toggle(cx: &mut VisualTestContext, ov: &Entity<OutlineView>, id: BlockId) {
        let entity = cx.read(|cx| ov.read(cx).block_view(id).expect("row mounted").entity_id());
        // `debug_bounds` wants a `'static` name; leaking one is fine in a test.
        let name: &'static str = format!("fold-toggle-{entity}").leak();
        let center = cx.debug_bounds(name).expect("fold arrow painted").center();
        cx.simulate_click(center, Modifiers::default());
        cx.run_until_parked();
    }

    #[gpui::test]
    fn clicking_the_fold_arrow_folds_and_unfolds_without_dirtying(cx: &mut TestAppContext) {
        let (page, ov, cx) = mount(cx, "- a\n  - b\n- c\n");
        cx.run_until_parked();
        let (a, c) = cx.read(|cx| {
            let outline = page.read(cx).outline();
            (outline.roots[0].id, outline.roots[1].id)
        });
        let c_entity = cx.read(|cx| ov.read(cx).block_view(c).unwrap().entity_id());
        assert!(
            cx.debug_bounds(format!("fold-toggle-{c_entity}").leak())
                .is_none(),
            "a childless block has no arrow",
        );

        click_fold_toggle(cx, &ov, a);
        cx.read(|cx| {
            let outline = page.read(cx).outline();
            assert!(outline.roots[0].collapsed, "a folded");
            assert_eq!(flatten_visible(&outline.roots).len(), 2, "b hidden");
            assert!(!page.read(cx).dirty(), "folding must not dirty the page");
        });

        click_fold_toggle(cx, &ov, a);
        cx.read(|cx| {
            assert!(!page.read(cx).outline().roots[0].collapsed, "a unfolded");
        });
    }

    #[gpui::test]
    fn folding_away_the_edited_block_moves_focus_to_the_folded_one(cx: &mut TestAppContext) {
        let (page, ov, cx) = mount(cx, "- a\n  - b\n");
        cx.run_until_parked();
        let (a, b) = cx.read(|cx| {
            let outline = page.read(cx).outline();
            (outline.roots[0].id, outline.roots[0].children[0].id)
        });
        focus_block(cx, &ov, b);
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        editing_input(cx, &ov, b);

        click_fold_toggle(cx, &ov, a);
        assert_eq!(
            focused_id(cx, &ov),
            Some(a),
            "focus lands on the folded block"
        );
        cx.read(|cx| {
            let bv = ov.read(cx).block_view(b).expect("b still cached");
            assert!(!bv.read(cx).is_editing(), "b's editor closed");
        });
    }

    #[gpui::test]
    fn primary_modifier_enter_toggles_collapse_without_dirtying(cx: &mut TestAppContext) {
        let (page, ov, cx) = mount(cx, "- a\n  - b\n");
        let a = cx.read(|cx| page.read(cx).outline().roots[0].id);
        let shortcut = format!("{}-enter", crate::cmd_key());

        focus_block(cx, &ov, a);
        cx.simulate_keystrokes(&shortcut);
        cx.run_until_parked();

        cx.read(|cx| {
            let outline = page.read(cx).outline();
            assert!(outline.roots[0].collapsed, "a collapsed");
            assert_eq!(
                flatten_visible(&outline.roots).len(),
                1,
                "collapsed child hidden from the visible order",
            );
            assert!(
                !page.read(cx).dirty(),
                "collapse is view-only state — must not dirty the page",
            );
        });

        cx.simulate_keystrokes(&shortcut);
        cx.run_until_parked();
        cx.read(|cx| {
            assert!(!page.read(cx).outline().roots[0].collapsed, "re-expanded");
        });
    }

    #[gpui::test]
    fn backspace_removes_the_block_and_focuses_previous(cx: &mut TestAppContext) {
        delete_key_removes_the_block_and_focuses_previous(cx, "backspace");
    }

    #[gpui::test]
    fn delete_removes_the_block_and_focuses_previous(cx: &mut TestAppContext) {
        delete_key_removes_the_block_and_focuses_previous(cx, "delete");
    }

    fn delete_key_removes_the_block_and_focuses_previous(cx: &mut TestAppContext, key: &str) {
        let (page, ov, cx) = mount(cx, "- a\n- b\n  - c\n- d\n");
        let (a, b) = cx.read(|cx| {
            let outline = page.read(cx).outline();
            (outline.roots[0].id, outline.roots[1].id)
        });

        focus_block(cx, &ov, b);
        cx.simulate_keystrokes(key);
        cx.run_until_parked();

        cx.read(|cx| {
            assert_eq!(
                page.read(cx).outline().serialize(),
                "- a\n- d\n",
                "the block and its children are gone",
            );
        });
        assert_eq!(focused_id(cx, &ov), Some(a), "previous block takes focus");
    }

    /// The first block hands focus to the block after its subtree, not to
    /// its own (also deleted) child.
    #[gpui::test]
    fn deleting_the_first_block_focuses_the_next_survivor(cx: &mut TestAppContext) {
        let (page, ov, cx) = mount(cx, "- a\n  - a1\n- b\n");
        let (a, b) = cx.read(|cx| {
            let outline = page.read(cx).outline();
            (outline.roots[0].id, outline.roots[1].id)
        });

        focus_block(cx, &ov, a);
        cx.simulate_keystrokes("delete");
        cx.run_until_parked();

        cx.read(|cx| assert_eq!(page.read(cx).outline().serialize(), "- b\n"));
        assert_eq!(focused_id(cx, &ov), Some(b));
    }

    #[gpui::test]
    fn deleting_the_only_block_is_noop(cx: &mut TestAppContext) {
        let (page, ov, cx) = mount(cx, "- a\n  - a1\n");
        let a = cx.read(|cx| page.read(cx).outline().roots[0].id);

        focus_block(cx, &ov, a);
        cx.simulate_keystrokes("backspace");
        cx.run_until_parked();

        cx.read(|cx| assert_eq!(page.read(cx).outline().serialize(), "- a\n  - a1\n"));
    }

    #[gpui::test]
    fn undo_restores_deleted_blocks_in_reverse_order(cx: &mut TestAppContext) {
        let body = "- a\n- b\n  - c\n- d\n";
        let (page, ov, cx) = mount(cx, body);
        let (c, d) = cx.read(|cx| {
            let outline = page.read(cx).outline();
            (outline.roots[1].children[0].id, outline.roots[2].id)
        });
        let undo = format!("{}-z", crate::cmd_key());

        // Deleting d focuses c, the previous visible block; then c goes too.
        focus_block(cx, &ov, d);
        cx.simulate_keystrokes("backspace backspace");
        cx.run_until_parked();
        cx.read(|cx| assert_eq!(page.read(cx).outline().serialize(), "- a\n- b\n"));

        cx.simulate_keystrokes(&undo);
        cx.run_until_parked();
        cx.read(|cx| assert_eq!(page.read(cx).outline().serialize(), "- a\n- b\n  - c\n"));
        assert_eq!(
            focused_id(cx, &ov),
            Some(c),
            "the restored block is focused"
        );

        cx.simulate_keystrokes(&undo);
        cx.run_until_parked();
        cx.read(|cx| assert_eq!(page.read(cx).outline().serialize(), body));
        assert_eq!(focused_id(cx, &ov), Some(d));

        // Nothing left to undo.
        cx.simulate_keystrokes(&undo);
        cx.run_until_parked();
        cx.read(|cx| assert_eq!(page.read(cx).outline().serialize(), body));
    }

    #[gpui::test]
    fn undo_and_redo_step_through_text_and_structural_edits(cx: &mut TestAppContext) {
        let (page, ov, cx) = mount(cx, "- a\n- b\n");
        let b = cx.read(|cx| page.read(cx).outline().roots[1].id);
        let cmd = crate::cmd_key();
        let serialized =
            |cx: &mut VisualTestContext| cx.read(|cx| page.read(cx).body().to_string());

        focus_block(cx, &ov, b);
        cx.simulate_keystrokes("enter");
        cx.simulate_input("xy");
        cx.simulate_keystrokes("escape tab");
        cx.run_until_parked();
        assert_eq!(serialized(cx), "- a\n  - bxy\n");

        cx.simulate_keystrokes(&format!("{cmd}-z"));
        cx.run_until_parked();
        assert_eq!(serialized(cx), "- a\n- bxy\n", "undo the indent");
        assert_eq!(focused_id(cx, &ov), Some(b));

        cx.simulate_keystrokes(&format!("{cmd}-z"));
        cx.run_until_parked();
        assert_eq!(
            serialized(cx),
            "- a\n- b\n",
            "the typing undoes as one step"
        );

        cx.simulate_keystrokes(&format!("{cmd}-shift-z {cmd}-shift-z"));
        cx.run_until_parked();
        assert_eq!(serialized(cx), "- a\n  - bxy\n");

        // A new edit drops what was left to redo.
        cx.simulate_keystrokes(&format!("{cmd}-z {cmd}-shift-up {cmd}-shift-z"));
        cx.run_until_parked();
        assert_eq!(serialized(cx), "- bxy\n- a\n");
    }

    /// Mid-edit, undo replaces the editor's text and editing carries on, on
    /// whichever block the step touched.
    #[gpui::test]
    fn undo_mid_edit_keeps_editing(cx: &mut TestAppContext) {
        let (page, ov, cx) = mount(cx, "- a\n");
        let a = cx.read(|cx| page.read(cx).outline().roots[0].id);
        let undo = format!("{}-z", crate::cmd_key());

        focus_block(cx, &ov, a);
        cx.simulate_keystrokes("enter");
        cx.simulate_input("1");
        cx.simulate_keystrokes("enter");
        cx.simulate_input("z");
        cx.run_until_parked();
        let texts = |cx: &mut VisualTestContext| {
            cx.read(|cx| {
                let roots = &page.read(cx).outline().roots;
                roots.iter().map(|b| b.text.clone()).collect::<Vec<_>>()
            })
        };
        assert_eq!(texts(cx), ["a1", "z"]);
        let new = cx.read(|cx| page.read(cx).outline().roots[1].id);

        cx.simulate_keystrokes(&undo);
        cx.run_until_parked();
        assert_eq!(texts(cx), ["a1", ""]);
        let input = editing_input(cx, &ov, new);
        cx.read(|cx| assert_eq!(input.read(cx).content().as_ref(), ""));

        cx.simulate_keystrokes(&undo);
        cx.run_until_parked();
        assert_eq!(texts(cx), ["a1"], "undo the Enter that made the block");
        let input = editing_input(cx, &ov, a);
        cx.read(|cx| assert_eq!(input.read(cx).content().as_ref(), "a1"));

        cx.simulate_keystrokes(&undo);
        cx.run_until_parked();
        assert_eq!(texts(cx), ["a"]);
        let input = editing_input(cx, &ov, a);
        cx.read(|cx| assert_eq!(input.read(cx).content().as_ref(), "a"));
    }

    /// Enter with the caret in front of the text opens an empty block above
    /// and moves editing into it; the block (with its children) moves down.
    #[gpui::test]
    fn enter_at_start_of_text_inserts_a_block_above(cx: &mut TestAppContext) {
        let (page, ov, cx) = mount(cx, "- a\n- b\n  - c\n");
        let b = cx.read(|cx| page.read(cx).outline().roots[1].id);

        focus_block(cx, &ov, b);
        cx.simulate_keystrokes("enter home enter");
        cx.simulate_input("x");
        cx.run_until_parked();

        cx.read(|cx| {
            assert_eq!(page.read(cx).body().as_ref(), "- a\n- x\n- b\n  - c\n");
            let bv = ov.read(cx).block_view(b).expect("b mounted");
            assert!(!bv.read(cx).is_editing(), "editing moved to the new block");
        });
    }

    /// Mid-edit, Tab/Shift-Tab indent and outdent only with the caret at the
    /// very start, and editing carries on in the moved block.
    /// Enter mid-text moves everything after the caret into a new sibling
    /// below the block's children, editing it from the start; one undo
    /// rejoins them.
    #[gpui::test]
    fn enter_mid_text_splits_the_block(cx: &mut TestAppContext) {
        let (page, ov, cx) = mount(cx, "- abcd\n  - child\n- e\n");
        let a = cx.read(|cx| page.read(cx).outline().roots[0].id);
        let serialized =
            |cx: &mut VisualTestContext| cx.read(|cx| page.read(cx).outline().serialize());

        focus_block(cx, &ov, a);
        cx.simulate_keystrokes("enter home right right enter");
        cx.simulate_input("x");
        cx.run_until_parked();
        assert_eq!(serialized(cx), "- ab\n  - child\n- xcd\n- e\n");

        let undo = format!("{}-z", crate::cmd_key());
        cx.simulate_keystrokes(&format!("{undo} {undo}"));
        cx.run_until_parked();
        assert_eq!(serialized(cx), "- abcd\n  - child\n- e\n");

        // A selection is dropped, as typing over it would.
        cx.simulate_keystrokes("escape");
        focus_block(cx, &ov, a);
        cx.simulate_keystrokes("enter home right shift-right enter");
        cx.run_until_parked();
        assert_eq!(serialized(cx), "- a\n  - child\n- cd\n- e\n");
    }

    /// Mounts `body` zoomed in on its first root.
    fn mount_zoomed<'a>(
        cx: &'a mut TestAppContext,
        body: &str,
    ) -> (Entity<Page>, Entity<OutlineView>, &'a mut VisualTestContext) {
        let (page, ov, cx) = mount(cx, body);
        let a = cx.read(|cx| page.read(cx).outline().roots[0].id);
        ov.update(cx, |ov, cx| ov.set_zoom(Some(a), cx));
        cx.run_until_parked();
        (page, ov, cx)
    }

    /// Enter on a zoomed-in block opens its first child, not a sibling
    /// outside the zoom.
    #[gpui::test]
    fn enter_on_a_zoomed_in_block_nests_the_new_block(cx: &mut TestAppContext) {
        let (page, ov, cx) = mount_zoomed(cx, "- abcd\n  - child\n- e\n");
        let a = cx.read(|cx| page.read(cx).outline().roots[0].id);
        let serialized =
            |cx: &mut VisualTestContext| cx.read(|cx| page.read(cx).outline().serialize());

        focus_block(cx, &ov, a);
        cx.simulate_keystrokes("enter home right right enter");
        cx.simulate_input("x");
        cx.run_until_parked();
        assert_eq!(serialized(cx), "- ab\n  - xcd\n  - child\n- e\n");

        // In front of the text, too: there is no room above the root.
        cx.simulate_keystrokes("escape");
        focus_block(cx, &ov, a);
        cx.simulate_keystrokes("enter home enter");
        cx.simulate_input("y");
        cx.run_until_parked();
        assert_eq!(serialized(cx), "- ab\n  - y\n  - xcd\n  - child\n- e\n");
    }

    /// The same goes for a linked reference's block.
    #[gpui::test]
    fn enter_on_a_subtree_root_nests_the_new_block(cx: &mut TestAppContext) {
        let (page, ov, cx) = mount_subtree(cx, "- a\n- b\n");
        let a = cx.read(|cx| page.read(cx).outline().roots[0].id);
        focus_block(cx, &ov, a);
        cx.simulate_keystrokes("enter enter");
        cx.simulate_input("x");
        cx.run_until_parked();
        let outline = cx.read(|cx| page.read(cx).outline().clone());
        assert_eq!(outline.roots.len(), 2, "no new sibling");
        assert_eq!(outline.roots[0].children[0].text, "x");
    }

    /// Shift-tab on the zoomed-in block's child would make it the block's
    /// sibling, outside the zoom, so it does nothing; deeper blocks outdent.
    #[gpui::test]
    fn shift_tab_cant_carry_a_block_out_of_a_zoom(cx: &mut TestAppContext) {
        let (page, ov, cx) = mount_zoomed(cx, "- a\n  - a1\n    - a2\n- b\n");
        let serialized =
            |cx: &mut VisualTestContext| cx.read(|cx| page.read(cx).outline().serialize());
        let (a1, a2) = cx.read(|cx| {
            let a1 = &page.read(cx).outline().roots[0].children[0];
            (a1.id, a1.children[0].id)
        });

        focus_block(cx, &ov, a1);
        cx.simulate_keystrokes("shift-tab");
        cx.run_until_parked();
        assert_eq!(serialized(cx), "- a\n  - a1\n    - a2\n- b\n");

        focus_block(cx, &ov, a2);
        cx.simulate_keystrokes("shift-tab");
        cx.run_until_parked();
        assert_eq!(serialized(cx), "- a\n  - a1\n  - a2\n- b\n");

        // Nor as part of a block selection.
        focus_block(cx, &ov, a1);
        cx.simulate_keystrokes("shift-down shift-tab");
        cx.run_until_parked();
        assert_eq!(serialized(cx), "- a\n  - a1\n  - a2\n- b\n");
    }

    /// Zooming in on a folded block shows its children; the fold itself is
    /// left alone, so the page isn't edited by looking at it.
    #[gpui::test]
    fn zooming_in_on_a_folded_block_shows_its_children(cx: &mut TestAppContext) {
        let (page, ov, cx) = mount(cx, "- a\n  - a1\n- b\n");
        let (a, a1) = cx.read(|cx| {
            let a = &page.read(cx).outline().roots[0];
            (a.id, a.children[0].id)
        });
        page.update(cx, |page, cx| page.toggle_collapse(a, cx));
        cx.run_until_parked();
        let painted = |cx: &mut VisualTestContext, id: BlockId| {
            cx.debug_bounds(format!("block-view-{id:?}").leak())
                .is_some()
        };
        assert!(!painted(cx, a1), "folded away on the page");

        ov.update(cx, |ov, cx| ov.set_zoom(Some(a), cx));
        cx.run_until_parked();
        assert!(painted(cx, a1), "shown when zoomed in");
        assert!(cx.read(|cx| page.read(cx).outline().roots[0].collapsed));
    }

    /// Backspace at the start of a block merges it into the previous visible
    /// block and keeps editing there, caret at the join; undo splits them.
    #[gpui::test]
    fn backspace_at_start_merges_into_previous(cx: &mut TestAppContext) {
        let (page, ov, cx) = mount(cx, "- a\n  - a1\n- b\n  - b1\n");
        let (a1, b) = cx.read(|cx| {
            let roots = &page.read(cx).outline().roots;
            (roots[0].children[0].id, roots[1].id)
        });

        focus_block(cx, &ov, b);
        cx.simulate_keystrokes("enter home backspace");
        cx.simulate_input("x");
        cx.run_until_parked();

        cx.read(|cx| {
            assert_eq!(
                page.read(cx).outline().serialize(),
                "- a\n  - a1xb\n    - b1\n"
            );
        });
        let bv = cx.read(|cx| ov.read(cx).block_view(a1).expect("a1 mounted").clone());
        cx.read(|cx| assert!(bv.read(cx).is_editing(), "editing the merged block"));

        cx.simulate_keystrokes(&format!("{}-z {}-z", crate::cmd_key(), crate::cmd_key()));
        cx.run_until_parked();
        cx.read(|cx| {
            assert_eq!(
                page.read(cx).outline().serialize(),
                "- a\n  - a1\n- b\n  - b1\n"
            );
        });
    }

    /// Away from the start, Backspace deletes a character; at the start of
    /// the first block it does nothing.
    #[gpui::test]
    fn backspace_merges_only_from_the_start(cx: &mut TestAppContext) {
        let (page, ov, cx) = mount(cx, "- a\n- bc\n");
        let (a, b) = cx.read(|cx| {
            let roots = &page.read(cx).outline().roots;
            (roots[0].id, roots[1].id)
        });

        focus_block(cx, &ov, b);
        cx.simulate_keystrokes("enter backspace");
        cx.run_until_parked();
        cx.read(|cx| assert_eq!(page.read(cx).outline().serialize(), "- a\n- b\n"));

        cx.simulate_keystrokes("escape");
        focus_block(cx, &ov, a);
        cx.simulate_keystrokes("enter home backspace");
        cx.run_until_parked();
        cx.read(|cx| assert_eq!(page.read(cx).outline().serialize(), "- a\n- b\n"));
    }

    #[gpui::test]
    fn tab_at_start_of_edit_indents_and_outdents(cx: &mut TestAppContext) {
        let (page, ov, cx) = mount(cx, "- a\n- b\n");
        let b = cx.read(|cx| page.read(cx).outline().roots[1].id);

        focus_block(cx, &ov, b);
        cx.simulate_keystrokes("enter home tab");
        cx.run_until_parked();
        cx.read(|cx| assert_eq!(page.read(cx).outline().serialize(), "- a\n  - b\n"));

        cx.simulate_input("x");
        cx.simulate_keystrokes("left shift-tab");
        cx.run_until_parked();
        cx.read(|cx| assert_eq!(page.read(cx).outline().serialize(), "- a\n- xb\n"));
        let bv = cx.read(|cx| ov.read(cx).block_view(b).expect("b mounted").clone());
        cx.read(|cx| assert!(bv.read(cx).is_editing(), "still editing"));

        // Away from the start, Tab does nothing.
        cx.simulate_keystrokes("right tab");
        cx.run_until_parked();
        cx.read(|cx| assert_eq!(page.read(cx).outline().serialize(), "- a\n- xb\n"));
    }

    /// The `!editing` guard in `BLOCK_CONTEXT`: while a block's `TextInput` is
    /// focused, structural outline keys must not leak into outline ops through
    /// the wrapper's ancestor key context. Plain Up/Down are intentionally
    /// bound by `BlockView` now; their shifted variants remain unbound.
    #[gpui::test]
    fn structural_outline_keys_do_not_fire_while_editing(cx: &mut TestAppContext) {
        let (page, ov, cx) = mount(cx, "- a\n- b\n");
        let b = cx.read(|cx| page.read(cx).outline().roots[1].id);

        focus_block(cx, &ov, b);
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        cx.read(|cx| {
            let bv = ov.read(cx).block_view(b).expect("b mounted").clone();
            assert!(bv.read(cx).is_editing(), "precondition: editing");
        });

        cx.simulate_keystrokes("shift-up shift-down");
        cx.run_until_parked();

        cx.read(|cx| {
            let bv = ov.read(cx).block_view(b).expect("b mounted").clone();
            assert!(
                bv.read(cx).is_editing(),
                "vertical movement mid-edit must not move focus out of the editor",
            );
            let input = bv
                .read(cx)
                .input_entity_for_test()
                .expect("input remains mounted");
            assert_eq!(
                input.read(cx).selected_range(),
                1..1,
                "shifted vertical movement must not disturb the caret",
            );
        });

        cx.simulate_keystrokes("tab");
        cx.run_until_parked();
        cx.read(|cx| {
            let outline = page.read(cx).outline();
            assert_eq!(outline.roots.len(), 2, "tab mid-edit must not indent");
        });
    }

    /// In a wide window the rows form one centred column of
    /// `CONTENT_MAX_WIDTH`, sharing a left edge however long their text:
    /// rows that each centre on their own read as centre-justified text.
    #[gpui::test]
    fn rows_form_one_centred_column_in_a_wide_window(cx: &mut TestAppContext) {
        let (page, _ov, cx) = mount(cx, "- a\n- a much longer block of text\n- mid length\n");
        cx.simulate_resize(size(px(1920.), px(1000.)));
        cx.run_until_parked();
        let ids: Vec<BlockId> =
            cx.read(|cx| page.read(cx).outline().roots.iter().map(|b| b.id).collect());
        let blocks: Vec<_> = ids
            .iter()
            .map(|id| {
                cx.debug_bounds(format!("block-view-{id:?}").leak())
                    .expect("block painted")
            })
            .collect();
        assert!(
            blocks
                .windows(2)
                .all(|w| w[0].left() == w[1].left() && w[0].right() == w[1].right()),
            "rows differ: {blocks:?}",
        );
        // The bare test window has no `RootView` padding, so the column
        // is `content_width` wide with `content_gutter` on each side.
        let (gutter, width) =
            cx.update(|window, _| (theme::content_gutter(window), theme::content_width(window)));
        assert_eq!(width, theme::CONTENT_MAX_WIDTH);
        assert!(gutter > px(0.));
    }

    // ── Block selection by dragging ────────────────────────────────────

    fn block_center(cx: &mut VisualTestContext, id: BlockId) -> Point<Pixels> {
        cx.debug_bounds(format!("block-view-{id:?}").leak())
            .expect("block painted")
            .center()
    }

    fn drag_to(cx: &mut VisualTestContext, id: BlockId) {
        let to = block_center(cx, id);
        cx.simulate_mouse_move(to, MouseButton::Left, Modifiers::default());
        cx.run_until_parked();
    }

    fn selected(cx: &mut VisualTestContext, ov: &Entity<OutlineView>) -> Vec<BlockId> {
        cx.read(|cx| ov.read(cx).selected_ids_for_test(cx))
    }

    fn root_ids(cx: &mut VisualTestContext, page: &Entity<Page>) -> Vec<BlockId> {
        cx.read(|cx| page.read(cx).outline().roots.iter().map(|b| b.id).collect())
    }

    /// Presses on `id` — entering its editor, as a real click does — and
    /// settles, leaving the button held.
    fn press(cx: &mut VisualTestContext, id: BlockId) {
        let at = block_center(cx, id);
        cx.simulate_mouse_down(at, MouseButton::Left, Modifiers::default());
        cx.run_until_parked();
    }

    #[gpui::test]
    fn dragging_out_of_an_edited_block_selects_whole_blocks(cx: &mut TestAppContext) {
        let (page, ov, cx) = mount(cx, "- alpha\n- beta\n- gamma\n");
        let ids = root_ids(cx, &page);
        let (a, b, c) = (ids[0], ids[1], ids[2]);

        press(cx, a);
        let inside = block_center(cx, a) + point(px(10.), px(0.));
        cx.simulate_mouse_move(inside, MouseButton::Left, Modifiers::default());
        cx.run_until_parked();
        cx.read(|cx| {
            let bv = ov.read(cx).block_view(a).expect("mounted").read(cx);
            assert!(bv.is_editing(), "a drag inside the block selects text");
        });
        assert!(selected(cx, &ov).is_empty(), "no blocks while inside");

        drag_to(cx, b);
        assert_eq!(selected(cx, &ov), vec![a, b], "leaving selects both blocks");
        cx.update(|window, cx| {
            let ov = ov.read(cx);
            assert!(
                !ov.block_view(a).expect("mounted").read(cx).is_editing(),
                "the editor gives way to the block selection",
            );
            assert!(
                ov.focus_handle.is_focused(window),
                "focus parks on the outline"
            );
        });

        drag_to(cx, c);
        assert_eq!(
            selected(cx, &ov),
            vec![a, b, c],
            "whole blocks follow the pointer"
        );

        drag_to(cx, a);
        assert_eq!(
            selected(cx, &ov),
            vec![a],
            "back on the start, only it stays"
        );

        let at = block_center(cx, a);
        cx.simulate_mouse_up(at, MouseButton::Left, Modifiers::default());
        let to = block_center(cx, c);
        cx.simulate_mouse_move(to, None, Modifiers::default());
        cx.run_until_parked();
        assert_eq!(
            selected(cx, &ov),
            vec![a],
            "the selection survives the release"
        );
    }

    #[gpui::test]
    fn dragging_upward_selects_back_to_the_start(cx: &mut TestAppContext) {
        let (page, ov, cx) = mount(cx, "- alpha\n- beta\n- gamma\n");
        let ids = root_ids(cx, &page);

        press(cx, ids[2]);
        drag_to(cx, ids[0]);

        assert_eq!(
            selected(cx, &ov),
            ids,
            "outline order, whichever way the drag went"
        );
    }

    #[gpui::test]
    fn escape_or_a_click_clears_the_block_selection(cx: &mut TestAppContext) {
        let (page, ov, cx) = mount(cx, "- alpha\n- beta\n- gamma\n");
        let ids = root_ids(cx, &page);

        press(cx, ids[0]);
        drag_to(cx, ids[1]);
        let at = block_center(cx, ids[1]);
        cx.simulate_mouse_up(at, MouseButton::Left, Modifiers::default());
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        assert!(selected(cx, &ov).is_empty(), "escape clears it");

        press(cx, ids[0]);
        drag_to(cx, ids[1]);
        let at = block_center(cx, ids[1]);
        cx.simulate_mouse_up(at, MouseButton::Left, Modifiers::default());
        let at = block_center(cx, ids[2]);
        cx.simulate_click(at, Modifiers::default());
        cx.run_until_parked();
        assert!(selected(cx, &ov).is_empty(), "a click clears it");
        cx.read(|cx| {
            let bv = ov.read(cx).block_view(ids[2]).expect("mounted").read(cx);
            assert!(bv.is_editing(), "and edits the clicked block as usual");
        });
    }

    fn serialized(cx: &mut VisualTestContext, page: &Entity<Page>) -> String {
        cx.read(|cx| page.read(cx).outline().serialize())
    }

    #[gpui::test]
    fn shift_arrows_select_from_the_focused_block(cx: &mut TestAppContext) {
        let (page, ov, cx) = mount(cx, "- a\n- b\n- c\n");
        let ids = root_ids(cx, &page);
        let (a, b, c) = (ids[0], ids[1], ids[2]);

        focus_block(cx, &ov, b);
        cx.simulate_keystrokes("shift-down");
        cx.run_until_parked();
        assert_eq!(selected(cx, &ov), vec![b, c], "it and the next block");
        cx.update(|window, cx| {
            assert!(
                ov.read(cx).focus_handle.is_focused(window),
                "focus parks on the outline"
            );
        });

        cx.simulate_keystrokes("shift-down");
        cx.run_until_parked();
        assert_eq!(selected(cx, &ov), vec![b, c], "clamped at the last block");

        cx.simulate_keystrokes("shift-up shift-up");
        cx.run_until_parked();
        assert_eq!(
            selected(cx, &ov),
            vec![a, b],
            "the head crosses back over the start"
        );

        cx.simulate_keystrokes("shift-up");
        cx.run_until_parked();
        assert_eq!(selected(cx, &ov), vec![a, b], "clamped at the first block");
    }

    #[gpui::test]
    fn shift_arrows_adjust_a_dragged_selection(cx: &mut TestAppContext) {
        let (page, ov, cx) = mount(cx, "- a\n- b\n- c\n");
        let ids = root_ids(cx, &page);

        press(cx, ids[0]);
        drag_to(cx, ids[1]);
        let at = block_center(cx, ids[1]);
        cx.simulate_mouse_up(at, MouseButton::Left, Modifiers::default());
        cx.simulate_keystrokes("shift-down");
        cx.run_until_parked();

        assert_eq!(selected(cx, &ov), ids);
    }

    /// Operations take a selected block's subtree along, so the highlight
    /// covers it and Shift-Down steps past it.
    #[gpui::test]
    fn a_selected_block_brings_its_children(cx: &mut TestAppContext) {
        let (page, ov, cx) = mount(cx, "- a\n  - a1\n- b\n- c\n");
        let (a, a1, b) = cx.read(|cx| {
            let outline = page.read(cx).outline();
            (
                outline.roots[0].id,
                outline.roots[0].children[0].id,
                outline.roots[1].id,
            )
        });

        focus_block(cx, &ov, a);
        cx.simulate_keystrokes("shift-down");
        cx.run_until_parked();
        assert_eq!(selected(cx, &ov), vec![a, a1, b]);

        cx.simulate_keystrokes(&format!("{}-c", crate::cmd_key()));
        cx.run_until_parked();
        assert_eq!(clipboard(cx).as_deref(), Some("- a\n  - a1\n- b\n"));
        assert_eq!(
            serialized(cx, &page),
            "- a\n  - a1\n- b\n- c\n",
            "copy leaves the page"
        );
        assert_eq!(selected(cx, &ov), vec![a, a1, b], "and the selection");
    }

    /// A child selected without its parent is copied as a block of its own.
    #[gpui::test]
    fn copy_reroots_a_selection_that_starts_inside_a_parent(cx: &mut TestAppContext) {
        let (page, ov, cx) = mount(cx, "- a\n  - a1\n- b\n");
        let a1 = cx.read(|cx| page.read(cx).outline().roots[0].children[0].id);

        focus_block(cx, &ov, a1);
        cx.simulate_keystrokes(&format!("shift-down {}-c", crate::cmd_key()));
        cx.run_until_parked();

        assert_eq!(clipboard(cx).as_deref(), Some("- a1\n- b\n"));
    }

    #[gpui::test]
    fn cut_removes_the_selection_in_one_undo_step(cx: &mut TestAppContext) {
        let (page, ov, cx) = mount(cx, "- a\n- b\n- c\n");
        let ids = root_ids(cx, &page);
        let cmd = crate::cmd_key();

        focus_block(cx, &ov, ids[0]);
        cx.simulate_keystrokes(&format!("shift-down {cmd}-x"));
        cx.run_until_parked();

        assert_eq!(clipboard(cx).as_deref(), Some("- a\n- b\n"));
        assert_eq!(serialized(cx, &page), "- c\n");
        assert_eq!(
            focused_id(cx, &ov),
            Some(ids[2]),
            "focus lands after the cut"
        );
        assert_eq!(
            selected(cx, &ov),
            Vec::<BlockId>::new(),
            "the selection is gone"
        );

        cx.simulate_keystrokes(&format!("{cmd}-z"));
        cx.run_until_parked();
        assert_eq!(
            serialized(cx, &page),
            "- a\n- b\n- c\n",
            "one undo restores both"
        );
    }

    #[gpui::test]
    fn copied_selection_pastes_after_the_selection(cx: &mut TestAppContext) {
        let body = "- a\n  - a1\n- b\n- c\n";
        let (page, ov, cx) = mount(cx, body);
        let a = cx.read(|cx| page.read(cx).outline().roots[0].id);
        let cmd = crate::cmd_key();

        focus_block(cx, &ov, a);
        cx.simulate_keystrokes(&format!("shift-down {cmd}-c {cmd}-v"));
        cx.run_until_parked();

        assert_eq!(
            serialized(cx, &page),
            "- a\n  - a1\n- b\n- a\n  - a1\n- b\n- c\n"
        );
        let new_b = cx.read(|cx| page.read(cx).outline().roots[3].id);
        assert_eq!(focused_id(cx, &ov), Some(new_b), "the last pasted block");
        assert!(selected(cx, &ov).is_empty(), "the selection is gone");

        cx.simulate_keystrokes(&format!("{cmd}-z"));
        cx.run_until_parked();
        assert_eq!(serialized(cx, &page), body, "one undo removes the paste");
    }

    #[gpui::test]
    fn cut_takes_the_focused_block_and_its_children(cx: &mut TestAppContext) {
        let body = "- a\n  - a1\n- b\n";
        let (page, ov, cx) = mount(cx, body);
        let (a, b) = cx.read(|cx| {
            let outline = page.read(cx).outline();
            (outline.roots[0].id, outline.roots[1].id)
        });
        let cmd = crate::cmd_key();

        focus_block(cx, &ov, a);
        cx.simulate_keystrokes(&format!("{cmd}-x"));
        cx.run_until_parked();

        assert_eq!(clipboard(cx).as_deref(), Some("- a\n  - a1\n"));
        assert_eq!(serialized(cx, &page), "- b\n");
        assert_eq!(focused_id(cx, &ov), Some(b), "the next block takes focus");

        cx.simulate_keystrokes(&format!("{cmd}-z"));
        cx.run_until_parked();
        assert_eq!(serialized(cx, &page), body, "undo restores it");
    }

    #[gpui::test]
    fn copy_takes_the_focused_block_and_its_children(cx: &mut TestAppContext) {
        let body = "- a\n  - a1\n- b\n";
        let (page, ov, cx) = mount(cx, body);
        let a = cx.read(|cx| page.read(cx).outline().roots[0].id);

        focus_block(cx, &ov, a);
        cx.simulate_keystrokes(&format!("{}-c", crate::cmd_key()));
        cx.run_until_parked();

        assert_eq!(clipboard(cx).as_deref(), Some("- a\n  - a1\n"));
        assert_eq!(serialized(cx, &page), body, "copy leaves the page");
    }

    #[gpui::test]
    fn a_single_block_pastes_after_the_focused_block(cx: &mut TestAppContext) {
        let (page, ov, cx) = mount(cx, "- a\n- b\n");
        let a = cx.read(|cx| page.read(cx).outline().roots[0].id);
        cx.update(|_, cx| cx.write_to_clipboard(ClipboardItem::new_string("- x\n".into())));

        focus_block(cx, &ov, a);
        cx.simulate_keystrokes(&format!("{}-v", crate::cmd_key()));
        cx.run_until_parked();

        assert_eq!(serialized(cx, &page), "- a\n- x\n- b\n");
        let x = cx.read(|cx| page.read(cx).outline().roots[1].id);
        assert_eq!(focused_id(cx, &ov), Some(x));
    }

    #[gpui::test]
    fn backspace_deletes_the_selected_blocks(cx: &mut TestAppContext) {
        let (page, ov, cx) = mount(cx, "- a\n- b\n  - b1\n- c\n");
        let ids = root_ids(cx, &page);

        focus_block(cx, &ov, ids[1]);
        cx.simulate_keystrokes("shift-down backspace");
        cx.run_until_parked();

        assert_eq!(
            serialized(cx, &page),
            "- a\n",
            "b, its child and c are gone"
        );
        assert_eq!(
            focused_id(cx, &ov),
            Some(ids[0]),
            "focus moves to the block above"
        );
    }

    #[gpui::test]
    fn tab_indents_and_outdents_the_selected_blocks(cx: &mut TestAppContext) {
        let (page, ov, cx) = mount(cx, "- a\n- b\n  - b1\n- c\n");
        let ids = root_ids(cx, &page);
        let cmd = crate::cmd_key();

        focus_block(cx, &ov, ids[1]);
        cx.simulate_keystrokes("shift-down tab");
        cx.run_until_parked();
        assert_eq!(
            serialized(cx, &page),
            "- a\n  - b\n    - b1\n  - c\n",
            "b and c move under a, b1 along with b"
        );
        assert_eq!(selected(cx, &ov).len(), 3, "the selection stays");

        cx.simulate_keystrokes("shift-tab");
        cx.run_until_parked();
        assert_eq!(serialized(cx, &page), "- a\n- b\n  - b1\n- c\n");

        cx.simulate_keystrokes("shift-tab");
        cx.run_until_parked();
        assert_eq!(
            serialized(cx, &page),
            "- a\n- b\n  - b1\n- c\n",
            "roots can't outdent"
        );

        cx.simulate_keystrokes(&format!("tab {cmd}-z"));
        cx.run_until_parked();
        assert_eq!(
            serialized(cx, &page),
            "- a\n- b\n  - b1\n- c\n",
            "one undo reverses the whole indent"
        );
    }

    #[test]
    fn flatten_respects_collapsed() {
        let mut a = Block::new("a");
        let mut b = Block::new("b");
        let c = Block::new("c");
        b.children.push(c);
        a.children.push(b);

        let ids: Vec<BlockId> = flatten_visible(std::slice::from_ref(&a))
            .into_iter()
            .map(|(_, id)| id)
            .collect();
        assert_eq!(ids.len(), 3);

        // Collapse the middle block; its child should disappear.
        a.children[0].collapsed = true;
        let ids: Vec<BlockId> = flatten_visible(std::slice::from_ref(&a))
            .into_iter()
            .map(|(_, id)| id)
            .collect();
        assert_eq!(ids.len(), 2);
    }
}
