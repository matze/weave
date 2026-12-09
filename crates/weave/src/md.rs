//! Render Markdown as HTML.

use std::borrow::Cow;
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::sync::LazyLock;

use maud::{Html, html};
use merman::model::runtime::RuntimePolicy;
use merman::render::{RenderOutput, RenderRequest, Renderer, SvgRequest};
use merman::{MermaidConfig, OperationControl};
use parking_lot::Mutex;
use pulldown_cmark::{BlockQuoteKind, CodeBlockKind, Event, Options, Parser, Tag as CmarkTag};
use ratex_layout::layout_options::LayoutOptions;
use ratex_svg::SvgOptions;
use ratex_types::math_style::MathStyle;
use syntect::html::{ClassStyle, ClassedHTMLGenerator};
use syntect::parsing::SyntaxSet;

/// Body font size of `.md` in `app.css`. Math dimensions are converted from the render size into
/// CSS `em` against this value, so formulas scale with the note.
const MATH_BODY_EM: f64 = 15.0;

/// RaTeX layout size. Math fonts read smaller than body text at the same size, so render ~20%
/// larger (KaTeX uses the same `1.21em` correction).
const MATH_RENDER_EM: f64 = 18.0;

/// User units (px at `MATH_RENDER_EM`) of margin around the formula. Keeps glyph overshoot inside
/// the SVG viewport instead of clipping it.
const MATH_PAD: f64 = 1.5;

/// Cache of rendered math, keyed by `(hash of source, display)`. Each entry holds the final wrapper
/// markup, or `None` when the LaTeX failed to parse.
static MATH_CACHE: LazyLock<Mutex<HashMap<(u64, bool), Option<String>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Cache of rendered Mermaid diagrams, keyed by a hash of the diagram source. Each entry holds the
/// `(light, dark)` SVG pair. Avoids re-rendering on every note view and on every keystroke in the
/// live editor preview.
static MERMAID_CACHE: LazyLock<Mutex<HashMap<u64, (String, String)>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

static SPLITTER_RE: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(
        r#"(?m)(?P<tag>#[\w-]+)|(?P<url>https?://[^\s<>]+)|(?:(?:^|\s)(?P<colontags>:[\w-]+(?::[\w-]+)*:))"#,
    )
    .expect("compiling regex")
});

static WIKI_LINK_RE: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r"^(?:\.{0,2}/)*(?P<stem>[\w-]+)(?:#(?P<anchor>[^#\s]+))?$")
        .expect("compiling regex")
});

static SYNTAX_SET: LazyLock<SyntaxSet> = LazyLock::new(two_face::syntax::extra_newlines);

