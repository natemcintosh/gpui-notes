//! Render a single block's markdown text as inline GPUI elements.
//!
//! v1 coverage: bold, italic, inline code, links (http/https open via
//! `cx.open_url`), headings, fenced code blocks (highlighted by `syntax`),
//! blockquotes. List events from the markdown parser are ignored — outline
//! composition owns bullet nesting.
//!
//! Extensions (see `InlineExtension`) are the single hook for downstream
//! tokens like `[[PageName]]` (#8) and `((block-id))` (#10). They
//! match byte ranges inside plain-text runs and describe how those ranges look
//! and what they dispatch when clicked.
//!
//! A paragraph renders as *one* shaped text element, not a flex row of spans
//! per style change. Spans were flex items, and a flex item that has been
//! measured narrow keeps that width via gpui's text measure cache, so any
//! block that had to wrap collapsed into a one-character-wide column.

use std::ops::Range;
use std::path::PathBuf;
use std::rc::Rc;

use gpui::{
    canvas, div, img, prelude::FluentBuilder, px, Action, AnyElement, App, ElementId, FontStyle,
    FontWeight, ImgResourceLoader, InteractiveElement, IntoElement, MouseButton, ParentElement,
    Pixels, Point, Resource, Rgba, SharedString, StatefulInteractiveElement, StrikethroughStyle,
    Styled, StyledText, TextLayout, TextRun, TextStyle, UnderlineStyle, Window,
};
use pulldown_cmark::{CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd};

use crate::goto_word::{self, JumpSource};
use crate::registry::PageRegistry;
use crate::{assets, calc, syntax};

