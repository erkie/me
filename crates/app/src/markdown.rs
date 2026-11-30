//! Rendered markdown for a tab. The source lives in an [`EditorView`] so
//! flipping to source (Cmd+Shift+V) shows the same, live text.

use std::borrow::Cow;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use gpui::{
    App, AppContext, ClickEvent, ClipboardItem, Context, Entity, EventEmitter, FocusHandle,
    Focusable, FontWeight, HighlightStyle, ImageSource, InteractiveElement, IntoElement, Modifiers,
    MouseButton, MouseDownEvent, ParentElement, Pixels, Point, Render, ScrollHandle, SharedUri,
    StatefulInteractiveElement, StyleRefinement, Styled, Subscription, Task, Window, div, px,
    relative, rems,
};
use gpui_base::text::{CodeBlock, MarkdownExtensions};
use gpui_base::{RangeHighlight, RenderedText, TextView, TextViewState, TextViewStyle};
use me_syntax::{Syntax, language_by_name};
use me_text::{Matcher, Rope, SearchQuery};

use crate::actions::{Copy, CopyPath, CopyRelativePath, RevealInFinder, SelectAll, TogglePreview};
use crate::editor::{EditorEvent, EditorView};
use crate::scrollbar::{self, Scrollbar};
use crate::theme::Palette;
use crate::{settings, theme};

type CodeHighlighter = Arc<dyn Fn(&CodeBlock) -> Vec<(Range<usize>, HighlightStyle)> + Send + Sync>;

/// Re-render at most this often while the source changes.
const REFRESH_DELAY: Duration = Duration::from_millis(120);

/// Find highlights at most this many matches, like the editor.
const MATCH_LIMIT: usize = 10_000;

pub enum MarkdownEvent {
    /// A link to a local file was clicked (already resolved to a path).
    OpenPath(PathBuf),
}

pub struct MarkdownPreview {
    focus_handle: FocusHandle,
    editor: Entity<EditorView>,
    /// Owned rather than keyed so the context menu can read and change the
    /// selection.
    text: Entity<TextViewState>,
    revision: u64,
    refresh: Option<Task<()>>,
    /// Kept across frames: code blocks reuse their highlights only while the
    /// highlighter stays the same `Arc`. Rebuilt when the theme flips.
    highlighter: Option<(bool, CodeHighlighter)>,
    scroll: ScrollHandle,
    find: Option<PreviewFind>,
    _subscriptions: Vec<Subscription>,
}

/// Cmd+F over the rendered text: what was searched and where the matches are.
struct PreviewFind {
    query: SearchQuery,
    matcher: Arc<Matcher>,
    /// The rendered text the matches index; searched again once it changes.
    searched: Option<RenderedText>,
    /// Byte ranges of the rendered text.
    matches: Vec<Range<usize>>,
    active: Option<usize>,
}

impl EventEmitter<MarkdownEvent> for MarkdownPreview {}

impl Focusable for MarkdownPreview {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

/// Whether a file should open as rendered markdown.
pub fn is_markdown(path: &std::path::Path) -> bool {
    path.extension().and_then(|e| e.to_str()).is_some_and(|e| {
        matches!(
            e.to_ascii_lowercase().as_str(),
            "md" | "markdown" | "mdx" | "mdc" | "mdown" | "mkd"
        )
    })
}

impl MarkdownPreview {
    pub fn new(editor: Entity<EditorView>, _window: &mut Window, cx: &mut Context<Self>) -> Self {
        let subscription = cx.subscribe(&editor, |this, _, event: &EditorEvent, cx| {
            if matches!(event, EditorEvent::Changed | EditorEvent::Loaded) {
                this.schedule_refresh(cx);
            }
        });
        let (text, revision) = {
            let e = editor.read(cx);
            (e.text(), e.revision())
        };
        let text = cx.new(|cx| TextViewState::markdown(&escape_prose_dollars(&text), cx));
        // The rendered text changes after a parse lands; keep the find
        // highlights on the new text.
        let observe = cx.observe(&text, |this, _, cx| this.refresh_find(cx));
        Self {
            focus_handle: cx.focus_handle(),
            editor,
            text,
            revision,
            refresh: None,
            highlighter: None,
            scroll: ScrollHandle::new(),
            find: None,
            _subscriptions: vec![subscription, observe],
        }
    }