#[derive(Debug, Clone, Copy)]
enum Segment<'a> {
    Text(&'a str),
    Tag(&'a str),
    ColonTags(&'a str),
    Url(&'a str),
}

struct Splitter<'a> {
    text: &'a str,
    pos: usize,
    next: Option<(usize, usize, Segment<'a>)>,
}

impl<'a> Splitter<'a> {
    fn next_match(
        re: &regex::Regex,
        text: &'a str,
        start: usize,
    ) -> Option<(usize, usize, Segment<'a>)> {
        let caps = re.captures_at(text, start)?;
        if let Some(m) = caps.name("colontags") {
            Some((m.start(), m.end(), Segment::ColonTags(m.as_str())))
        } else {
            let m = caps.get(0).unwrap();
            if caps.name("tag").is_some() {
                Some((m.start(), m.end(), Segment::Tag(m.as_str())))
            } else {
                let trimmed = m.as_str().trim_end_matches(|c: char| {
                    matches!(c, '.' | ',' | ';' | ':' | '!' | '?' | ')' | ']')
                });
                let end = m.start() + trimmed.len();
                Some((m.start(), end, Segment::Url(trimmed)))
            }
        }
    }

    fn new(text: &'a str) -> Self {
        let next = Self::next_match(&SPLITTER_RE, text, 0);

        Self { text, pos: 0, next }
    }
}

impl<'a> Iterator for Splitter<'a> {
    type Item = Segment<'a>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.pos >= self.text.len() {
            return None;
        }

        match self.next {
            Some((start, end, segment)) => {
                if self.pos < start {
                    let text = &self.text[self.pos..start];
                    self.pos = start;
                    Some(Segment::Text(text))
                } else {
                    self.pos = end;
                    self.next = Self::next_match(&SPLITTER_RE, self.text, self.pos);
                    Some(segment)
                }
            }
            None => {
                let text = &self.text[self.pos..];
                self.pos = self.text.len();
                Some(Segment::Text(text))
            }
        }
    }
}

enum MdTag {
    Root,
    Paragraph,
    Heading(u8),
    BlockQuote,
    Admonition(BlockQuoteKind),
    CodeBlock(Option<String>),
    OrderedList,
    UnorderedList,
    ListItem,
    Emphasis,
    Strong,
    Strikethrough,
    WikiLink {
        stem: String,
        anchor: Option<String>,
    },
    ExternalLink(String),
    Table,
    TableHead,
    TableRow,
    TableHeadCell,
    TableBodyCell,
    Image {
        url: String,
        title: String,
    },
}

enum MdNode {
    Element(MdTag, Vec<MdNode>),
    /// Text that goes through `Splitter` for hashtag/URL detection.
    Text(String),
    /// Text rendered verbatim (inside code blocks, link labels).
    Plain(String),
    InlineCode(String),
    InlineMath(String),
    DisplayMath(String),
    RawHtml(String),
    SoftBreak,
    HardBreak,
    Rule,
    TaskListMarker(bool),
}

fn build_tree(parser: Parser) -> MdNode {
    let mut stack: Vec<(MdTag, Vec<MdNode>)> = vec![(MdTag::Root, Vec::new())];

    for event in parser {
        match event {
            Event::Start(tag) => {
                let md_tag = match tag {
                    CmarkTag::Paragraph => MdTag::Paragraph,
                    CmarkTag::Heading { level, .. } => MdTag::Heading(level as u8),
                    CmarkTag::BlockQuote(Some(kind)) => MdTag::Admonition(kind),
                    CmarkTag::BlockQuote(_) => MdTag::BlockQuote,
                    CmarkTag::CodeBlock(kind) => {
                        let lang = match kind {
                            CodeBlockKind::Fenced(lang) if !lang.is_empty() => {
                                Some(lang.to_string())
                            }
                            _ => None,
                        };
                        MdTag::CodeBlock(lang)
                    }
                    CmarkTag::List(Some(_)) => MdTag::OrderedList,
                    CmarkTag::List(None) => MdTag::UnorderedList,
                    CmarkTag::Item => MdTag::ListItem,
                    CmarkTag::Emphasis => MdTag::Emphasis,
                    CmarkTag::Strong => MdTag::Strong,
                    CmarkTag::Strikethrough => MdTag::Strikethrough,
                    CmarkTag::Link { dest_url, .. } => {
                        if let Some(caps) = WIKI_LINK_RE.captures(&dest_url) {
                            MdTag::WikiLink {
                                stem: caps["stem"].to_string(),
                                anchor: caps.name("anchor").map(|m| m.as_str().to_string()),
                            }
                        } else {
                            MdTag::ExternalLink(dest_url.to_string())
                        }
                    }
                    CmarkTag::Table(_) => MdTag::Table,
                    CmarkTag::TableHead => MdTag::TableHead,
                    CmarkTag::TableRow => MdTag::TableRow,
                    CmarkTag::TableCell => {
                        if stack
                            .iter()
                            .rev()
                            .any(|(t, _)| matches!(t, MdTag::TableHead))
                        {
                            MdTag::TableHeadCell
                        } else {
                            MdTag::TableBodyCell
                        }
                    }
                    CmarkTag::Image {
                        dest_url, title, ..
                    } => MdTag::Image {
                        url: dest_url.to_string(),
                        title: title.to_string(),
                    },
                    _ => MdTag::Root,
                };
                stack.push((md_tag, Vec::new()));
            }
            Event::End(_) => {
                let (tag, children) = stack.pop().unwrap();
                stack
                    .last_mut()
                    .unwrap()
                    .1
                    .push(MdNode::Element(tag, children));
            }
            Event::Text(t) => {
                let suppress_splitter = stack.iter().any(|(tag, _)| {
                    matches!(
                        tag,
                        MdTag::CodeBlock(_) | MdTag::WikiLink { .. } | MdTag::ExternalLink(_)
                    )
                });
                let node = if suppress_splitter {
                    MdNode::Plain(t.to_string())
                } else {
                    MdNode::Text(t.to_string())
                };
                stack.last_mut().unwrap().1.push(node);
            }
            Event::Code(c) => {
                stack
                    .last_mut()
                    .unwrap()
                    .1
                    .push(MdNode::InlineCode(c.to_string()));
            }
            Event::InlineMath(t) => {
                stack
                    .last_mut()
                    .unwrap()
                    .1
                    .push(MdNode::InlineMath(t.to_string()));
            }
            Event::DisplayMath(t) => {
                stack
                    .last_mut()
                    .unwrap()
                    .1
                    .push(MdNode::DisplayMath(t.to_string()));
            }
            Event::Html(h) | Event::InlineHtml(h) => {
                stack
                    .last_mut()
                    .unwrap()
                    .1
                    .push(MdNode::RawHtml(h.to_string()));
            }
            Event::SoftBreak => stack.last_mut().unwrap().1.push(MdNode::SoftBreak),
            Event::HardBreak => stack.last_mut().unwrap().1.push(MdNode::HardBreak),
            Event::Rule => stack.last_mut().unwrap().1.push(MdNode::Rule),
            Event::TaskListMarker(bool) => stack
                .last_mut()
                .unwrap()
                .1
                .push(MdNode::TaskListMarker(bool)),
            _ => {}
        }
    }

    let (_, children) = stack.pop().unwrap();
    MdNode::Element(MdTag::Root, children)
}

/// Modify tags and internal links and keep the rest untouched.
fn text_to_html(text: &str) -> Html {
    let splitter = Splitter::new(text);

    html! {
        @for part in splitter {
            @match part {
                Segment::Text(t) => { (t) },
                Segment::Tag(tag) => {
                    a href="#"
                        class="md-tag"
                        hx-post="/f/search"
                        hx-vals={ "{\"query\": \"" (tag) "\"}" }
                        hx-target="#search-list"
                        hx-on-htmx-after-request="document.querySelector('input[name=query]').value = this.getAttribute('data-tag')"
                        onclick="showList()"
                        data-tag=(tag)
                    {
                        (tag)
                    }
                },
                Segment::ColonTags(raw) => {
                    ":"
                    @for tag_name in raw.split(':').filter(|s| !s.is_empty()) {
                        a href="#"
                            class="md-tag"
                            hx-post="/f/search"
                            hx-vals={ "{\"query\": \"#" (tag_name) "\"}" }
                            hx-target="#search-list"
                            hx-on-htmx-after-request="document.querySelector('input[name=query]').value = this.getAttribute('data-tag')"
                            onclick="showList()"
                            data-tag={ "#" (tag_name) }
                        {
                            (tag_name)
                        }
                        ":"
                    }
                },
                Segment::Url(url) => {
                    a href=(url) { (url) span class="md-ext-icon" { "\u{2197}" } }
                },
            }
        }
    }
}

fn render_children(children: &[MdNode]) -> Html {
    html! {
        @for child in children {
            (render_node(child))
        }
    }
}

fn collect_text(nodes: &[MdNode]) -> String {
    let mut s = String::new();
    for node in nodes {
        match node {
            MdNode::Text(t)
            | MdNode::Plain(t)
            | MdNode::InlineCode(t)
            | MdNode::InlineMath(t)
            | MdNode::DisplayMath(t) => s.push_str(t),
            MdNode::Element(_, children) => s.push_str(&collect_text(children)),
            MdNode::SoftBreak | MdNode::HardBreak => s.push(' '),
            _ => {}
        }
    }
    s
}

/// Rewrite a notebook-root-relative target (typically an attachment path such as `media/marsh.jpg`)
/// to a root-relative URL, so it resolves identically from any `/note/{stem}` document.
/// Absolute/protocol-relative URLs, in-page fragments and queries, and explicit schemes (`https:`,
/// `mailto:`, `data:`, `tel:`, …) are left untouched.
fn resolve_url(url: &str) -> Cow<'_, str> {
    if url.starts_with('/') || url.starts_with('#') || url.starts_with('?') || has_scheme(url) {
        Cow::Borrowed(url)
    } else {
        Cow::Owned(format!("/{url}"))
    }
}