/// Compatibility re-export for existing block-render callers. New code should
/// import [`crate::theme`] directly.
pub use crate::theme;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Style {
    pub bold: bool,
    pub italic: bool,
    pub strikethrough: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InlineNode {
    Text {
        text: String,
        style: Style,
    },
    Code(String),
    Link {
        url: SharedString,
        children: Vec<InlineNode>,
    },
    Extension(ExtensionNode),
    /// `![alt](url)` naming a local file `img` can display
    /// (`assets::is_image_link`); other image links stay their alt text.
    Image {
        url: SharedString,
        alt: String,
    },
    SoftBreak,
    HardBreak,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExtensionNode {
    pub kind: SharedString,
    pub source: SharedString,
    /// Index into the `extensions` slice passed to `lower`/`render_block`.
    pub extension_idx: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BlockNode {
    Paragraph(Vec<InlineNode>),
    Heading {
        level: u8,
        children: Vec<InlineNode>,
    },
    CodeBlock {
        lang: Option<SharedString>,
        text: String,
    },
    Quote(Vec<BlockNode>),
}

/// A match produced by an `InlineExtension` on a single text run.
#[derive(Clone, Debug)]
pub struct ExtensionMatch {
    pub range: Range<usize>,
    pub kind: SharedString,
}

/// What an extension contributes to the shaped paragraph: the text to display
/// (which need not be the source — `[[Page]]` shows `Page`), how to style it,
/// and what a click on it should dispatch.
///
/// This is deliberately not an element: a paragraph is rendered as one text
/// element, so an extension styles a *range* of it rather than nesting a view
/// inside it.
pub struct InlineRun {
    pub text: SharedString,
    pub color: Option<Rgba>,
    pub background: Option<Rgba>,
    pub italic: bool,
    /// Drawn dim on either side of `text` (`[[`/`]]` around a page link),
    /// and clickable along with it.
    pub delimiters: Option<(&'static str, &'static str)>,
    pub action: Option<Box<dyn Action>>,
}

impl InlineRun {
    /// Unstyled, inert text — the base every extension refines.
    #[must_use]
    pub fn new(text: impl Into<SharedString>) -> Self {
        Self {
            text: text.into(),
            color: None,
            background: None,
            italic: false,
            delimiters: None,
            action: None,
        }
    }
}

/// Hook for downstream token matchers (#8 links, #10 block refs).
pub trait InlineExtension {
    /// Return non-overlapping byte ranges within `text`. Overlaps across
    /// extensions are resolved by the lowerer — earlier extensions win.
    fn extract(&self, text: &str) -> Vec<ExtensionMatch>;

    /// Describe how a matched span should appear in the shaped paragraph.
    fn run(&self, node: &ExtensionNode, cx: &mut App) -> InlineRun;
}

#[must_use]
#[allow(clippy::too_many_lines)] // Event dispatch is a flat state machine; splitting hurts readability.
pub fn lower(text: &str, extensions: &[&dyn InlineExtension]) -> Vec<BlockNode> {
    let options = Options::ENABLE_STRIKETHROUGH;
    let parser = Parser::new_ext(text, options);

    let mut blocks: Vec<BlockNode> = Vec::new();
    // Stack of block containers being built. Root holds finished blocks.
    let mut quote_stack: Vec<Vec<BlockNode>> = Vec::new();
    // Inline scratch buffer for the currently-open inline container (paragraph,
    // heading, or link children).
    let mut inline_stack: Vec<Vec<InlineNode>> = Vec::new();
    // Parallel stack describing what each inline buffer is for.
    let mut inline_ctx: Vec<InlineCtx> = Vec::new();
    let mut style_stack: Vec<Style> = vec![Style::default()];
    // pulldown-cmark may split bracket-heavy plain text into adjacent `Text`
    // events (for example, `[[Page]]` arrives as five events). Extensions
    // operate on logical text runs, so coalesce those events until a real
    // markdown boundary is encountered.
    let mut pending_text: Option<(String, Style)> = None;

    let mut code_block: Option<(Option<SharedString>, String)> = None;

    for event in parser {
        if !matches!(&event, Event::Text(_)) {
            flush_pending_text(&mut pending_text, &mut inline_stack, extensions);
        }
        match event {
            Event::Start(tag) => match tag {
                Tag::Paragraph => {
                    inline_stack.push(Vec::new());
                    inline_ctx.push(InlineCtx::Paragraph);
                }
                Tag::Heading { level, .. } => {
                    inline_stack.push(Vec::new());
                    inline_ctx.push(InlineCtx::Heading(heading_level(level)));
                }
                Tag::BlockQuote(_) => {
                    quote_stack.push(Vec::new());
                }
                Tag::CodeBlock(kind) => {
                    let lang = match kind {
                        CodeBlockKind::Fenced(s) if !s.is_empty() => {
                            Some(SharedString::from(s.into_string()))
                        }
                        _ => None,
                    };
                    code_block = Some((lang, String::new()));
                }
                Tag::Emphasis => push_style(&mut style_stack, |s| s.italic = true),
                Tag::Strong => push_style(&mut style_stack, |s| s.bold = true),
                Tag::Strikethrough => push_style(&mut style_stack, |s| s.strikethrough = true),
                Tag::Link { dest_url, .. } => {
                    inline_stack.push(Vec::new());
                    inline_ctx.push(InlineCtx::Link(SharedString::from(dest_url.into_string())));
                }
                Tag::Image { dest_url, .. } if assets::is_image_link(&dest_url) => {
                    inline_stack.push(Vec::new());
                    inline_ctx.push(InlineCtx::Image(SharedString::from(dest_url.into_string())));
                }
                // Lists and items: outline owns bullet structure; ignore.
                // Other unsupported tags fall through to be rendered as their text children.
                _ => {}
            },
            Event::End(end) => match end {
                TagEnd::Paragraph => {
                    let children = inline_stack.pop().unwrap_or_default();
                    inline_ctx.pop();
                    push_block(
                        &mut blocks,
                        &mut quote_stack,
                        BlockNode::Paragraph(children),
                    );
                }
                TagEnd::Heading(_) => {
                    let children = inline_stack.pop().unwrap_or_default();
                    let level = match inline_ctx.pop() {
                        Some(InlineCtx::Heading(l)) => l,
                        _ => 1,
                    };
                    push_block(
                        &mut blocks,
                        &mut quote_stack,
                        BlockNode::Heading { level, children },
                    );
                }
                TagEnd::BlockQuote(_) => {
                    let children = quote_stack.pop().unwrap_or_default();
                    push_block(&mut blocks, &mut quote_stack, BlockNode::Quote(children));
                }
                TagEnd::CodeBlock => {
                    if let Some((lang, text)) = code_block.take() {
                        push_block(
                            &mut blocks,
                            &mut quote_stack,
                            BlockNode::CodeBlock { lang, text },
                        );
                    }
                }
                TagEnd::Emphasis | TagEnd::Strong | TagEnd::Strikethrough => {
                    style_stack.pop();
                    if style_stack.is_empty() {
                        style_stack.push(Style::default());
                    }
                }
                TagEnd::Link => {
                    let children = inline_stack.pop().unwrap_or_default();
                    let url = match inline_ctx.pop() {
                        Some(InlineCtx::Link(u)) => u,
                        _ => SharedString::default(),
                    };
                    push_inline(&mut inline_stack, InlineNode::Link { url, children });
                }
                // Only an image `Tag::Image` accepted pushed a context; the
                // others' alt text has already gone into the enclosing run.
                TagEnd::Image if matches!(inline_ctx.last(), Some(InlineCtx::Image(_))) => {
                    let children = inline_stack.pop().unwrap_or_default();
                    let Some(InlineCtx::Image(url)) = inline_ctx.pop() else {
                        unreachable!("checked by the guard");
                    };
                    let alt = plain_text(&children);
                    push_inline(&mut inline_stack, InlineNode::Image { url, alt });
                }
                _ => {}
            },
            Event::Text(s) => {
                if let Some((_, buf)) = code_block.as_mut() {
                    buf.push_str(&s);
                    continue;
                }
                let style = style_stack.last().copied().unwrap_or_default();
                let text: String = s.into_string();
                match pending_text.as_mut() {
                    Some((pending, pending_style)) if *pending_style == style => {
                        pending.push_str(&text);
                    }
                    Some(_) => {
                        flush_pending_text(&mut pending_text, &mut inline_stack, extensions);
                        pending_text = Some((text, style));
                    }
                    None => pending_text = Some((text, style)),
                }
            }
            Event::Code(s) => {
                push_inline(&mut inline_stack, InlineNode::Code(s.into_string()));
            }
            Event::SoftBreak => push_inline(&mut inline_stack, InlineNode::SoftBreak),
            Event::HardBreak => push_inline(&mut inline_stack, InlineNode::HardBreak),
            Event::Html(s) | Event::InlineHtml(s) => {
                let style = style_stack.last().copied().unwrap_or_default();
                push_inline(
                    &mut inline_stack,
                    InlineNode::Text {
                        text: s.into_string(),
                        style,
                    },
                );
            }
            _ => {}
        }
    }
    flush_pending_text(&mut pending_text, &mut inline_stack, extensions);

    blocks
}

enum InlineCtx {
    Paragraph,
    Heading(u8),
    Link(SharedString),
    Image(SharedString),
}

/// The text of `nodes` with all styling dropped, for an image's alt text.
fn plain_text(nodes: &[InlineNode]) -> String {
    let mut out = String::new();
    for node in nodes {
        match node {
            InlineNode::Text { text, .. } | InlineNode::Code(text) => out.push_str(text),
            InlineNode::Link { children, .. } => out.push_str(&plain_text(children)),
            InlineNode::Extension(node) => out.push_str(&node.source),
            InlineNode::Image { alt, .. } => out.push_str(alt),
            InlineNode::SoftBreak | InlineNode::HardBreak => out.push(' '),
        }
    }
    out
}

fn heading_level(level: HeadingLevel) -> u8 {
    match level {
        HeadingLevel::H1 => 1,
        HeadingLevel::H2 => 2,
        HeadingLevel::H3 => 3,
        HeadingLevel::H4 => 4,
        HeadingLevel::H5 => 5,
        HeadingLevel::H6 => 6,
    }
}

fn push_style(stack: &mut Vec<Style>, mutate: impl FnOnce(&mut Style)) {
    let mut next = stack.last().copied().unwrap_or_default();
    mutate(&mut next);
    stack.push(next);
}

fn push_inline(stack: &mut [Vec<InlineNode>], node: InlineNode) {
    if let Some(top) = stack.last_mut() {
        top.push(node);
    }
    // Top-level text outside any paragraph (rare with pulldown-cmark) is dropped.
}

fn flush_pending_text(
    pending: &mut Option<(String, Style)>,
    inline_stack: &mut [Vec<InlineNode>],
    extensions: &[&dyn InlineExtension],
) {
    let Some((text, style)) = pending.take() else {
        return;
    };
    for node in apply_extensions(&text, style, extensions) {
        push_inline(inline_stack, node);
    }
}

fn push_block(roots: &mut Vec<BlockNode>, quote_stack: &mut [Vec<BlockNode>], block: BlockNode) {
    if let Some(top) = quote_stack.last_mut() {
        top.push(block);
    } else {
        roots.push(block);
    }
}

fn apply_extensions(
    text: &str,
    style: Style,
    extensions: &[&dyn InlineExtension],
) -> Vec<InlineNode> {
    // Collect all matches across extensions, resolving overlap by keeping the
    // earliest-starting (then earliest-registered) match.
    let mut matches: Vec<(Range<usize>, usize, SharedString)> = Vec::new();
    for (idx, ext) in extensions.iter().enumerate() {
        for m in ext.extract(text) {
            matches.push((m.range, idx, m.kind));
        }
    }
    matches.sort_by_key(|(r, idx, _)| (r.start, *idx));

    let mut resolved: Vec<(Range<usize>, usize, SharedString)> = Vec::with_capacity(matches.len());
    let mut cursor = 0usize;
    for (range, idx, kind) in matches {
        if range.start < cursor || range.end > text.len() || range.start >= range.end {
            continue;
        }
        cursor = range.end;
        resolved.push((range, idx, kind));
    }

    let mut out: Vec<InlineNode> = Vec::new();
    let mut cursor = 0usize;
    for (range, idx, kind) in resolved {
        if range.start > cursor {
            out.push(InlineNode::Text {
                text: text[cursor..range.start].to_string(),
                style,
            });
        }
        out.push(InlineNode::Extension(ExtensionNode {
            kind,
            source: SharedString::from(text[range.clone()].to_string()),
            extension_idx: idx,
        }));
        cursor = range.end;
    }
    if cursor < text.len() {
        out.push(InlineNode::Text {
            text: text[cursor..].to_string(),
            style,
        });
    }
    out
}

/// Draws the nodes `lower` returned for a block, given the same `extensions`.
/// With `jump`, each paragraph also records its words for `goto_word`.
pub fn render_block(
    blocks: Vec<BlockNode>,
    extensions: &[&dyn InlineExtension],
    jump: Option<JumpSource>,
    window: &mut Window,
    cx: &mut App,
) -> AnyElement {
    let mut ctx = RenderCtx {
        paragraph_counter: 0,
        extensions,
        jump,
        notes_root: cx
            .try_global::<PageRegistry>()
            .map(|registry| registry.root().to_path_buf()),
    };
    let mut root = div().flex().flex_col().gap_1().text_color(theme::fg());
    for block in blocks {
        root = root.child(render_block_node(
            block,
            &mut ctx,
            RunStyle::default(),
            window,
            cx,
        ));
    }
    root.into_any_element()
}

struct RenderCtx<'a> {
    /// Distinguishes the paragraphs of one block so each gets a stable
    /// element id for its click handling.
    paragraph_counter: usize,
    extensions: &'a [&'a dyn InlineExtension],
    jump: Option<JumpSource>,
    /// Where image links resolve; without a graph they show their alt text.
    notes_root: Option<PathBuf>,
}

fn render_block_node(
    block: BlockNode,
    ctx: &mut RenderCtx<'_>,
    style: RunStyle,
    window: &mut Window,
    cx: &mut App,
) -> AnyElement {
    match block {
        BlockNode::Paragraph(children) => render_paragraph(children, ctx, style, window, cx),
        BlockNode::Heading { level, children } => {
            let size = heading_size(level);
            // The font size has to come from the ambient text style — a
            // `TextRun` carries a family, weight and slant, but no size — so
            // the wrapper stays. Weight rides along in the runs instead.
            let heading = RunStyle {
                bold: true,
                ..style
            };
            let wrap = div().text_size(px(size));
            // h1 and h2 get a rule beneath them, as in most markdown renderers.
            let wrap = if level <= 2 {
                wrap.pb_1().border_b_1().border_color(theme::heading_rule())
            } else {
                wrap
            };
            wrap.child(render_paragraph(children, ctx, heading, window, cx))
                .into_any_element()
        }
        // A ```calc fence is arithmetic, not source: evaluate it and show the
        // results beside each line. Everything else renders as plain code.
        BlockNode::CodeBlock { ref lang, ref text }
            if lang.as_ref().is_some_and(|l| l == "calc") =>
        {
            calc::render(text, window, cx)
        }
        BlockNode::CodeBlock { lang, text } => div()
            .bg(theme::code_bg())
            .p_2()
            .rounded_sm()
            .child(render_code(
                lang.as_ref().map(SharedString::as_ref),
                text,
                window,
                cx,
            ))
            .into_any_element(),
        BlockNode::Quote(children) => {
            let mut wrap = div()
                .border_l_2()
                .border_color(theme::fg_muted())
                .pl_2()
                .flex()
                .flex_col()
                .gap_1();
            // Muted has to ride in the runs: a text style set on this wrapper
            // is pushed after the runs below have already been built.
            let quoted = RunStyle {
                color: Some(theme::fg_muted()),
                ..style
            };
            for child in children {
                wrap = wrap.child(render_block_node(child, ctx, quoted, window, cx));
            }
            wrap.into_any_element()
        }
    }
}

/// A fenced block's text, coloured by `syntax` when its language is known.
/// Like a paragraph, the colour and font ride in the runs.
fn render_code(lang: Option<&str>, text: String, window: &mut Window, cx: &mut App) -> StyledText {
    let mut base = window.text_style();
    base.color = theme::fg().into();
    base.font_family = theme::mono_font_family(cx);
    let runs: Vec<TextRun> = match lang.and_then(|lang| syntax::highlight(lang, &text)) {
        Some(spans) => spans
            .iter()
            .map(|(range, class)| {
                let mut run = base.to_run(range.len());
                run.color = class.color().into();
                if *class == syntax::Class::Comment {
                    run.font.style = FontStyle::Italic;
                }
                run
            })
            .collect(),
        None => vec![base.to_run(text.len())],
    };

    #[cfg(test)]
    record_runs(&runs);

    StyledText::new(SharedString::from(text)).with_runs(runs)
}

// Every `TextRun` built by `render_block` since the last drain. Lets the
// colour test assert against exactly what the real render path produced,
// rather than against a reimplementation of it.
#[cfg(test)]
thread_local! {
    static RECORDED_RUNS: std::cell::RefCell<Vec<TextRun>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

#[cfg(test)]
fn record_runs(runs: &[TextRun]) {
    RECORDED_RUNS.with(|recorded| recorded.borrow_mut().extend_from_slice(runs));
}

#[cfg(test)]
pub(crate) fn take_recorded_runs() -> Vec<TextRun> {
    RECORDED_RUNS.with(|recorded| recorded.borrow_mut().drain(..).collect())
}

fn heading_size(level: u8) -> f32 {
    match level {
        1 => 30.0,
        2 => 24.0,
        3 => 19.0,
        _ => 16.0,
    }
}

/// Styling that an inline node inherits from its ancestors as the paragraph is
/// flattened. Everything here maps onto a `TextRun` field.
///
/// Colour is carried here rather than left to an ancestor's `text_color`,
/// because runs are built during `render` — before any wrapper div has pushed
/// its text style — so an inherited colour would silently be gpui's default
/// (black on this theme's background).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
#[allow(clippy::struct_excessive_bools)] // Independent flags, each one `TextRun` attribute.
struct RunStyle {
    bold: bool,
    italic: bool,
    strikethrough: bool,
    /// Inside a markdown link: accent-coloured and underlined.
    link: bool,
    /// Overrides the theme foreground (blockquotes, page-link brackets).
    color: Option<Rgba>,
}

/// What a click on a text range should do.
enum ClickTarget {
    Url(SharedString),
    Action(Box<dyn Action>),
}

/// A paragraph flattened into the three things a shaped text element needs:
/// one string, one `TextRun` per style change, and the byte ranges that
/// respond to a click.
///
/// The whole paragraph is a *single* text element on purpose. Rendering each
/// span as its own div made every span a shrinkable flex item, and once a span
/// had been measured narrow, gpui's measure cache kept re-confirming that
/// width — long blocks collapsed into a one-character-wide column.
struct Paragraph {
    text: String,
    runs: Vec<TextRun>,
    targets: Vec<(Range<usize>, ClickTarget)>,
    base: TextStyle,
}

impl Paragraph {
    fn new(base: TextStyle) -> Self {
        Self {
            text: String::new(),
            runs: Vec::new(),
            targets: Vec::new(),
            base,
        }
    }

    /// Appends `text` as one run, returning the byte range it occupies.
    fn push(
        &mut self,
        text: &str,
        style: RunStyle,
        tweak: impl FnOnce(&mut TextRun),
    ) -> Range<usize> {
        let start = self.text.len();
        if text.is_empty() {
            return start..start;
        }
        self.text.push_str(text);
        let mut run = self.base.to_run(text.len());
        if style.bold {
            run.font.weight = FontWeight::BOLD;
        }
        if style.italic {
            run.font.style = FontStyle::Italic;
        }
        if let Some(color) = style.color {
            run.color = color.into();
        }
        if style.link {
            run.color = theme::accent().into();
            run.underline = Some(UnderlineStyle {
                thickness: px(1.0),
                color: Some(theme::accent().into()),
                wavy: false,
            });
        }
        // After the colour overrides, so the line matches the text it strikes.
        if style.strikethrough {
            run.strikethrough = Some(StrikethroughStyle {
                thickness: px(1.0),
                color: Some(run.color),
            });
        }
        tweak(&mut run);
        self.runs.push(run);
        start..self.text.len()
    }

    fn push_node(&mut self, node: InlineNode, ctx: &RenderCtx<'_>, style: RunStyle, cx: &mut App) {
        match node {
            InlineNode::Text { text, style: s } => {
                let style = RunStyle {
                    bold: style.bold || s.bold,
                    italic: style.italic || s.italic,
                    strikethrough: style.strikethrough || s.strikethrough,
                    ..style
                };
                self.push(&text, style, |_| {});
            }
            InlineNode::Code(text) => {
                self.push(&text, style, |run| {
                    run.font.family = theme::mono_font_family(cx);
                    run.background_color = Some(theme::bg_subtle().into());
                });
            }
            InlineNode::Link { url, children } => {
                let start = self.text.len();
                let style = RunStyle {
                    link: true,
                    ..style
                };
                for child in children {
                    self.push_node(child, ctx, style, cx);
                }
                let range = start..self.text.len();
                if !range.is_empty() {
                    self.targets.push((range, ClickTarget::Url(url)));
                }
            }
            InlineNode::Extension(node) => match ctx.extensions.get(node.extension_idx) {
                Some(ext) => {
                    let run = ext.run(&node, cx);
                    let style = RunStyle {
                        italic: style.italic || run.italic,
                        color: run.color.or(style.color),
                        ..style
                    };
                    let start = self.text.len();
                    let delimiter_style = RunStyle {
                        color: Some(theme::link_bracket()),
                        ..style
                    };
                    if let Some((open, _)) = run.delimiters {
                        self.push(open, delimiter_style, |_| {});
                    }
                    self.push(&run.text, style, |text_run| {
                        text_run.background_color = run.background.map(Into::into);
                    });
                    if let Some((_, close)) = run.delimiters {
                        self.push(close, delimiter_style, |_| {});
                    }
                    let range = start..self.text.len();
                    if let Some(action) = run.action {
                        if !range.is_empty() {
                            self.targets.push((range, ClickTarget::Action(action)));
                        }
                    }
                }
                None => {
                    self.push(&node.source, style, |_| {});
                }
            },
            // Only an image nested in a link lands here; `render_paragraph`
            // pulls the rest out onto rows of their own.
            InlineNode::Image { alt, .. } => {
                self.push(&alt, style, |_| {});
            }
            InlineNode::SoftBreak => {
                self.push(" ", style, |_| {});
            }
            InlineNode::HardBreak => {
                self.push("\n", style, |_| {});
            }
        }
    }
}

/// The byte index under `position`, if it falls inside a clickable range.
fn target_at(
    layout: &TextLayout,
    targets: &[(Range<usize>, ClickTarget)],
    position: Point<Pixels>,
) -> Option<usize> {
    let ix = layout.index_for_position(position).ok()?;
    targets.iter().position(|(range, _)| range.contains(&ix))
}

/// A paragraph's text, with each image it holds on a row of its own: an
/// image can't sit inside shaped text, so it splits the text around it.
fn render_paragraph(
    nodes: Vec<InlineNode>,
    ctx: &mut RenderCtx<'_>,
    style: RunStyle,
    window: &mut Window,
    cx: &mut App,
) -> AnyElement {
    if !nodes
        .iter()
        .any(|node| matches!(node, InlineNode::Image { .. }))
    {
        return render_text(nodes, ctx, style, window, cx);
    }
    let mut column = div().flex().flex_col().gap_1().w_full();
    let mut text = Vec::new();
    for node in nodes {
        if let InlineNode::Image { url, alt } = node {
            let before = std::mem::take(&mut text);
            if has_content(&before) {
                column = column.child(render_text(before, ctx, style, window, cx));
            }
            column = column.child(render_image(&url, alt, ctx, style, window, cx));
        } else {
            text.push(node);
        }
    }
    if has_content(&text) {
        column = column.child(render_text(text, ctx, style, window, cx));
    }
    column.into_any_element()
}

/// Whether text left between images shows anything; the line break or
/// space beside an image would otherwise become an empty row.
fn has_content(nodes: &[InlineNode]) -> bool {
    nodes.iter().any(|node| match node {
        InlineNode::Text { text, .. } => !text.trim().is_empty(),
        InlineNode::SoftBreak | InlineNode::HardBreak => false,
        _ => true,
    })
}

/// An image as wide as the block, never wider than the file itself, keeping
/// its proportions. A missing or unreadable file shows its alt text.
fn render_image(
    url: &str,
    alt: String,
    ctx: &mut RenderCtx<'_>,
    style: RunStyle,
    window: &mut Window,
    cx: &mut App,
) -> AnyElement {
    let Some(root) = ctx.notes_root.as_deref() else {
        return render_alt(alt, ctx, style, window, cx);
    };
    let resource = Resource::Path(assets::resolve(root, url).into());
    match window.use_asset::<ImgResourceLoader>(&resource, cx) {
        Some(Ok(image)) => {
            let size = image.size(0);
            #[allow(clippy::cast_precision_loss)] // Image sides are far below f32's exact range.
            let (width, height) = (size.width.0 as f32, size.height.0.max(1) as f32);
            // The width is the one that's set, so `aspect_ratio` derives the
            // height from it; `img` alone would keep the file's own height.
            div()
                .debug_selector(|| "md-image".into())
                .w_full()
                .max_w(px(width))
                .aspect_ratio(width / height)
                .child(img(image).size_full())
                .into_any_element()
        }
        // Still loading: `use_asset` redraws the view once it's done.
        None => div().into_any_element(),
        Some(Err(_)) => render_alt(alt, ctx, style, window, cx),
    }
}

fn render_alt(
    alt: String,
    ctx: &mut RenderCtx<'_>,
    style: RunStyle,
    window: &mut Window,
    cx: &mut App,
) -> AnyElement {
    let muted = RunStyle {
        color: Some(theme::fg_muted()),
        ..style
    };
    let alt = InlineNode::Text {
        text: alt,
        style: Style::default(),
    };
    render_text(vec![alt], ctx, muted, window, cx)
}

/// Text as one shaped element, with its clickable ranges.
fn render_text(
    nodes: Vec<InlineNode>,
    ctx: &mut RenderCtx<'_>,
    style: RunStyle,
    window: &mut Window,
    cx: &mut App,
) -> AnyElement {
    // Start from the theme foreground rather than the ambient style: this runs
    // before `render_block`'s root div applies its text colour.
    let mut base = window.text_style();
    base.color = theme::fg().into();
    let mut paragraph = Paragraph::new(base);
    for node in nodes {
        paragraph.push_node(node, ctx, style, cx);
    }

    #[cfg(test)]
    record_runs(&paragraph.runs);

    let words = ctx.jump.as_mut().map(|jump| jump.locate(&paragraph.text));
    let text = StyledText::new(SharedString::from(paragraph.text)).with_runs(paragraph.runs);
    let layout = text.layout().clone();
    let targets: Rc<[(Range<usize>, ClickTarget)]> = paragraph.targets.into();

    ctx.paragraph_counter += 1;
    div()
        .id(ElementId::named_usize(
            "md-paragraph",
            ctx.paragraph_counter,
        ))
        .w_full()
        .child(text)
        // After the text, so its prepaint sees the text laid out.
        .when_some(words, |el, words| {
            let layout = layout.clone();
            el.child(
                canvas(
                    move |_, window, cx| goto_word::record(&layout, &words, window, cx),
                    |_, (), _, _| {},
                )
                .absolute(),
            )
        })
        // Links used to be their own elements, which stopped the press from
        // reaching `BlockView`. Now the hit test has to do it: without this
        // the block enters edit mode on mouse-down and this element is gone
        // before the release that would have completed the click.
        .on_mouse_down(MouseButton::Left, {
            let (layout, targets) = (layout.clone(), targets.clone());
            move |event, window, cx| {
                if target_at(&layout, &targets, event.position).is_some() {
                    window.prevent_default();
                    cx.stop_propagation();
                }
            }
        })
        .on_click(move |event, window, cx| {
            let Some(ix) = target_at(&layout, &targets, event.position()) else {
                return;
            };
            cx.stop_propagation();
            match &targets[ix].1 {
                ClickTarget::Url(url) => {
                    if url.starts_with("http://") || url.starts_with("https://") {
                        cx.open_url(url);
                    }
                }
                ClickTarget::Action(action) => {
                    window.dispatch_action(action.boxed_clone(), cx);
                }
            }
        })
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lower_no_ext(s: &str) -> Vec<BlockNode> {
        lower(s, &[])
    }

    fn paragraph(blocks: Vec<BlockNode>) -> Vec<InlineNode> {
        match blocks.into_iter().next() {
            Some(BlockNode::Paragraph(c)) => c,
            other => panic!("expected paragraph, got {other:?}"),
        }
    }

    fn plain(text: &str) -> InlineNode {
        InlineNode::Text {
            text: text.into(),
            style: Style::default(),
        }
    }

    fn styled(text: &str, bold: bool, italic: bool) -> InlineNode {
        InlineNode::Text {
            text: text.into(),
            style: Style {
                bold,
                italic,
                strikethrough: false,
            },
        }
    }

    fn image(url: &'static str, alt: &str) -> InlineNode {
        InlineNode::Image {
            url: url.into(),
            alt: alt.into(),
        }
    }

    #[test]
    fn a_local_image_link_lowers_to_an_image() {
        let inlines = paragraph(lower_no_ext("see ![shot *1*](../assets/a.png) here"));
        assert_eq!(
            inlines,
            vec![
                plain("see "),
                image("../assets/a.png", "shot 1"),
                plain(" here")
            ]
        );
    }

    /// PDFs and web images aren't displayed yet, so they stay their alt text.
    #[test]
    fn other_image_links_stay_their_alt_text() {
        assert_eq!(
            paragraph(lower_no_ext("![nobbs.pdf](../assets/nobbs.pdf)")),
            vec![plain("nobbs.pdf")]
        );
        assert_eq!(
            paragraph(lower_no_ext("![cat](https://example.com/cat.png)")),
            vec![plain("cat")]
        );
    }

    #[test]
    fn double_tilde_is_strikethrough() {
        let inlines = paragraph(lower_no_ext("a ~~b~~"));
        assert_eq!(
            inlines,
            vec![
                plain("a "),
                InlineNode::Text {
                    text: "b".into(),
                    style: Style {
                        strikethrough: true,
                        ..Style::default()
                    },
                },
            ]
        );
    }

    #[test]
    fn plain_text_is_single_text_node() {
        let inlines = paragraph(lower_no_ext("hello world"));
        assert_eq!(inlines, vec![plain("hello world")]);
    }

    #[test]
    fn bold_toggles_style() {
        let inlines = paragraph(lower_no_ext("hello **world**"));
        assert_eq!(inlines, vec![plain("hello "), styled("world", true, false)]);
    }

    #[test]
    fn italic_toggles_style() {
        let inlines = paragraph(lower_no_ext("*hi* there"));
        assert_eq!(inlines, vec![styled("hi", false, true), plain(" there")]);
    }

    #[test]
    fn nested_bold_italic_stacks() {
        let inlines = paragraph(lower_no_ext("***yo***"));
        // pulldown-cmark emits strong(emphasis(text)) or emphasis(strong(text));
        // either ordering must produce a single bold+italic span.
        assert_eq!(inlines, vec![styled("yo", true, true)]);
    }

    #[test]
    fn inline_code_becomes_code_node() {
        let inlines = paragraph(lower_no_ext("see `foo` now"));
        assert_eq!(
            inlines,
            vec![plain("see "), InlineNode::Code("foo".into()), plain(" now"),]
        );
    }

    #[test]
    fn link_wraps_children() {
        let inlines = paragraph(lower_no_ext("[ex](https://x.y)"));
        assert_eq!(
            inlines,
            vec![InlineNode::Link {
                url: SharedString::from("https://x.y"),
                children: vec![plain("ex")],
            }]
        );
    }

    #[test]
    fn heading_lowers_with_level() {
        let blocks = lower_no_ext("## Title");
        assert_eq!(
            blocks,
            vec![BlockNode::Heading {
                level: 2,
                children: vec![plain("Title")]
            }]
        );
    }

    #[test]
    fn fenced_code_block_preserves_text_and_lang() {
        let blocks = lower_no_ext("```rust\nfn x() {}\n```\n");
        assert_eq!(
            blocks,
            vec![BlockNode::CodeBlock {
                lang: Some("rust".into()),
                text: "fn x() {}\n".into(),
            }]
        );
    }

    #[test]
    fn blockquote_nests_children() {
        let blocks = lower_no_ext("> quoted");
        let BlockNode::Quote(inner) = &blocks[0] else {
            panic!("expected quote, got {:?}", blocks[0]);
        };
        assert_eq!(inner.len(), 1);
        assert!(matches!(inner[0], BlockNode::Paragraph(_)));
    }

    struct MockTag;
    impl InlineExtension for MockTag {
        fn extract(&self, text: &str) -> Vec<ExtensionMatch> {
            let mut out = Vec::new();
            let bytes = text.as_bytes();
            let mut i = 0;
            while i < bytes.len() {
                if bytes[i] == b'#' {
                    let start = i;
                    i += 1;
                    while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_')
                    {
                        i += 1;
                    }
                    if i > start + 1 {
                        out.push(ExtensionMatch {
                            range: start..i,
                            kind: "tag".into(),
                        });
                    }
                } else {
                    i += 1;
                }
            }
            out
        }

        fn run(&self, _node: &ExtensionNode, _cx: &mut App) -> InlineRun {
            unreachable!("not used in lower() tests")
        }
    }

    #[test]
    fn extension_splices_into_plain_text_with_style_preserved() {
        let ext = MockTag;
        let exts: [&dyn InlineExtension; 1] = [&ext];
        let inlines = paragraph(lower("see **#rust** later", &exts));
        assert_eq!(
            inlines,
            vec![
                plain("see "),
                InlineNode::Extension(ExtensionNode {
                    kind: "tag".into(),
                    source: "#rust".into(),
                    extension_idx: 0,
                }),
                plain(" later"),
            ]
        );
    }

    #[test]
    fn overlapping_extensions_resolved_by_earliest_then_first_registered() {
        struct First;
        struct Second;
        impl InlineExtension for First {
            fn extract(&self, _text: &str) -> Vec<ExtensionMatch> {
                vec![ExtensionMatch {
                    range: 0..3,
                    kind: "a".into(),
                }]
            }
            fn run(&self, _: &ExtensionNode, _: &mut App) -> InlineRun {
                unreachable!()
            }
        }
        impl InlineExtension for Second {
            fn extract(&self, _text: &str) -> Vec<ExtensionMatch> {
                vec![ExtensionMatch {
                    range: 1..4,
                    kind: "b".into(),
                }]
            }
            fn run(&self, _: &ExtensionNode, _: &mut App) -> InlineRun {
                unreachable!()
            }
        }
        let a = First;
        let b = Second;
        let exts: [&dyn InlineExtension; 2] = [&a, &b];
        let inlines = paragraph(lower("abcdef", &exts));
        assert_eq!(
            inlines,
            vec![
                InlineNode::Extension(ExtensionNode {
                    kind: "a".into(),
                    source: "abc".into(),
                    extension_idx: 0,
                }),
                plain("def"),
            ]
        );
    }
}

#[cfg(test)]
mod runtime_tests {
    //! `#[gpui::test]` coverage for behavior the lowered IR can't express:
    //! click dispatch on links and on extension-produced elements. See #24.
    //!
    //! The harness mounts a `HostView` whose `Render::render` calls
    //! `render_block(...)`, then drives `simulate_click` through the real
    //! event-dispatch path (same as `block_view::tests::click_focuses_text_input`).

    use super::*;
    use gpui::{
        point, size, BorrowAppContext, Context, Entity, FocusHandle, Focusable, Global, Hsla,
        Modifiers, Render, TestAppContext, VisualTestContext,
    };

    struct HostView {
        text: SharedString,
        ext: Option<Box<dyn InlineExtension>>,
        focus_handle: FocusHandle,
    }

    impl Focusable for HostView {
        fn focus_handle(&self, _: &App) -> FocusHandle {
            self.focus_handle.clone()
        }
    }

    impl Render for HostView {
        fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            // size_full() gives the root a real hit area regardless of how
            // the inner flex layout sizes its content.
            let body: AnyElement = if let Some(ext) = self.ext.as_deref() {
                let exts: [&dyn InlineExtension; 1] = [ext];
                render_block(lower(&self.text, &exts), &exts, None, window, cx)
            } else {
                render_block(lower(&self.text, &[]), &[], None, window, cx)
            };
            div()
                .track_focus(&self.focus_handle)
                .key_context("BlockRenderHost")
                // An extension contributes an action, so the click lands here
                // rather than in a handler the extension owns.
                .on_action(|_: &ExtClicked, _window, cx| {
                    cx.update_global::<ClickRecorder, _>(|r, _| r.clicks += 1);
                })
                .size_full()
                .child(
                    // Full width like the outline row, auto height so the wrap
                    // tests can read the rendered block's height back out.
                    div().w_full().debug_selector(|| "block".into()).child(body),
                )
        }
    }

    /// One-line mount helper mirroring `block_view::tests::mount`.
    fn mount<'a>(
        cx: &'a mut TestAppContext,
        text: &str,
        ext: Option<Box<dyn InlineExtension>>,
    ) -> (Entity<HostView>, &'a mut VisualTestContext) {
        let text = SharedString::from(text.to_string());
        let (view, vcx) = cx.add_window_view(move |_window, cx| {
            cx.set_global(ClickRecorder::default());
            HostView {
                text,
                ext,
                focus_handle: cx.focus_handle(),
            }
        });
        vcx.update(|window, cx| {
            window.activate_window();
            let handle = view.read(cx).focus_handle.clone();
            window.focus(&handle, cx);
        });
        vcx.run_until_parked();
        (view, vcx)
    }

    /// Capture target for the extension-click test. Stored as a global so the
    /// click handler can mutate it without holding a reference into the view.
    #[derive(Default)]
    struct ClickRecorder {
        clicks: usize,
    }
    impl Global for ClickRecorder {}

    /// Dispatched by `CountingExt` so a click on an extension range can be
    /// observed. Extensions contribute an action, not an element, so the
    /// handler lives on the host view rather than in the extension.
    #[derive(Clone, Debug, PartialEq, gpui::Action)]
    #[action(namespace = gpui_notes_test, no_json)]
    struct ExtClicked;

    /// Always matches the literal string `"X"` as a one-byte extension token.
    struct CountingExt;
    impl InlineExtension for CountingExt {
        fn extract(&self, text: &str) -> Vec<ExtensionMatch> {
            text.match_indices('X')
                .map(|(i, _)| ExtensionMatch {
                    range: i..i + 1,
                    kind: "x".into(),
                })
                .collect()
        }

        fn run(&self, _: &ExtensionNode, _cx: &mut App) -> InlineRun {
            InlineRun {
                action: Some(Box::new(ExtClicked)),
                ..InlineRun::new("clickable extension")
            }
        }
    }

    /// Height of the rendered block in a window narrow enough to force
    /// wrapping, in multiples of the window's line height. Headings render
    /// taller rows, so their ratio is only a lower bound on the row count.
    fn wrapped_rows(cx: &mut TestAppContext, text: &str) -> f32 {
        let (_view, cx) = mount(cx, text, None);
        cx.simulate_resize(size(px(240.), px(500.)));
        cx.run_until_parked();

        let line_height = cx.update(|window, _| window.line_height());
        let bounds = cx.debug_bounds("block").expect("block painted");
        bounds.size.height / line_height
    }

    /// View-mode blocks must soft-wrap like the editor does. Without
    /// `min_w_0` on the inline spans, flex's `min-width: auto` pins each span
    /// to its unwrapped width and the text is clipped at the window edge
    /// instead — so moving into a long block would reveal text the user never
    /// saw.
    #[gpui::test]
    fn long_plain_text_wraps_in_view_mode(cx: &mut TestAppContext) {
        let rows = wrapped_rows(
            cx,
            "alpha beta gamma delta epsilon zeta eta theta iota kappa lambda",
        );
        assert!(
            rows > 1.,
            "long view-mode text should wrap, got {rows} rows"
        );
    }

    /// `flex_wrap` alone wraps *between* inline children, so a mixed block
    /// always looks like it wraps. The bold run here is far wider than the
    /// window on its own: only intra-span wrapping can push the block past
    /// three rows.
    #[gpui::test]
    fn mixed_inline_styles_wrap_in_view_mode(cx: &mut TestAppContext) {
        let rows = wrapped_rows(
            cx,
            "**a bold run that keeps going for quite a while and then keeps going \
             some more so it cannot fit on one row** [a link](https://example.com) and #tag",
        );
        assert!(
            rows > 3.,
            "styled view-mode text should reflow inside its spans, got {rows} rows",
        );
    }

    /// Each case pins one of the remaining `min_w_0` calls: the `Code` div,
    /// the `Link` wrap div, and the `render_inlines` container (a heading
    /// nests it one flex level deeper, so the constraint has to propagate).
    /// Without them the span is a flex item pinned to its unwrapped width and
    /// clips at the window edge instead of reflowing.
    #[gpui::test]
    fn long_code_link_and_heading_spans_wrap_in_view_mode(cx: &mut TestAppContext) {
        let code = wrapped_rows(
            cx,
            "before `a long stretch of inline code that will not fit on one row` after",
        );
        assert!(
            code > 3.,
            "inline code should reflow, not clip: {code} rows"
        );

        let link = wrapped_rows(
            cx,
            "[a link label that is long enough that it cannot fit on one row](https://example.com)",
        );
        assert!(
            link > 1.,
            "link labels should reflow, not clip: {link} rows"
        );

        let heading = wrapped_rows(
            cx,
            "# a heading that is long enough that it cannot fit on one row",
        );
        assert!(
            heading > 2.,
            "headings should reflow, not clip: {heading} rows",
        );
    }

    /// Runs are built during `render`, *before* any wrapper div has pushed
    /// its text style, so a run that leaves its colour to be inherited gets
    /// gpui's default — black text on this theme's dark background. Every run
    /// must therefore name a theme colour explicitly.
    ///
    /// The runs asserted on here are the ones the real render path produced,
    /// recorded as it built them.
    #[gpui::test]
    fn every_run_carries_a_theme_colour(cx: &mut TestAppContext) {
        let (_view, cx) = mount(
            cx,
            "plain **bold** *italic* `code` [link](https://x.y) X\n\n# heading\n\n> quoted **bold** text\n\n\
             ```python\ndef f(x):  # note\n    return \"s\" + 1\n```\n\n```\nplain\n```\n",
            Some(Box::new(CountingExt)),
        );
        cx.run_until_parked();

        let runs = cx.update(|_, _| take_recorded_runs());
        assert!(!runs.is_empty(), "expected the render path to build runs");

        let allowed = [
            Hsla::from(theme::fg()),
            Hsla::from(theme::fg_muted()),
            Hsla::from(theme::accent()),
            Hsla::from(theme::syntax_string()),
            Hsla::from(theme::syntax_constant()),
            Hsla::from(theme::syntax_keyword()),
            Hsla::from(theme::syntax_type()),
            Hsla::from(theme::syntax_function()),
        ];
        for run in &runs {
            assert!(
                allowed.contains(&run.color),
                "run {:?} is not a theme colour; an inherited colour renders black",
                run.color,
            );
        }
    }

    #[gpui::test]
    fn fenced_code_is_highlighted_by_its_language(cx: &mut TestAppContext) {
        let (_view, cx) = mount(cx, "```python\nreturn 1\n```\n", None);
        cx.run_until_parked();

        let runs = cx.update(|_, _| take_recorded_runs());
        let colours: Vec<Hsla> = runs.iter().map(|r| r.color).collect();
        assert!(
            colours.contains(&theme::syntax_keyword().into()),
            "{runs:?}"
        );
        assert!(
            colours.contains(&theme::syntax_constant().into()),
            "{runs:?}"
        );
    }

    #[gpui::test]
    fn strikethrough_run_is_struck_in_its_own_colour(cx: &mut TestAppContext) {
        let (_view, cx) = mount(cx, "keep ~~gone~~", None);
        cx.run_until_parked();

        let runs = cx.update(|_, _| take_recorded_runs());
        assert!(runs.iter().any(|r| r.strikethrough.is_some()));
        // `keep ` is 5 bytes, `gone` is 4: only the latter is struck.
        for run in &runs {
            let struck = run.strikethrough.as_ref().map(|s| s.color);
            match run.len {
                4 => assert_eq!(struck, Some(Some(run.color))),
                _ => assert_eq!(struck, None, "{run:?}"),
            }
        }
    }

    #[gpui::test]
    fn click_on_http_link_opens_url(cx: &mut TestAppContext) {
        // A long-enough link text that the rendered hit area covers the click
        // point even with NoopTextSystem's coarse glyph advances.
        let (_view, cx) = mount(
            cx,
            "[click click click click click](https://example.com)",
            None,
        );

        cx.simulate_click(point(px(8.0), px(10.0)), Modifiers::default());
        cx.run_until_parked();

        assert_eq!(
            cx.opened_url().as_deref(),
            Some("https://example.com"),
            "click on http link should call cx.open_url with the link target",
        );
    }

    #[gpui::test]
    fn click_on_non_http_link_does_not_open_url(cx: &mut TestAppContext) {
        // mailto: and other custom schemes are not auto-opened — that wiring is
        // the job of #8/#10/#11's extensions, not the built-in Link handler.
        let (_view, cx) = mount(
            cx,
            "[email me email me email me email me](mailto:foo@bar.com)",
            None,
        );

        cx.simulate_click(point(px(8.0), px(10.0)), Modifiers::default());
        cx.run_until_parked();

        assert_eq!(
            cx.opened_url(),
            None,
            "non-http link click must not route through cx.open_url",
        );
    }

    #[gpui::test]
    fn click_on_extension_runs_handler(cx: &mut TestAppContext) {
        let (_view, cx) = mount(cx, "X", Some(Box::new(CountingExt)));

        cx.read(|cx| {
            assert_eq!(
                cx.global::<ClickRecorder>().clicks,
                0,
                "precondition: no clicks yet",
            );
        });

        cx.simulate_click(point(px(8.0), px(10.0)), Modifiers::default());
        cx.run_until_parked();

        cx.read(|cx| {
            assert_eq!(
                cx.global::<ClickRecorder>().clicks,
                1,
                "extension's on_click should fire once per click",
            );
        });
    }
}