    // ---------------------------------------------------------------------
    // Find
    // ---------------------------------------------------------------------

    /// Highlights every match of `query` in the rendered text, or clears the
    /// highlights. The current match stays where it was, or moves to the
    /// first match after it.
    pub fn set_search(&mut self, query: Option<&SearchQuery>, cx: &mut Context<Self>) {
        if let (Some(query), Some(find)) = (query, &self.find)
            && find.query == *query
        {
            self.refresh_find(cx);
            return;
        }
        let Some((query, matcher)) = query.and_then(|q| Some((q.clone(), q.compile().ok()?)))
        else {
            if self.find.take().is_some() {
                self.text
                    .update(cx, |state, cx| state.clear_range_highlights(cx));
            }
            return;
        };
        let anchor = self.active_match().map(|m| m.start);
        self.find = Some(PreviewFind {
            query,
            matcher: Arc::new(matcher),
            searched: None,
            matches: Vec::new(),
            active: None,
        });
        self.search_rendered(cx);
        if let Some(find) = &mut self.find {
            let from = anchor.unwrap_or(0);
            find.active = next_match(&find.matches, from, false);
        }
        self.show_matches(true, cx);
    }

    /// Enter/Shift+Enter, Cmd+G/Cmd+Shift+G: move to the next or previous
    /// match, wrapping around.
    pub fn find(&mut self, query: &SearchQuery, backwards: bool, cx: &mut Context<Self>) -> bool {
        if self.find.as_ref().map(|f| &f.query) != Some(query) {
            self.set_search(Some(query), cx);
            return self.active_match().is_some();
        }
        self.search_rendered(cx);
        let Some(find) = &mut self.find else {
            return false;
        };
        find.active = match find.active.and_then(|ix| find.matches.get(ix)) {
            Some(current) => {
                let from = if backwards {
                    current.start
                } else {
                    current.end
                };
                next_match(&find.matches, from, backwards)
            }
            None => next_match(&find.matches, 0, backwards),
        };
        self.show_matches(true, cx);
        self.active_match().is_some()
    }

    /// The text selected in the preview, to seed the find bar with.
    pub fn selected_text_for_find(&self, cx: &App) -> Option<String> {
        let text = self.text.read(cx).selected_text();
        let text = text.trim();
        (!text.is_empty() && !text.contains('\n')).then(|| text.to_string())
    }

    fn active_match(&self) -> Option<Range<usize>> {
        let find = self.find.as_ref()?;
        find.matches.get(find.active?).cloned()
    }

    /// Searches the rendered text again if it changed since the last search.
    /// Returns whether it did.
    fn search_rendered(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(find) = &mut self.find else {
            return false;
        };
        let rendered = self.text.read(cx).rendered_text();
        if find.searched.as_ref() == Some(&rendered) {
            return false;
        }
        let rope = Rope::from_str(rendered.as_str());
        let previous = find
            .active
            .and_then(|ix| find.matches.get(ix))
            .map(|m| m.start);
        find.matches = find
            .matcher
            .find_all(&rope, 0..rope.len_chars(), MATCH_LIMIT)
            .into_iter()
            .map(|m| rope.char_to_byte(m.start)..rope.char_to_byte(m.end))
            .filter(|m| !m.is_empty())
            .collect();
        find.active = previous.and_then(|from| next_match(&find.matches, from, false));
        find.searched = Some(rendered);
        true
    }

    /// The text changed (or was parsed): match the new text, without
    /// scrolling.
    fn refresh_find(&mut self, cx: &mut Context<Self>) {
        if self.search_rendered(cx) {
            self.show_matches(false, cx);
        }
    }