/// Does `url` begin with a scheme (`https:`, `mailto:`, …)? A colon only counts as a scheme
/// separator when it appears before any path, query, or fragment delimiter.
fn has_scheme(url: &str) -> bool {
    let Some(colon) = url.find(':') else {
        return false;
    };
    let cut = url.find(['/', '?', '#']).unwrap_or(url.len());
    colon < cut
        && url[..colon]
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
}

fn render_node(node: &MdNode) -> Html {
    match node {
        MdNode::Element(tag, children) => match tag {
            MdTag::Root => render_children(children),
            MdTag::Paragraph => html! { p { (render_children(children)) } },
            MdTag::Heading(level) => {
                let id = heading_anchor(&collect_text(children));
                let inner = render_children(children);
                match level {
                    1 => html! { h1 id=(id) { (inner) } },
                    2 => html! { h2 id=(id) { (inner) } },
                    3 => html! { h3 id=(id) { (inner) } },
                    4 => html! { h4 id=(id) { (inner) } },
                    5 => html! { h5 id=(id) { (inner) } },
                    _ => html! { h6 id=(id) { (inner) } },
                }
            }
            MdTag::BlockQuote => html! {
                blockquote { (render_children(children)) }
            },
            MdTag::Admonition(kind) => {
                let (modifier, label) = match kind {
                    BlockQuoteKind::Note => ("md-admonition--note", "Note"),
                    BlockQuoteKind::Tip => ("md-admonition--tip", "Tip"),
                    BlockQuoteKind::Important => ("md-admonition--important", "Important"),
                    BlockQuoteKind::Warning => ("md-admonition--warning", "Warning"),
                    BlockQuoteKind::Caution => ("md-admonition--caution", "Caution"),
                };
                let container_class = format!("md-admonition {modifier}");
                html! {
                    div class=(container_class) {
                        div class="md-admonition-title" { (label) }
                        div { (render_children(children)) }
                    }
                }
            }
            MdTag::CodeBlock(lang) => {
                let code = collect_text(children);

                if lang.as_deref() == Some("mermaid")
                    && let Some(diagram) = render_mermaid(&code)
                {
                    return diagram;
                }

                match highlight_code(&code, lang.as_deref()) {
                    Some(highlighted) => html! {
                        pre { code { (Html::from_already_escaped(highlighted)) } }
                    },
                    None => html! {
                        pre { code { (code) } }
                    },
                }
            }
            MdTag::OrderedList => html! { ol { (render_children(children)) } },
            MdTag::UnorderedList => html! { ul { (render_children(children)) } },
            MdTag::ListItem => html! { li { (render_children(children)) } },
            MdTag::Emphasis => html! { em { (render_children(children)) } },
            MdTag::Strong => html! { strong { (render_children(children)) } },
            MdTag::Strikethrough => html! { del { (render_children(children)) } },
            MdTag::WikiLink { stem, anchor } => {
                let push_url = match anchor {
                    Some(anchor) => format!("/note/{stem}#{anchor}"),
                    None => format!("/note/{stem}"),
                };
                html! {
                    a href="#" class="md-wikilink"
                        hx-get={ "/f/" (stem) }
                        hx-target="#note-content"
                        hx-push-url=(push_url)
                    { (render_children(children)) }
                }
            }
            MdTag::ExternalLink(url) => {
                let href = resolve_url(url);
                html! {
                    a href=(href) {
                        (render_children(children))
                        span class="md-ext-icon" { "\u{2197}\u{FE0E}" }
                    }
                }
            }
            MdTag::Table => {
                let mut head = html! {};
                let mut body_rows = Vec::new();
                for child in children {
                    if matches!(child, MdNode::Element(MdTag::TableHead, _)) {
                        head = render_node(child);
                    } else {
                        body_rows.push(child);
                    }
                }
                html! {
                    div class="md-table" {
                        table {
                            (head)
                            tbody {
                                @for row in body_rows { (render_node(row)) }
                            }
                        }
                    }
                }
            }
            MdTag::TableHead => html! {
                thead { tr { (render_children(children)) } }
            },
            MdTag::TableRow => html! { tr { (render_children(children)) } },
            MdTag::TableHeadCell => html! { th { (render_children(children)) } },
            MdTag::TableBodyCell => html! { td { (render_children(children)) } },
            MdTag::Image { url, title } => {
                let alt = collect_text(children);
                let title = if title.is_empty() {
                    None
                } else {
                    Some(title.as_str())
                };
                let url = resolve_url(url);
                html! { img src=(url) alt=(alt) title=[title]; }
            }
        },
        MdNode::Text(t) => text_to_html(t),
        MdNode::Plain(t) => html! { (t) },
        MdNode::InlineCode(c) => html! { code { (c) } },
        MdNode::InlineMath(src) => render_math(src, false),
        MdNode::DisplayMath(src) => render_math(src, true),
        MdNode::RawHtml(h) => Html::from_already_escaped(h.clone()),
        MdNode::SoftBreak => Html::from_already_escaped_const("\n"),
        MdNode::HardBreak => html! { br; },
        MdNode::Rule => html! { hr; },
        MdNode::TaskListMarker(true) => {
            html! { input aria-required="false" aria-invalid="false" type="checkbox" checked="true" aria-checked="true" disabled="true"; }
        }
        MdNode::TaskListMarker(false) => {
            html! { input aria-required="false" aria-invalid="false" type="checkbox" aria-checked="false" disabled="true"; }
        }
    }
}

