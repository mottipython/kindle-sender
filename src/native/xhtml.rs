//! Turns tag-soup HTML (a MOBI text blob, an .html file) into well-formed XHTML
//! body fragments, optionally split into several parts at page breaks.

use std::collections::HashMap;

use html5ever::parse_document;
use html5ever::tendril::TendrilSink;
use markup5ever_rcdom::{Handle, NodeData, RcDom};

use super::epub_writer::esc;

/// Marker the MOBI reader leaves where a page break was: html5ever would nest
/// content inside a self-closed unknown element, a void `<hr>` cannot nest.
pub const PAGEBREAK_CLASS: &str = "ks-pagebreak";

pub enum Hook {
    /// Apply the default attribute policy.
    Pass,
    Drop,
    Set(String, String),
}

pub trait Hooks {
    fn attr(&mut self, tag: &str, name: &str, value: &str) -> Hook;
}

pub struct Parsed {
    pub parts: Vec<String>,
    /// First heading text in each part.
    pub titles: Vec<Option<String>>,
    /// Element id -> index into `parts`.
    pub anchors: HashMap<String, usize>,
}

const ALLOWED_TAGS: &[&str] = &[
    "a",
    "abbr",
    "b",
    "bdo",
    "big",
    "blockquote",
    "br",
    "caption",
    "cite",
    "code",
    "col",
    "colgroup",
    "dd",
    "del",
    "dfn",
    "div",
    "dl",
    "dt",
    "em",
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
    "hr",
    "i",
    "img",
    "ins",
    "kbd",
    "li",
    "ol",
    "p",
    "pre",
    "q",
    "s",
    "samp",
    "small",
    "span",
    "strike",
    "strong",
    "sub",
    "sup",
    "table",
    "tbody",
    "td",
    "tfoot",
    "th",
    "thead",
    "tr",
    "tt",
    "u",
    "ul",
    "var",
];
const VOID_TAGS: &[&str] = &["br", "hr", "img", "col"];
const SKIP_TAGS: &[&str] = &[
    "script", "style", "head", "meta", "link", "title", "noscript", "template",
];

struct OpenTag {
    tag: String,
    html: String,
    without_id: String,
    ids: Vec<String>,
    /// Where `html` starts in the current part.
    at: usize,
}

struct Ser<'a> {
    hooks: &'a mut dyn Hooks,
    parts: Vec<String>,
    titles: Vec<Option<String>>,
    cur: String,
    cur_title: Option<String>,
    stack: Vec<OpenTag>,
    anchors: HashMap<String, usize>,
    pending_anchors: Vec<(Vec<String>, String)>,
    depth: usize,
}

/// Real books never nest this deep; past it, elements are flattened so hostile
/// input cannot overflow the stack.
const MAX_DEPTH: usize = 200;

pub fn tidy(html: &str, hooks: &mut dyn Hooks) -> Parsed {
    let dom = parse_document(RcDom::default(), Default::default()).one(html);
    let mut ser = Ser {
        hooks,
        parts: Vec::new(),
        titles: Vec::new(),
        cur: String::new(),
        cur_title: None,
        stack: Vec::new(),
        anchors: HashMap::new(),
        pending_anchors: Vec::new(),
        depth: 0,
    };
    ser.walk(&dom.document);
    ser.finish_part();

    // Drop parts with nothing readable in them and renumber the anchors.
    let mut remap = Vec::new();
    let mut parts = Vec::new();
    let mut titles = Vec::new();
    for (i, p) in ser.parts.into_iter().enumerate() {
        if has_content(&p) {
            remap.push(Some(parts.len()));
            parts.push(p);
            titles.push(ser.titles[i].clone());
        } else {
            remap.push(None);
        }
    }
    let mut anchors: HashMap<String, usize> = ser
        .anchors
        .into_iter()
        .filter_map(|(k, v)| remap.get(v).copied().flatten().map(|nv| (k, nv)))
        .collect();
    if !ser.pending_anchors.is_empty() && !parts.is_empty() {
        let last_idx = parts.len() - 1;
        for (ids, html) in ser.pending_anchors {
            parts[last_idx].push_str(&html);
            for id in ids {
                anchors.insert(id, last_idx);
            }
        }
    }
    Parsed { parts, titles, anchors }
}

fn has_content(part: &str) -> bool {
    if part.contains("<img") || part.contains("<hr") {
        return true;
    }
    let mut in_tag = false;
    for c in part.chars() {
        match c {
            '<' => in_tag = true,
            '>' => in_tag = false,
            c if !in_tag && !c.is_whitespace() => return true,
            _ => {}
        }
    }
    false
}

fn text_of(node: &Handle, out: &mut String) {
    // Iterative: the tree can be deeper than the stack allows.
    let mut todo = vec![node.clone()];
    while let Some(n) = todo.pop() {
        match &n.data {
            NodeData::Text { contents } => out.push_str(&contents.borrow()),
            _ => todo.extend(n.children.borrow().iter().rev().cloned()),
        }
    }
}