    fn show_matches(&mut self, reveal: bool, cx: &mut Context<Self>) {
        let Some(find) = &self.find else { return };
        let palette = theme::palette(cx);
        let highlights: Vec<_> = find
            .matches
            .iter()
            .enumerate()
            .map(|(ix, m)| {
                let color = if Some(ix) == find.active {
                    palette.find_match_active
                } else {
                    palette.find_match
                };
                RangeHighlight::new(m.clone(), color)
            })
            .collect();
        let active = find.active.and_then(|ix| find.matches.get(ix)).cloned();
        self.text.update(cx, |state, cx| {
            state.set_range_highlights(highlights, cx).ok();
            if let (true, Some(active)) = (reveal, active) {
                state.reveal_range(active, cx).ok();
            }
        });
    }

    fn schedule_refresh(&mut self, cx: &mut Context<Self>) {
        if self.refresh.is_some() {
            return;
        }
        self.refresh = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(REFRESH_DELAY).await;
            this.update(cx, |this, cx| {
                this.refresh = None;
                let editor = this.editor.read(cx);
                if editor.revision() != this.revision || editor.is_loading() {
                    this.revision = editor.revision();
                    let text = editor.text();
                    this.text.update(cx, |state, cx| {
                        state.set_text(&escape_prose_dollars(&text), cx)
                    });
                    cx.notify();
                }
            })
            .ok();
        }));
    }

    /// Right click: Copy and Select All for the rendered text, plus the same
    /// file items as the source editor.
    fn context_menu(
        &mut self,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.focus_handle.contains_focused(window, cx) {
            window.focus(&self.focus_handle, cx);
        }
        let nothing_selected = self.selected_text(cx).is_empty();
        let mut menu = gpui_component::native_menu::NativeMenu::new()
            .menu_with_disabled("Copy", nothing_selected, Box::new(Copy))
            .menu("Select All", Box::new(SelectAll))
            .separator()
            .menu("Show Source", Box::new(TogglePreview));
        if self.editor.read(cx).path().is_some() {
            menu = menu
                .separator()
                .menu(crate::platform::REVEAL_LABEL, Box::new(RevealInFinder))
                .menu("Copy Path", Box::new(CopyPath))
                .menu("Copy Relative Path", Box::new(CopyRelativePath));
        }
        menu.show(position, window, cx);
    }

    fn selected_text(&self, cx: &App) -> String {
        self.text.read(cx).selected_text().trim().to_string()
    }

    fn resolve_link(&self, url: &str, cx: &App) -> Option<PathBuf> {
        if url.contains("://") || url.starts_with("mailto:") || url.starts_with('#') {
            return None;
        }
        let path_part = url.split('#').next().unwrap_or(url);
        let decoded = path_part.replace("%20", " ");
        let base = self.editor.read(cx).path()?.parent()?.to_path_buf();
        Some(me_ipc::normalize(&base.join(decoded)))
    }
}

/// One highlighter per appearance, for small views built each frame (the
/// hover popover): code blocks keep their highlights while it's the same.
pub(crate) fn shared_code_highlighter(palette: &Palette) -> CodeHighlighter {
    thread_local! {
        static HIGHLIGHTERS: std::cell::RefCell<[Option<CodeHighlighter>; 2]> =
            const { std::cell::RefCell::new([None, None]) };
    }
    HIGHLIGHTERS.with_borrow_mut(|cache| {
        cache[palette.is_dark as usize]
            .get_or_insert_with(|| code_highlighter(palette.clone()))
            .clone()
    })
}

/// Highlights fenced code with the editor's own grammars and colors.
fn code_highlighter(palette: Palette) -> CodeHighlighter {
    Arc::new(move |block: &CodeBlock| {
        let Some(language) = block
            .lang()
            .and_then(|lang| language_by_name(&lang))
            .and_then(|def| def.load())
        else {
            return Vec::new();
        };
        let rope = Rope::from_str(&block.code());
        let mut syntax = Syntax::new(language);
        syntax.parse(&rope, Duration::from_millis(100));
        syntax
            .highlight(&rope, 0..rope.len_bytes())
            .into_iter()
            .filter_map(|span| {
                let color = palette.syntax(span.highlight)?;
                Some((
                    span.range,
                    HighlightStyle {
                        color: Some(color),
                        ..Default::default()
                    },
                ))
            })
            .collect()
    })
}