/// Render a LaTeX expression (`$…$` or `$$…$$`) to a self-contained SVG.
fn render_math(source: &str, display: bool) -> Html {
    let key = {
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        source.hash(&mut hasher);
        (hasher.finish(), display)
    };

    if let Some(cached) = MATH_CACHE.lock().get(&key).cloned() {
        return cached.map_or_else(
            || math_fallback(source, display),
            Html::from_already_escaped,
        );
    }

    let rendered = math_html(source, display);
    MATH_CACHE.lock().insert(key, rendered.clone());

    rendered.map_or_else(
        || math_fallback(source, display),
        Html::from_already_escaped,
    )
}

/// Parse and lay out a LaTeX expression into wrapper markup. Returns `None` when the expression
/// fails to parse so the caller can show the source instead.
fn math_html(source: &str, display: bool) -> Option<String> {
    let nodes = ratex_parser::parse(source).ok()?;

    let style = if display {
        MathStyle::Display
    } else {
        MathStyle::Text
    };

    let layout_box = ratex_layout::layout(&nodes, &LayoutOptions::default().with_style(style));
    let list = ratex_layout::to_display_list(&layout_box);

    let options = SvgOptions {
        font_size: MATH_RENDER_EM,
        padding: MATH_PAD,
        stroke_width: 1.5,
        embed_glyphs: true,
        font_dir: String::new(),
    };
    let svg = svg_for_embedding(&ratex_svg::render_to_svg(&list, &options), source);

    // Distance from the baseline to the bottom of the SVG (`depth` plus the padding), converted
    // from render units into CSS `em`.
    let depth_em = (list.depth * MATH_RENDER_EM + MATH_PAD) / MATH_BODY_EM;

    Some(if display {
        format!(r#"<span class="md-math md-math--display">{svg}</span>"#)
    } else {
        format!(
            r#"<span class="md-math md-math--inline" style="vertical-align: -{depth_em:.3}em">{svg}</span>"#
        )
    })
}

/// Rewrite RaTeX's `<svg>` opening tag: size the diagram in CSS `em` for proper scaling, expose the
/// LaTeX through `aria-label` (glyphs are outline paths, so the SVG carries no selectable text),
/// and repaint the default black ink with `currentColor` so formulas follow the light/dark theme.
fn svg_for_embedding(raw: &str, source: &str) -> String {
    let Some(end) = raw.find('>') else {
        return raw.to_owned();
    };
    let open = &raw[..=end];
    let body = &raw[end + 1..];

    // Reuse RaTeX's viewBox so the `em` size stays in lockstep with the intrinsic (padded)
    // dimensions.
    let (view_w, view_h) = view_box_dims(open).unwrap_or((0.0, 0.0));
    let width = view_w / MATH_BODY_EM;
    let height = view_h / MATH_BODY_EM;

    let body = body.replace("rgba(0,0,0,1)", "currentColor");

    format!(
        r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {view_w} {view_h}" width="{width:.4}em" height="{height:.4}em" role="img" aria-label="{label}">{body}"#,
        label = escape_attr(source),
    )
}

/// Extract the `viewBox` width and height from an opening `<svg>` tag.
fn view_box_dims(open_tag: &str) -> Option<(f64, f64)> {
    let value = attr(open_tag, "viewBox")?;
    let mut parts = value.split_whitespace();
    let _min_x = parts.next()?;
    let _min_y = parts.next()?;
    let width = parts.next()?.parse().ok()?;
    let height = parts.next()?.parse().ok()?;
    Some((width, height))
}

/// Read the value of a double-quoted attribute from an opening tag.
fn attr<'a>(tag: &'a str, name: &str) -> Option<&'a str> {
    let key = format!("{name}=\"");
    let start = tag.find(&key)? + key.len();
    let rest = &tag[start..];
    let end = rest.find('"')?;
    Some(&rest[..end])
}

/// Fallback for LaTeX that fails to parse.
fn math_fallback(source: &str, display: bool) -> Html {
    let class = if display {
        "md-math md-math--display md-math--error"
    } else {
        "md-math md-math--inline md-math--error"
    };
    html! { span class=(class) { (source) } }
}

/// Escape a string for use in an HTML attribute value.
fn escape_attr(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}

fn highlight_code(source: &str, lang: Option<&str>) -> Option<String> {
    let lang = lang?;
    let syntax = SYNTAX_SET.find_syntax_by_token(lang)?;

    let mut generator = ClassedHTMLGenerator::new_with_class_style(
        syntax,
        &SYNTAX_SET,
        ClassStyle::SpacedPrefixed { prefix: "hl-" },
    );

    for line in syntect::util::LinesWithEndings::from(source) {
        generator
            .parse_html_for_line_which_includes_newline(line)
            .ok()?;
    }

    Some(generator.finalize())
}