impl Ser<'_> {
    fn flush_pending_anchors(&mut self) {
        let part_idx = self.parts.len();
        for (ids, html) in self.pending_anchors.drain(..) {
            self.cur.push_str(&html);
            for id in ids {
                self.anchors.insert(id, part_idx);
            }
        }
    }

    fn finish_part(&mut self) {
        let mut part = std::mem::take(&mut self.cur);
        for open in self.stack.iter().rev() {
            part.push_str(&format!("</{}>", open.tag));
        }
        self.parts.push(part);
        self.titles.push(self.cur_title.take());
    }

    fn page_break(&mut self) {
        // An open element's id belongs to the part where its content starts, and only there.
        for open in self.stack.iter_mut().rev().filter(|o| !o.ids.is_empty()) {
            if has_content(&self.cur[open.at..]) {
                open.html.clone_from(&open.without_id);
                open.ids.clear();
            } else {
                self.cur
                    .replace_range(open.at..open.at + open.html.len(), &open.without_id);
                for id in &open.ids {
                    self.anchors.insert(id.clone(), self.parts.len() + 1);
                }
            }
        }
        self.finish_part();
        for open in &mut self.stack {
            open.at = self.cur.len();
            self.cur.push_str(&open.html);
        }
    }

    fn walk(&mut self, node: &Handle) {
        match &node.data {
            NodeData::Text { contents } => {
                let text = contents.borrow();
                if !text.trim().is_empty() {
                    self.flush_pending_anchors();
                }
                self.cur.push_str(&esc(&text));
            }
            NodeData::Element { name, attrs, .. } => {
                let tag: &str = &name.local;
                if SKIP_TAGS.contains(&tag) {
                    return;
                }
                if tag == "mbp:pagebreak"
                    || (tag == "hr"
                        && attrs
                            .borrow()
                            .iter()
                            .any(|a| &*a.name.local == "class" && &*a.value == PAGEBREAK_CLASS))
                {
                    self.page_break();
                    return;
                }
                let tag = if tag == "center" { "div" } else { tag };
                if !ALLOWED_TAGS.contains(&tag) {
                    self.walk_children(node);
                    return;
                }

                let mut out_attrs: Vec<(String, String)> = Vec::new();
                for a in attrs.borrow().iter() {
                    let an: &str = &a.name.local;
                    let value: &str = &a.value;
                    let (n, v) = match self.hooks.attr(tag, an, value) {
                        Hook::Drop => continue,
                        Hook::Set(n, v) => (n, v),
                        Hook::Pass => match (tag, an) {
                            (_, "id") | (_, "class") | (_, "title") => (an.to_string(), value.to_string()),
                            ("a", "name") => ("id".to_string(), value.to_string()),
                            ("a", "href") | ("img", "src") | ("img", "alt") => (an.to_string(), value.to_string()),
                            ("td" | "th", "colspan" | "rowspan") | ("ol", "start") => {
                                (an.to_string(), value.to_string())
                            }
                            _ => continue,
                        },
                    };
                    if !out_attrs.iter().any(|(k, _)| *k == n) {
                        out_attrs.push((n, v));
                    }
                }

                if tag == "img" {
                    if !out_attrs.iter().any(|(k, _)| k == "src") {
                        return;
                    }
                    if !out_attrs.iter().any(|(k, _)| k == "alt") {
                        out_attrs.push(("alt".to_string(), String::new()));
                    }
                    self.flush_pending_anchors();
                }
                if tag == "hr" {
                    self.flush_pending_anchors();
                }
                if tag == "a" && !out_attrs.iter().any(|(k, _)| k == "href" || k == "id") {
                    self.walk_children(node);
                    return;
                }

                let ids: Vec<String> = out_attrs
                    .iter()
                    .filter(|(k, _)| k == "id")
                    .map(|(_, v)| v.clone())
                    .collect();

                let mut open = format!("<{}", tag);
                let mut without_id = open.clone();
                for (k, v) in &out_attrs {
                    let attr = format!(" {}=\"{}\"", k, esc(v));
                    open.push_str(&attr);
                    if k != "id" {
                        without_id.push_str(&attr);
                    }
                }

                let part = self.parts.len();
                for id in &ids {
                    self.anchors.insert(id.clone(), part);
                }

                if VOID_TAGS.contains(&tag) {
                    open.push_str("/>");
                    self.cur.push_str(&open);
                    return;
                }
                open.push('>');
                without_id.push('>');

                let is_anchor_only = tag == "a" && !out_attrs.iter().any(|(k, _)| k == "href") && !ids.is_empty();
                if !is_anchor_only {
                    self.flush_pending_anchors();
                }
                let start_pos = self.cur.len();
                self.cur.push_str(&open);

                if self.cur_title.is_none() && matches!(tag, "h1" | "h2" | "h3") {
                    let mut t = String::new();
                    text_of(node, &mut t);
                    let t = t.split_whitespace().collect::<Vec<_>>().join(" ");
                    if !t.is_empty() {
                        self.cur_title = Some(t);
                    }
                }

                self.stack.push(OpenTag {
                    tag: tag.to_string(),
                    html: open,
                    without_id,
                    ids: ids.clone(),
                    at: start_pos,
                });
                self.walk_children(node);
                self.stack.pop();
                self.cur.push_str(&format!("</{}>", tag));

                if is_anchor_only && self.parts.len() == part && !has_content(&self.cur[start_pos..]) {
                    // Defer empty anchors before headings/pagebreaks so they land in the next chapter.
                    let html = self.cur.split_off(start_pos);
                    for id in &ids {
                        self.anchors.remove(id);
                    }
                    self.pending_anchors.push((ids, html));
                }
            }
            _ => self.walk_children(node),
        }
    }

    fn walk_children(&mut self, node: &Handle) {
        if self.depth >= MAX_DEPTH {
            // Too deep: keep the text, drop the structure.
            let mut t = String::new();
            text_of(node, &mut t);
            self.cur.push_str(&esc(&t));
            return;
        }
        self.depth += 1;
        let kids: Vec<Handle> = node.children.borrow().clone();
        for c in &kids {
            self.walk(c);
        }
        self.depth -= 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native::fix_links;

    struct NoopHooks;
    impl Hooks for NoopHooks {
        fn attr(&mut self, _tag: &str, _name: &str, _value: &str) -> Hook {
            Hook::Pass
        }
    }

    fn parsed(body: &str) -> Parsed {
        tidy(&format!("<html><body>{body}</body></html>"), &mut NoopHooks)
    }

    #[test]
    fn an_id_stays_with_the_start_of_its_content() {
        let brk = format!("<hr class=\"{PAGEBREAK_CLASS}\"/>");
        for tag in ["div", "a"] {
            let leading = tidy(&format!("<p>One</p><{tag} id=\"x\">{brk}Two</{tag}>"), &mut NoopHooks);
            assert_eq!(leading.anchors.get("x"), Some(&1), "{tag}");
            assert_eq!(
                leading.parts.concat().matches("id=\"x\"").count(),
                1,
                "{:?}",
                leading.parts
            );
            assert!(leading.parts[1].contains("id=\"x\""), "{:?}", leading.parts);

            let first = tidy(&format!("<{tag} id=\"x\">{brk}Two</{tag}>"), &mut NoopHooks);
            assert_eq!(first.anchors.get("x"), Some(&0), "{tag}");

            let middle = tidy(&format!("<{tag} id=\"x\">One{brk}Two</{tag}>"), &mut NoopHooks);
            assert_eq!(middle.anchors.get("x"), Some(&0), "{tag}");
            assert_eq!(
                middle.parts.concat().matches("id=\"x\"").count(),
                1,
                "{:?}",
                middle.parts
            );
        }
    }

    #[test]
    fn an_anchor_may_hold_a_page_break() {
        let long = "word ".repeat(50);
        let p = parsed(&format!(
            "<p>{long}</p><a id=\"one\">é<hr class=\"ks-pagebreak\"/>two</a>"
        ));
        assert_eq!(p.parts.len(), 2);
        assert_eq!(p.anchors["one"], 0);
    }

    #[test]
    fn a_wrapper_id_points_at_its_first_chapter() {
        let p = parsed("<div id=\"all\"><p>a</p><hr class=\"ks-pagebreak\"/><p>b</p></div>");
        assert_eq!(p.parts.len(), 2);
        assert_eq!(p.anchors["all"], 0);
    }

    #[test]
    fn test_dropped_empty_part_does_not_leave_dangling_anchor() {
        let html = "<html><body>\
            <p><a href=\"#ch2\">go</a></p>\
            <hr class=\"ks-pagebreak\"/>\
            <a id=\"ch2\"></a>\
            <hr class=\"ks-pagebreak\"/>\
            <h1>Ch2</h1><p>text</p>\
            </body></html>";
        let mut hooks = NoopHooks;
        let mut parsed = tidy(html, &mut hooks);
        let files: Vec<String> = (0..parsed.parts.len())
            .map(|i| format!("chapter{}.xhtml", i + 1))
            .collect();
        fix_links(&mut parsed.parts, &files, &parsed.anchors);
        assert!(parsed.parts[0].contains("chapter2.xhtml#ch2"), "{}", parsed.parts[0]);
        assert!(parsed.parts[1].contains("id=\"ch2\""), "{}", parsed.parts[1]);
    }
}