/// Loads relative and absolute image paths from disk, next to the file.
fn image_source(base: Option<PathBuf>) -> impl Fn(&SharedUri) -> ImageSource + Send + Sync {
    move |uri: &SharedUri| {
        let url = uri.as_ref();
        if url.contains("://") && !url.starts_with("file://") || url.starts_with("data:") {
            return uri.clone().into();
        }
        let path = url
            .strip_prefix("file://")
            .unwrap_or(url)
            .replace("%20", " ");
        let path = Path::new(&path);
        match &base {
            Some(base) if path.is_relative() => ImageSource::from(base.join(path)),
            _ => ImageSource::from(path.to_path_buf()),
        }
    }
}

/// gpui-base always parses `$…$` as inline math. With no math plugin it
/// re-parses only the text between the dollars, so emphasis that crosses a
/// dollar sign breaks: in `**$36K** for … cost $58K` the closing `**` sits
/// inside the math span and the bold never renders. We don't render math, so
/// escape every lone `$` in prose before the parser sees it. Runs of `$$`
/// (block math, which falls back to a code block) and dollars in code, URLs
/// and HTML are left alone.
fn escape_prose_dollars(source: &str) -> Cow<'_, str> {
    if !source.contains('$') {
        return Cow::Borrowed(source);
    }
    let mut options = markdown::ParseOptions::gfm();
    options.constructs.frontmatter = true;
    let Ok(root) = markdown::to_mdast(source, &options) else {
        return Cow::Borrowed(source);
    };
    let mut dollars = Vec::new();
    collect_prose_dollars(&root, source.as_bytes(), &mut dollars);
    if dollars.is_empty() {
        return Cow::Borrowed(source);
    }
    dollars.sort_unstable();
    let mut escaped = String::with_capacity(source.len() + dollars.len());
    let mut last = 0;
    for ix in dollars {
        escaped.push_str(&source[last..ix]);
        escaped.push('\\');
        last = ix;
    }
    escaped.push_str(&source[last..]);
    Cow::Owned(escaped)
}

fn collect_prose_dollars(node: &markdown::mdast::Node, bytes: &[u8], out: &mut Vec<usize>) {
    if let (markdown::mdast::Node::Text(_), Some(position)) = (node, node.position()) {
        for ix in position.start.offset..position.end.offset {
            let lone = bytes[ix] == b'$'
                && (ix == 0 || bytes[ix - 1] != b'$')
                && bytes.get(ix + 1) != Some(&b'$');
            let backslashes = bytes[..ix]
                .iter()
                .rev()
                .take_while(|&&b| b == b'\\')
                .count();
            if lone && backslashes % 2 == 0 {
                out.push(ix);
            }
        }
    }
    for child in node.children().into_iter().flatten() {
        collect_prose_dollars(child, bytes, out);
    }
}

/// Mermaid fences become diagrams. Rebuilt each frame; the parser revision
/// keeps the parsed document until the theme (which the diagrams bake in)
/// changes.
fn markdown_extensions(palette: &Palette) -> MarkdownExtensions {
    let p = palette.clone();
    MarkdownExtensions::default()
        // YAML front matter (Jekyll, Cursor's .mdc rules) as a small table.
        .frontmatter()
        .plugin(gpui_component::text::FrontmatterPlugin::new())
        .block_parser(move |node, _| crate::mermaid::parse(node, &p))
        .block_renderer(crate::mermaid::NODE_NAME, |node, _, cx| {
            crate::mermaid::element(node, cx)
        })
        .parser_revision(if palette.is_dark { 2 } else { 1 })
}