/// Render a `mermaid` fenced block into a light and a dark SVG variant, toggled
/// by CSS (`.mermaid-light` / `.mermaid-dark`). Returns `None` if either variant
/// fails to render, so the caller can fall back to showing the source.
fn render_mermaid(source: &str) -> Option<Html> {
    let key = {
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        source.hash(&mut hasher);
        hasher.finish()
    };

    let (light, dark) = {
        if let Some(cached) = MERMAID_CACHE.lock().get(&key).cloned() {
            cached
        } else {
            let light = render_mermaid_svg(source, MermaidTheme::Light, key)?;
            let dark = render_mermaid_svg(source, MermaidTheme::Dark, key)?;
            MERMAID_CACHE
                .lock()
                .insert(key, (light.clone(), dark.clone()));
            (light, dark)
        }
    };

    Some(html! {
        div class="mermaid" {
            div class="mermaid-light" { (Html::from_already_escaped(light)) }
            div class="mermaid-dark" { (Html::from_already_escaped(dark)) }
        }
    })
}

/// Subset of weave's `app.css` design tokens needed to theme diagrams. `base` is
/// the Mermaid theme the variables layer on top of: `"base"` (light) gives a
/// clean light canvas, `"dark"` already darkens diagram families that don't read
/// every theme variable (sequence/er/gantt/...), so we only nudge them toward the
/// weave palette.
struct MermaidPalette {
    base: &'static str,
    bg: &'static str,
    surface: &'static str,
    surface_alt: &'static str,
    border: &'static str,
    fg: &'static str,
    muted: &'static str,
}

#[derive(Clone, Copy)]
enum MermaidTheme {
    Light,
    Dark,
}

impl MermaidTheme {
    fn id_suffix(self) -> &'static str {
        match self {
            MermaidTheme::Light => "light",
            MermaidTheme::Dark => "dark",
        }
    }

    fn palette(self) -> MermaidPalette {
        match self {
            MermaidTheme::Light => MermaidPalette {
                base: "base",
                bg: "#fefdfc",
                surface: "#f6f5f2",
                surface_alt: "#efedea",
                border: "#cccac6",
                fg: "#1d1a17",
                muted: "#7d7a75",
            },
            MermaidTheme::Dark => MermaidPalette {
                base: "dark",
                bg: "#0f0d0a",
                surface: "#1a1815",
                surface_alt: "#151311",
                border: "#302d2b",
                fg: "#eae7e4",
                muted: "#82807c",
            },
        }
    }

    /// Mermaid config mapping weave's design tokens onto `themeVariables` across
    /// diagram families (flowchart, sequence, class, state, er, ...), so diagrams
    /// match the surrounding UI in both modes. `fontFamily`/`fontSize` match the
    /// `.md` body (IBM Plex Sans, 15px) so diagram text is optically the same size
    /// as the prose; merman re-measures boxes for the family, so labels still fit.
    /// Box padding/sizing is trimmed from merman's roomy defaults.
    fn config(self) -> MermaidConfig {
        let p = self.palette();

        let mut variables = serde_json::Map::new();
        let mut set = |key: &str, value: &str| {
            variables.insert(key.to_owned(), serde_json::Value::String(value.to_owned()));
        };
        // Shared surfaces / text / lines.
        set("background", p.bg);
        set("primaryColor", p.surface);
        set("mainBkg", p.surface);
        set("secondBkg", p.surface_alt);
        set("secondaryColor", p.surface_alt);
        set("tertiaryColor", p.surface_alt);
        set("primaryBorderColor", p.border);
        set("nodeBorder", p.border);
        set("secondaryBorderColor", p.border);
        set("tertiaryBorderColor", p.border);
        set("clusterBkg", p.surface_alt);
        set("clusterBorder", p.border);
        set("primaryTextColor", p.fg);
        set("nodeTextColor", p.fg);
        set("textColor", p.fg);
        set("titleColor", p.fg);
        set("lineColor", p.muted);
        set("edgeLabelBackground", p.surface);
        // Sequence diagram specifics.
        set("actorBkg", p.surface);
        set("actorBorder", p.border);
        set("actorTextColor", p.fg);
        set("actorLineColor", p.muted);
        set("signalColor", p.muted);
        set("signalTextColor", p.fg);
        set("labelBoxBkgColor", p.surface_alt);
        set("labelBoxBorderColor", p.border);
        set("labelTextColor", p.fg);
        set("loopTextColor", p.fg);
        set("noteBkgColor", p.surface_alt);
        set("noteTextColor", p.fg);
        set("noteBorderColor", p.border);
        set("activationBkgColor", p.border);
        set("activationBorderColor", p.muted);
        set("sequenceNumberColor", p.bg);
        // ER diagram attribute rows.
        set("attributeBackgroundColorOdd", p.surface);
        set("attributeBackgroundColorEven", p.surface_alt);
        // Typography matched to the note body.
        set("fontFamily", "\"IBM Plex Sans\", system-ui, sans-serif");
        set("fontSize", "15px");

        MermaidConfig::from_value(serde_json::json!({
            "theme": p.base,
            // Mermaid 12 defaults diagrams to the `neo` look: shadowed, rounded nodes and banded
            // sequence actors. weave's flat surfaces and the sizing below are tuned for the
            // pre-Mermaid-12 `classic` look.
            "look": "classic",
            // merman's defaults are roomy; trim node padding and the fixed actor box size (width is
            // a minimum and still grows to fit long labels).
            "flowchart": { "padding": 10 },
            "sequence": { "width": 90, "height": 40, "boxMargin": 8 },
            "themeVariables": serde_json::Value::Object(variables),
        }))
    }
}

/// Render a single Mermaid diagram to SVG for one theme variant. The diagram id is baked into the
/// SVG element ids and must be unique per diagram on a page to avoid marker/clip-path collisions.
fn render_mermaid_svg(source: &str, theme: MermaidTheme, key: u64) -> Option<String> {
    let diagram_id = format!("mermaid-{key:x}-{}", theme.id_suffix());

    let renderer = Renderer::builder()
        .with_site_config(theme.config())
        .build()
        .ok()?;
    // merman's deterministic default pins the operation clock and local day to the Unix epoch, so
    // date-aware diagrams (a Gantt `today` marker) would render 1970. Prefer the ambient system
    // adapters, matching a browser-rendered diagram, and fall back to the deterministic policy when
    // the host cannot supply them.
    let renderer = match RuntimePolicy::try_native() {
        Ok(policy) => renderer.with_runtime_policy(policy),
        Err(err) => {
            tracing::warn!(%err, "mermaid: native runtime unavailable, using deterministic policy");
            renderer
        }
    };

    let mut request = SvgRequest::default();
    request.options.diagram_id = Some(diagram_id);

    let output = renderer
        .render(RenderRequest::svg(source, OperationControl::new(), request))
        .ok()?;

    let RenderOutput::Svg(Some(svg)) = output else {
        return None;
    };

    Some(harmonize_colors(fit_svg(svg.svg()), theme))
}

/// Replace the few light defaults merman hardcodes regardless of `themeVariables`
/// (sequence actor boxes `#eaeaea`/`#666`, and entity/node fills that stay light
/// in dark mode) with the variant palette, so no diagram family shows a glaring
/// light box against a dark note.
fn harmonize_colors(svg: String, theme: MermaidTheme) -> String {
    let p = theme.palette();

    let mut svg = svg
        .replace("fill=\"#eaeaea\"", &format!("fill=\"{}\"", p.surface))
        .replace("fill:#eaeaea", &format!("fill:{}", p.surface))
        .replace("stroke=\"#666\"", &format!("stroke=\"{}\"", p.border));

    if matches!(theme, MermaidTheme::Dark) {
        svg = svg
            .replace("fill=\"white\"", &format!("fill=\"{}\"", p.surface))
            .replace("fill=\"#ECECFF\"", &format!("fill=\"{}\"", p.surface));
    }

    svg
}

/// Rewrite the root `<svg>` so it renders at its native pixel size instead of
/// scaling to the container width. Mermaid emits `width="100%"` plus a
/// `max-width` cap, which downscales wide diagrams and shrinks their text below
/// the surrounding prose. Pinning the width keeps text at the configured size;
/// the `.mermaid` container scrolls horizontally when a diagram is too wide.
/// The root carries no `background-color` (merman only emits one when a root
/// background is requested, which weave does not), so the diagram inherits the
/// note surface. Only the opening tag is touched, so `foreignObject` `max-width`
/// label caps are left intact.
fn fit_svg(svg: &str) -> String {
    let Some(end) = svg.find('>') else {
        return svg.to_owned();
    };
    let (open_tag, rest) = svg.split_at(end);

    let open_tag = open_tag
        .replace(" width=\"100%\"", "")
        .replace("max-width:", "width:");

    format!("{open_tag}{rest}")
}

/// Markdown extensions weave enables: GitHub tables, strikethrough and
/// autolinks, smart punctuation, and `$…$` / `$$…$$` math.
fn parser_options() -> Options {
    Options::ENABLE_TABLES
        | Options::ENABLE_STRIKETHROUGH
        | Options::ENABLE_SMART_PUNCTUATION
        | Options::ENABLE_GFM
        | Options::ENABLE_MATH
        | Options::ENABLE_TASKLISTS
}

pub fn markdown_to_html(source: &str) -> Html {
    let parser = Parser::new_ext(source, parser_options());

    let tree = build_tree(parser);

    render_node(&tree)
}

#[derive(Debug, Clone)]
pub struct Heading {
    pub level: u8,
    pub text: String,
    pub anchor: String,
}

/// Convert heading plain text to a URL-safe anchor string.
pub fn heading_anchor(text: &str) -> String {
    let mut anchor = String::with_capacity(text.len());
    for ch in text.chars() {
        if ch.is_alphanumeric() {
            anchor.push(ch.to_ascii_lowercase());
        } else if !anchor.ends_with('-') {
            anchor.push('-');
        }
    }
    anchor.trim_end_matches('-').to_owned()
}

/// Parse markdown once; return rendered HTML and extracted headings together.
pub fn markdown_to_html_with_headings(source: &str) -> (Html, Vec<Heading>) {
    let parser = Parser::new_ext(source, parser_options());
    let tree = build_tree(parser);
    let headings = collect_headings_from_tree(&tree);
    let html = render_node(&tree);
    (html, headings)
}

fn collect_headings_from_tree(node: &MdNode) -> Vec<Heading> {
    let mut out = Vec::new();
    collect_headings_inner(node, &mut out);
    out
}