fn text_style(palette: &Palette, body: f32) -> TextViewStyle {
    let heading_scale = |level: u8| match level {
        1 => 2.,
        2 => 1.5,
        3 => 1.25,
        4 => 1.0625,
        5 => 1.,
        _ => 0.9,
    };
    TextViewStyle::default()
        .with_foreground(palette.text)
        .with_muted_foreground(palette.text_secondary)
        .with_link(palette.accent)
        .with_selection(palette.selection)
        .with_code_background(palette.code_bg)
        .with_border(palette.border)
        .with_dark(palette.is_dark)
        .with_paragraph_gap(rems(body / 16.))
        .with_heading(move |level| {
            let style =
                StyleRefinement::default().text_size(px((body * heading_scale(level)).round()));
            if level == 1 {
                style.font_weight(FontWeight::BOLD)
            } else {
                style
            }
        })
        .with_code_block(
            StyleRefinement::default()
                .border_0()
                .rounded(px(8.))
                .px(px(18.))
                .text_size(px((body * 0.84).round())),
        )
        .with_inline_code(HighlightStyle {
            background_color: Some(palette.code_bg),
            ..Default::default()
        })
        .with_table(StyleRefinement::default().rounded(px(8.)))
        .with_table_head(
            StyleRefinement::default()
                .bg(palette.code_bg)
                .text_color(palette.text)
                .font_weight(FontWeight::SEMIBOLD),
        )
}

impl Render for MarkdownPreview {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = theme::palette(cx).clone();
        // Everything scales with the body size, which follows Cmd+/Cmd-.
        let body = settings::get(cx).markdown_size();
        let highlighter = match &self.highlighter {
            Some((dark, h)) if *dark == palette.is_dark => h.clone(),
            _ => {
                let h = code_highlighter(palette.clone());
                let flipped = self.highlighter.is_some();
                self.highlighter = Some((palette.is_dark, h.clone()));
                if flipped {
                    // Find highlights bake in the theme's colors.
                    self.show_matches(false, cx);
                }
                h
            }
        };
        let base = self
            .editor
            .read(cx)
            .path()
            .and_then(Path::parent)
            .map(Path::to_path_buf);
        let this = cx.weak_entity();
        let view = TextView::new(&self.text)
            .style(text_style(&palette, body))
            .shared_code_block_highlighter(highlighter)
            .markdown_extensions(markdown_extensions(&palette))
            .image_source(image_source(base))
            .selectable(true)
            .on_reveal({
                // Center a find match that's out of view.
                let scroll = self.scroll.clone();
                move |line, window, _| {
                    let view = scroll.bounds();
                    let offset = scroll.offset();
                    let max = scroll.max_offset();
                    let y = offset.y - (line.center().y - view.center().y);
                    scroll.set_offset(gpui::point(offset.x, y.clamp(-max.y, px(0.))));
                    window.refresh();
                }
            })
            .on_link_click(move |url, event, window, cx| {
                // A right click on a link shows the context menu instead.
                if is_secondary_click(event) {
                    return;
                }
                let url = url.clone();
                let this = this.clone();
                window.defer(cx, move |_, cx| {
                    let Some(this) = this.upgrade() else { return };
                    let path = this.read(cx).resolve_link(&url, cx);
                    match path {
                        Some(path) => {
                            this.update(cx, |_, cx| cx.emit(MarkdownEvent::OpenPath(path)))
                        }
                        None => cx.open_url(&url),
                    }
                });
            });

        let content = div()
            .id("markdown-scroll")
            .key_context("MarkdownPreview")
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(|this, _: &Copy, _, cx| {
                let text = this.selected_text(cx);
                if !text.is_empty() {
                    cx.write_to_clipboard(ClipboardItem::new_string(text));
                }
            }))
            .on_action(cx.listener(|this, _: &SelectAll, _, cx| {
                this.text.update(cx, |state, cx| state.select_all(cx));
            }))
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|this, event: &MouseDownEvent, window, cx| {
                    this.context_menu(event.position, window, cx);
                    cx.stop_propagation();
                }),
            )
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event: &MouseDownEvent, window, cx| {
                    if is_control_click(event.modifiers) {
                        this.context_menu(event.position, window, cx);
                        cx.stop_propagation();
                    }
                }),
            )
            .size_full()
            .overflow_y_scroll()
            .track_scroll(&self.scroll)
            .bg(palette.editor_bg)
            .text_color(palette.text)
            .text_size(px(body))
            .line_height(relative(1.65))
            .child(
                div().w_full().flex().justify_center().child(
                    // About 75 characters per line.
                    div()
                        .w_full()
                        .max_w(px(body * 46. + 96.))
                        .px(px(48.))
                        .pt(px(36.))
                        .pb(px(64.))
                        .child(view),
                ),
            );

        div().relative().size_full().child(content).child(
            Scrollbar::vertical(&self.scroll)
                .id(scrollbar::id("markdown-scrollbar", cx.entity_id())),
        )
    }
}

/// The first match starting at or after `from` (or, going backwards, the
/// last one ending at or before it), wrapping around.
fn next_match(matches: &[Range<usize>], from: usize, backwards: bool) -> Option<usize> {
    if matches.is_empty() {
        return None;
    }
    if backwards {
        let before = matches.iter().rposition(|m| m.end <= from);
        Some(before.unwrap_or(matches.len() - 1))
    } else {
        let after = matches.iter().position(|m| m.start >= from);
        Some(after.unwrap_or(0))
    }
}

/// Control-click is a right click on macOS.
fn is_control_click(modifiers: Modifiers) -> bool {
    cfg!(target_os = "macos") && modifiers.control
}

fn is_secondary_click(event: &ClickEvent) -> bool {
    event.is_right_click() || (!event.is_middle_click() && is_control_click(event.modifiers()))
}

#[cfg(test)]
mod tests {
    use super::{escape_prose_dollars, next_match};
    use markdown::mdast::Node;

    /// Parse the way gpui-base does: GFM with math on.
    fn parse_with_math(source: &str) -> Node {
        let mut options = markdown::ParseOptions::gfm();
        options.constructs.math_text = true;
        options.constructs.math_flow = true;
        markdown::to_mdast(source, &options).unwrap()
    }

    fn count(node: &Node, is: fn(&Node) -> bool) -> usize {
        usize::from(is(node))
            + node
                .children()
                .into_iter()
                .flatten()
                .map(|child| count(child, is))
                .sum::<usize>()
    }

    #[test]
    fn find_steps_through_matches_and_wraps() {
        let matches = [2..4, 10..12, 20..22];
        assert_eq!(next_match(&[], 0, false), None);
        // Incremental search starts at the match under the anchor.
        assert_eq!(next_match(&matches, 10, false), Some(1));
        assert_eq!(next_match(&matches, 11, false), Some(2));
        assert_eq!(next_match(&matches, 21, false), Some(0));
        // Previous: the last match ending before the current one starts.
        assert_eq!(next_match(&matches, 10, true), Some(0));
        assert_eq!(next_match(&matches, 2, true), Some(2));
    }

    #[test]
    fn bold_around_a_dollar_amount_survives() {
        let source = "- **$36K** for a month. The old setup would cost $58K.\n";
        let escaped = escape_prose_dollars(source);
        assert_eq!(
            escaped,
            "- **\\$36K** for a month. The old setup would cost \\$58K.\n"
        );
        let root = parse_with_math(&escaped);
        assert_eq!(count(&root, |n| matches!(n, Node::InlineMath(_))), 0);
        assert_eq!(count(&root, |n| matches!(n, Node::Strong(_))), 1);
    }

    #[test]
    fn leaves_code_escapes_and_block_math_alone() {
        for source in [
            "no dollars here",
            "run `echo $HOME` and `$PATH`",
            "```sh\necho $HOME $PATH\n```\n",
            "already \\$5 and \\$10",
            "$$\nx^2\n$$\n",
            "[a link](https://example.com/$x$)",
        ] {
            assert_eq!(escape_prose_dollars(source), source, "{source:?}");
        }
    }

    #[test]
    fn escapes_dollars_in_tables_and_after_literal_backslashes() {
        assert_eq!(
            escape_prose_dollars("| a | $5 |\n|---|---|\n| b | $6 |\n"),
            "| a | \\$5 |\n|---|---|\n| b | \\$6 |\n"
        );
        assert_eq!(escape_prose_dollars("a \\\\$5 b $6"), "a \\\\\\$5 b \\$6");
    }
}