fn collect_headings_inner(node: &MdNode, out: &mut Vec<Heading>) {
    match node {
        MdNode::Element(MdTag::Heading(level), children) => {
            let text = collect_text(children);
            let anchor = heading_anchor(&text);
            out.push(Heading {
                level: *level,
                text,
                anchor,
            });
        }
        MdNode::Element(_, children) => {
            for child in children {
                collect_headings_inner(child, out);
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wiki_stem(url: &str) -> Option<String> {
        WIKI_LINK_RE
            .captures(url)
            .map(|caps| caps["stem"].to_string())
    }

    #[test]
    fn test_wiki_link_bare_stem() {
        assert_eq!(wiki_stem("65bs"), Some("65bs".into()));
    }

    #[test]
    fn test_wiki_link_relative_parent() {
        assert_eq!(wiki_stem("../65bs"), Some("65bs".into()));
    }

    #[test]
    fn test_wiki_link_relative_current() {
        assert_eq!(wiki_stem("./65bs"), Some("65bs".into()));
    }

    #[test]
    fn test_wiki_link_relative_deep() {
        assert_eq!(wiki_stem("../../abc123"), Some("abc123".into()));
    }

    #[test]
    fn test_wiki_link_rejects_url() {
        assert_eq!(wiki_stem("https://example.com"), None);
        assert_eq!(wiki_stem("http://example.com/foo"), None);
    }

    #[test]
    fn test_wiki_link_rejects_extension() {
        assert_eq!(wiki_stem("file.txt"), None);
    }

    #[test]
    fn test_wiki_link_with_hyphens() {
        assert_eq!(wiki_stem("my-note"), Some("my-note".into()));
        assert_eq!(wiki_stem("a-b-c"), Some("a-b-c".into()));
        assert_eq!(wiki_stem("../my-note"), Some("my-note".into()));
    }

    #[test]
    fn test_render_wiki_link_with_hyphens() {
        let html = markdown_to_html("[note](my-note)").into_string();
        assert!(html.contains(r#"hx-get="/f/my-note""#), "{html}");
        assert!(html.contains(r#"hx-push-url="/note/my-note""#), "{html}");
        assert!(html.contains("note"));
    }

    #[test]
    fn test_render_bare_wiki_link() {
        let html = markdown_to_html("[note](abc1)").into_string();
        assert!(html.contains(r#"hx-get="/f/abc1""#), "{html}");
        assert!(html.contains(r#"hx-push-url="/note/abc1""#), "{html}");
        assert!(html.contains("note"));
    }

    #[test]
    fn test_render_relative_wiki_link() {
        let html = markdown_to_html("[weave](../65bs)").into_string();
        assert!(html.contains(r#"hx-get="/f/65bs""#), "{html}");
        assert!(html.contains(r#"hx-push-url="/note/65bs""#), "{html}");
        assert!(html.contains("weave"));
    }

    #[test]
    fn test_render_wiki_link_with_heading_anchor() {
        let html = markdown_to_html("[jump](my-note#some-heading)").into_string();
        assert!(html.contains(r#"hx-get="/f/my-note""#), "{html}");
        assert!(
            html.contains(r#"hx-push-url="/note/my-note#some-heading""#),
            "{html}"
        );
        assert!(html.contains("jump"));
        assert!(!html.contains("md-ext-icon"), "{html}");
    }

    #[test]
    fn test_render_wiki_link_anchor_with_relative_prefix() {
        let html = markdown_to_html("[jump](../65bs#intro)").into_string();
        assert!(html.contains(r#"hx-get="/f/65bs""#), "{html}");
        assert!(html.contains(r#"hx-push-url="/note/65bs#intro""#), "{html}");
    }

    #[test]
    fn test_render_external_link_is_not_wikilink() {
        let html = markdown_to_html("[site](https://example.com)").into_string();
        assert!(html.contains(r#"href="https://example.com""#), "{html}");
        assert!(!html.contains("hx-get"), "{html}");
    }

    #[test]
    fn test_render_attachment_link_is_root_relative() {
        let html = markdown_to_html("[Link](media/marsh.jpg)").into_string();
        assert!(html.contains(r#"href="/media/marsh.jpg""#), "{html}");
    }

    #[test]
    fn test_render_nested_attachment_link() {
        let html = markdown_to_html("[doc](media/sub/a.pdf)").into_string();
        assert!(html.contains(r#"href="/media/sub/a.pdf""#), "{html}");
    }

    #[test]
    fn test_render_attachment_image_is_root_relative() {
        let html = markdown_to_html("![Inline](media/marsh.jpg)").into_string();
        assert!(html.contains(r#"src="/media/marsh.jpg""#), "{html}");
    }

    #[test]
    fn test_render_link_preserves_fragment_and_scheme() {
        let anchor = markdown_to_html("[jump](#heading)").into_string();
        assert!(anchor.contains(r##"href="#heading""##), "{anchor}");
        assert!(!anchor.contains(r#"href="/#heading""#), "{anchor}");

        let mail = markdown_to_html("[mail](mailto:a@b.example)").into_string();
        assert!(mail.contains(r#"href="mailto:a@b.example""#), "{mail}");
    }

    #[test]
    fn test_external_link_with_url_label_has_single_icon() {
        let html = markdown_to_html("[http://localhost:8000](http://localhost:8000)").into_string();
        assert_eq!(html.matches("md-ext-icon").count(), 1, "{html}");
        assert_eq!(html.matches("<a ").count(), 1, "{html}");
    }

    #[test]
    fn test_autolink_strips_trailing_period() {
        let html = markdown_to_html("see https://example.com.").into_string();
        assert!(html.contains(r#"href="https://example.com""#), "{html}");
        assert!(html.contains("</a>."), "{html}");
    }

    #[test]
    fn test_hashtag_calls_show_list() {
        let html = markdown_to_html("hello #topic world").into_string();
        assert!(html.contains(r#"onclick="showList()""#), "{html}");
        assert!(!html.contains("showSidebar"), "{html}");
    }

    #[test]
    fn test_hashtag_targets_search_list() {
        let html = markdown_to_html("see #topic").into_string();
        assert!(html.contains(r##"hx-target="#search-list""##), "{html}");
        assert!(html.contains(r#"hx-post="/f/search""#), "{html}");
    }

    #[test]
    fn test_colon_tags_call_show_list() {
        let html = markdown_to_html("status :draft:review:").into_string();
        assert!(html.contains(r#"onclick="showList()""#), "{html}");
        assert!(!html.contains("showSidebar"), "{html}");
    }

    #[test]
    fn test_wiki_link_has_push_url() {
        let html = markdown_to_html("[my note](abc1)").into_string();
        assert!(html.contains(r#"hx-push-url="/note/abc1""#), "{html}");
        assert!(html.contains(r##"hx-target="#note-content""##), "{html}");
    }

    #[test]
    fn test_wiki_link_no_sidebar_call() {
        let html = markdown_to_html("[link](abc1)").into_string();
        assert!(!html.contains("showSidebar"), "{html}");
        assert!(!html.contains("showList"), "{html}");
        assert!(!html.contains("goBack"), "{html}");
    }

    #[test]
    fn test_heading_anchor_basic() {
        assert_eq!(heading_anchor("Hello World"), "hello-world");
    }

    #[test]
    fn test_heading_anchor_deduplicates_hyphens() {
        assert_eq!(heading_anchor("Foo  Bar"), "foo-bar");
        assert_eq!(heading_anchor("A - B"), "a-b");
    }

    #[test]
    fn test_heading_anchor_trims_trailing_hyphen() {
        assert_eq!(heading_anchor("Hello!"), "hello");
    }

    #[test]
    fn test_heading_anchor_alphanumeric() {
        assert_eq!(heading_anchor("Step 1: Setup"), "step-1-setup");
    }

    #[test]
    fn test_markdown_to_html_with_headings_extracts_headings() {
        let src = "# First\n\nBody.\n\n## Second\n\nMore body.";
        let (html, headings) = markdown_to_html_with_headings(src);
        assert_eq!(headings.len(), 2);
        assert_eq!(headings[0].level, 1);
        assert_eq!(headings[0].text, "First");
        assert_eq!(headings[0].anchor, "first");
        assert_eq!(headings[1].level, 2);
        assert_eq!(headings[1].text, "Second");
        assert_eq!(headings[1].anchor, "second");
        let html_str = html.into_string();
        assert!(html_str.contains(r#"id="first""#), "{html_str}");
        assert!(html_str.contains(r#"id="second""#), "{html_str}");
    }

    #[test]
    fn test_markdown_to_html_with_headings_empty() {
        let src = "Just a paragraph.";
        let (_, headings) = markdown_to_html_with_headings(src);
        assert!(headings.is_empty());
    }

    #[test]
    fn test_mermaid_renders_light_and_dark_svg() {
        let src = "```mermaid\nflowchart TD\n  A[Start] --> B[Done]\n```";
        let html = markdown_to_html(src).into_string();
        assert!(html.contains(r#"class="mermaid""#), "{html}");
        assert!(html.contains(r#"class="mermaid-light""#), "{html}");
        assert!(html.contains(r#"class="mermaid-dark""#), "{html}");
        assert_eq!(html.matches("<svg").count(), 2, "{html}");
        assert!(!html.contains("<pre>"), "{html}");
    }

    #[test]
    fn test_mermaid_invalid_falls_back_to_code_block() {
        let src = "```mermaid\nnot a real diagram @#$%\n```";
        let html = markdown_to_html(src).into_string();
        assert!(!html.contains("<svg"), "{html}");
        assert!(html.contains("<pre>"), "{html}");
    }

    /// merman hardcodes a few light defaults in diagram families that don't read
    /// every theme variable (sequence actors, er entities, ...). Guard that the
    /// dark variant has none of them, so nothing glares against a dark note.
    #[test]
    fn test_mermaid_dark_variant_has_no_light_fills() {
        let diagrams = [
            "```mermaid\nsequenceDiagram\n participant A as Editor\n participant W as File watcher\n A->>W: PUT\n Note over A,W: hi\n W-->>A: ok\n```",
            "```mermaid\nerDiagram\n NOTE ||--o{ TAG : has\n NOTE{string title PK}\n```",
            "```mermaid\nstateDiagram-v2\n [*]-->Read\n Read-->Edit\n Edit-->[*]\n```",
        ];
        for src in diagrams {
            let html = markdown_to_html(src).into_string();
            // Html is light variant then dark variant; the dark SVG follows the
            // `mermaid-dark` class.
            let (_, dark) = html
                .split_once("mermaid-dark")
                .expect("dark variant present");
            for bad in ["#eaeaea", "fill=\"white\"", "#ECECFF", "#fff5ad"] {
                assert!(
                    !dark.contains(bad),
                    "dark variant still contains {bad}: {dark}"
                );
            }
        }
    }

    #[test]
    fn test_inline_math_renders_svg() {
        let src = r"The transfer function is $H(s) = \frac{1}{1 + sRC}$.";
        let html = markdown_to_html(src).into_string();
        assert!(html.contains("md-math--inline"), "{html}");
        assert!(html.contains("<svg"), "{html}");
        assert!(html.contains("currentColor"), "{html}");
        assert!(
            html.contains(r#"aria-label="H(s) = \frac{1}{1 + sRC}""#),
            "{html}"
        );
    }

    #[test]
    fn test_display_math_renders_svg() {
        let src = "$$\nX(f) = \\int_{-\\infty}^{\\infty} x(t)\\, e^{-j 2 \\pi f t}\\, dt\n$$";
        let html = markdown_to_html(src).into_string();
        assert!(html.contains("md-math--display"), "{html}");
        assert!(html.contains("<svg"), "{html}");
        assert!(html.contains("currentColor"), "{html}");
    }

    #[test]
    fn test_math_inside_fenced_code_is_literal() {
        let html = markdown_to_html("```\n$x + y$\n```").into_string();
        assert!(!html.contains("<svg"), "{html}");
        assert!(html.contains("<pre>"), "{html}");
        assert!(html.contains("$x + y$"), "{html}");
    }

    #[test]
    fn test_math_inside_inline_code_is_literal() {
        let html = markdown_to_html("use `$x$` here").into_string();
        assert!(!html.contains("<svg"), "{html}");
        assert!(html.contains("<code>$x$</code>"), "{html}");
    }

    /// The `$…$` extension must not eat currency amounts separated by words; a
    /// span with leading/trailing whitespace is not math.
    #[test]
    fn test_currency_is_not_math() {
        let html = markdown_to_html("costs $5 to $10 today").into_string();
        assert!(!html.contains("md-math"), "{html}");
    }

    #[test]
    fn test_undefined_command_falls_back_to_source() {
        let html = markdown_to_html(r"$\undefinedx$").into_string();
        assert!(html.contains("md-math--error"), "{html}");
        assert!(!html.contains("<svg"), "{html}");
        assert!(html.contains(r"\undefinedx"), "{html}");
    }
}
