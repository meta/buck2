/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

//! The part of Markdown that retrace's own documents are written in, read into blocks and drawn.
//!
//! What is read: headings, paragraphs, lists, code blocks (fenced or indented), tables, and
//! within a line strong and emphasized text, code and links. Anything else is drawn as the text
//! it is, so a document that uses more than this still reads; `help_menu`'s tests hold the
//! documents the program carries to this part.
//!
//! Within a line, a mark that marks nothing is text too:
//!
//! - Strong text stands between two stars and two stars, and emphasized text between one and
//!   one. A mark is one star or two that stand apart from other stars: three or more together
//!   are text. Whether a mark can open a run or end one goes by what stands beside it, as
//!   Markdown has it: see `opens`. A run is opened only where a mark of as many stars ends
//!   it, and until that mark every other star is text.
//! - Code stands between backticks, and ends where as many backticks stand together as opened
//!   it. Backticks that nothing ends are text.

use eframe::egui;

/// How a run of text within a line is drawn.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Look {
    Plain,
    Strong,
    Emphasis,
    Code,
}

/// A run of text within a line.
#[derive(Clone, Debug, PartialEq)]
pub struct Span {
    pub text: String,
    pub look: Look,
    /// Where the text leads, when it is a link.
    pub link: Option<String>,
}

/// One block of a document.
#[derive(Clone, Debug, PartialEq)]
pub enum Block {
    /// A heading and its level, 1 for the document's title.
    Heading(u8, Vec<Span>),
    Paragraph(Vec<Span>),
    /// A list's items. `numbered` lists count from 1.
    List {
        numbered: bool,
        items: Vec<Vec<Span>>,
    },
    Code(String),
    /// A table's rows of cells. The first row is its heading row.
    Table(Vec<Vec<Vec<Span>>>),
}

/// The text of `line` after its heading marks, and the heading's level.
fn heading(line: &str) -> Option<(u8, &str)> {
    let level = line.bytes().take_while(|&b| b == b'#').count();
    let text = line[level..].strip_prefix(' ')?;
    (1..=4).contains(&level).then(|| (level as u8, text.trim()))
}

/// The text of `line` after its list mark, and whether the mark is a number.
fn item(line: &str) -> Option<(bool, &str)> {
    if let Some(text) = line.strip_prefix("- ").or_else(|| line.strip_prefix("* ")) {
        return Some((false, text));
    }
    let digits = line.bytes().take_while(u8::is_ascii_digit).count();
    let text = line[digits..].strip_prefix(". ")?;
    (digits > 0).then_some((true, text))
}

/// Whether `line` is the row of dashes under a table's heading row.
fn rule(line: &str) -> bool {
    line.contains('-') && line.chars().all(|c| matches!(c, '|' | '-' | ':' | ' '))
}

/// The cells of one row of a table. A `|` inside code does not end a cell, and neither does
/// one after a backslash.
fn cells(line: &str) -> Vec<Vec<Span>> {
    let inner = line.trim();
    let inner = inner.strip_prefix('|').unwrap_or(inner);
    let inner = inner.strip_suffix('|').unwrap_or(inner);
    let mut cells = vec![String::new()];
    let mut rest = inner;
    while let Some(c) = rest.chars().next() {
        let taken = match c {
            // code is taken whole, as it is when a cell's runs are read
            '`' => ticks(rest).1,
            '\\' if rest[1..].starts_with('|') => 2,
            c => c.len_utf8(),
        };
        if c == '|' {
            cells.push(String::new());
        } else {
            cells
                .last_mut()
                .expect("starts with one cell")
                .push_str(&rest[..taken]);
        }
        rest = &rest[taken..];
    }
    cells.iter().map(|cell| spans(cell.trim())).collect()
}

fn blank(line: &str) -> bool {
    line.trim().is_empty()
}

/// Whether `line` begins a block of its own, so that it cannot carry on a paragraph.
fn begins_a_block(line: &str) -> bool {
    line.starts_with("```")
        || line.starts_with('|')
        || heading(line).is_some()
        || item(line).is_some()
}

/// Reads a document into its blocks.
pub fn parse(text: &str) -> Vec<Block> {
    let lines: Vec<&str> = text.lines().collect();
    let mut blocks = Vec::new();
    let mut at = 0;
    while at < lines.len() {
        let line = lines[at];
        if blank(line) {
            at += 1;
        } else if line.starts_with("```") {
            let body = &lines[at + 1..];
            let len = body
                .iter()
                .position(|line| line.starts_with("```"))
                .unwrap_or(body.len());
            blocks.push(Block::Code(body[..len].join("\n")));
            at += len + 2;
        } else if let Some((level, text)) = heading(line) {
            blocks.push(Block::Heading(level, spans(text)));
            at += 1;
        } else if line.starts_with('|') {
            let len = lines[at..]
                .iter()
                .take_while(|line| line.starts_with('|'))
                .count();
            // The row of dashes under the heading row is no row of cells. A row further down
            // can hold nothing but dashes and be one.
            let rows = lines[at..at + len]
                .iter()
                .enumerate()
                .filter(|(n, line)| !(*n == 1 && rule(line)))
                .map(|(_, line)| cells(line));
            blocks.push(Block::Table(rows.collect()));
            at += len;
        } else if line.starts_with("    ") {
            // Indented code runs to the last indented line before something that is not.
            let len = lines[at..]
                .iter()
                .take_while(|line| line.starts_with("    ") || blank(line))
                .count();
            let body = &lines[at..at + len];
            let len = body
                .iter()
                .rposition(|line| !blank(line))
                .map_or(0, |n| n + 1);
            let code: Vec<&str> = body[..len]
                .iter()
                .map(|line| line.get(4..).unwrap_or(""))
                .collect();
            blocks.push(Block::Code(code.join("\n")));
            at += len;
        } else if let Some((numbered, _)) = item(line) {
            // A list is of one kind: a numbered item after bullets begins another list.
            let next = |at: usize| {
                let line = lines.get(at)?;
                item(line).filter(|(kind, _)| *kind == numbered)
            };
            let mut items = Vec::new();
            while let Some((_, first)) = next(at) {
                // An item's text runs on over the indented lines under it.
                let more = lines[at + 1..]
                    .iter()
                    .take_while(|line| line.starts_with(' ') && !blank(line))
                    .count();
                let text = std::iter::once(first)
                    .chain(lines[at + 1..at + 1 + more].iter().map(|line| line.trim()))
                    .collect::<Vec<_>>()
                    .join(" ");
                items.push(spans(&text));
                at += 1 + more;
                // A blank line between two items does not end the list.
                let gap = lines[at..].iter().take_while(|line| blank(line)).count();
                if next(at + gap).is_some() {
                    at += gap;
                }
            }
            blocks.push(Block::List { numbered, items });
        } else {
            let len = 1 + lines[at + 1..]
                .iter()
                .take_while(|line| !blank(line) && !begins_a_block(line))
                .count();
            let text = lines[at..at + len]
                .iter()
                .map(|line| line.trim())
                .collect::<Vec<_>>()
                .join(" ");
            blocks.push(Block::Paragraph(spans(&text)));
            at += len;
        }
    }
    blocks
}

/// How many of `mark` stand together at the start of `text`.
fn together(text: &str, mark: u8) -> usize {
    text.bytes().take_while(|b| *b == mark).count()
}

/// What the backticks at the start of `text` come to, and how much of `text` they take. They
/// open code, which ends at the next place where as many backticks stand together, and then
/// this is what the code holds. Backticks that nothing ends are text, and are taken together.
fn ticks(text: &str) -> (Option<&str>, usize) {
    let opening = together(text, b'`');
    let body = &text[opening..];
    let mut at = 0;
    while let Some(found) = body[at..].find('`') {
        let start = at + found;
        let ending = together(&body[start..], b'`');
        if ending == opening {
            return (Some(&body[..start]), opening + start + ending);
        }
        at = start + ending;
    }
    (None, opening)
}

/// What code holds, without the one space on each side that sets it off from its backticks
/// where it has both. Code that is nothing but spaces keeps them.
fn unpadded(held: &str) -> &str {
    match held
        .strip_prefix(' ')
        .and_then(|held| held.strip_suffix(' '))
    {
        Some(inner) if !inner.trim().is_empty() => inner,
        _ => held,
    }
}

/// A link's label as it is drawn: without the backticks of the code in it.
fn unticked(label: &str) -> String {
    let mut drawn = String::new();
    let mut rest = label;
    while let Some(c) = rest.chars().next() {
        let taken = if c == '`' {
            let (held, taken) = ticks(rest);
            drawn.push_str(held.map_or(&rest[..taken], unpadded));
            taken
        } else {
            drawn.push(c);
            c.len_utf8()
        };
        rest = &rest[taken..];
    }
    drawn
}

/// What stands beside a mark.
#[derive(Clone, Copy, PartialEq)]
enum Beside {
    /// A space, or the start or the end of the text.
    Space,
    /// Anything that is not a space, a letter or a digit.
    Punctuation,
    /// A letter or a digit.
    Word,
}

impl Beside {
    fn of(c: Option<char>) -> Self {
        match c {
            None => Self::Space,
            Some(c) if c.is_whitespace() => Self::Space,
            Some(c) if c.is_alphanumeric() => Self::Word,
            Some(_) => Self::Punctuation,
        }
    }
}

/// Whether a mark can open a run, by what stands before it and after it. No space comes after
/// it, and where punctuation comes after it, a space or punctuation comes before it: `**(a)**`
/// opens after a space, and not in the middle of a word. This is Markdown's rule for stars.
fn opens(before: Beside, after: Beside) -> bool {
    match after {
        Beside::Space => false,
        Beside::Word => true,
        Beside::Punctuation => before != Beside::Word,
    }
}

/// Whether a mark can end a run: the same rule, seen from the other side.
fn ends(before: Beside, after: Beside) -> bool {
    opens(after, before)
}

/// Where the mark that ends a run stands in `text`, the text after the mark of `stars` stars
/// that would open the run: the next mark of as many stars that can end a run. Code, a link
/// and a character after a backslash are passed over whole, as they are when the line is read,
/// and so are stars that stand together in another number.
///
/// `None` also when a mark of as many stars that can open a run, and cannot end one, comes
/// first: that one opens the run, and the earlier mark is drawn as the text it is.
fn closing(text: &str, stars: usize) -> Option<usize> {
    let mut at = 0;
    while let Some(c) = text[at..].chars().next() {
        let rest = &text[at..];
        let after = &rest[c.len_utf8()..];
        let escaped = after.chars().next().filter(char::is_ascii_punctuation);
        if c == '`' {
            at += ticks(rest).1;
        } else if c == '['
            && let Some((_, _, len)) = link(rest)
        {
            at += len;
        } else if c == '\\'
            && let Some(mark) = escaped
        {
            at += 1 + mark.len_utf8();
        } else if c == '*' {
            let here = together(rest, b'*');
            if here == stars {
                let before = Beside::of(text[..at].chars().next_back());
                let after = Beside::of(rest[here..].chars().next());
                if ends(before, after) {
                    return Some(at);
                }
                if opens(before, after) {
                    return None;
                }
            }
            at += here;
        } else {
            at += c.len_utf8();
        }
    }
    None
}

/// A link at the start of `text`, written `[label](target)`: its label, its target and how
/// much of `text` it takes.
fn link(text: &str) -> Option<(&str, &str, usize)> {
    let label_len = text.strip_prefix('[')?.find(']')?;
    let label = &text[1..1 + label_len];
    let after = &text[label_len + 2..];
    let target_len = after.strip_prefix('(')?.find(')')?;
    let target = &after[1..1 + target_len];
    (!label.is_empty() && !target.contains(' ')).then_some((
        label,
        target,
        label_len + target_len + 4,
    ))
}

/// Reads the text of one paragraph, heading, list item or table cell into its runs.
pub fn spans(text: &str) -> Vec<Span> {
    let mut out: Vec<Span> = Vec::new();
    let mut push = |text: &str, look: Look, link: Option<&str>| {
        if text.is_empty() {
            return;
        }
        match out.last_mut() {
            Some(last) if last.look == look && last.link.as_deref() == link => {
                last.text.push_str(text);
            }
            _ => out.push(Span {
                text: text.to_owned(),
                look,
                link: link.map(str::to_owned),
            }),
        }
    };
    let mut look = Look::Plain;
    // The run that is open: how long the mark that ends it is, and how much of the text is
    // left where that mark stands. It is the mark that was found when the run was opened.
    // Until it is reached, a star is text.
    let mut open: Option<(usize, usize)> = None;
    let mut rest = text;
    while let Some(c) = rest.chars().next() {
        let after = &rest[c.len_utf8()..];
        if let Some((mark, left)) = open
            && rest.len() == left
        {
            look = Look::Plain;
            open = None;
            rest = &rest[mark..];
        } else if c == '`' {
            // Text in code is taken as it is, marks and all.
            let (held, taken) = ticks(rest);
            match held {
                Some(held) => push(unpadded(held), Look::Code, None),
                None => push(&rest[..taken], look, None),
            }
            rest = &rest[taken..];
        } else if c == '['
            && let Some((label, target, len)) = link(rest)
        {
            push(&unticked(label), look, Some(target));
            rest = &rest[len..];
        } else if c == '*' && open.is_none() {
            let stars = together(rest, b'*');
            let after = &rest[stars..];
            let before = Beside::of(text[..text.len() - rest.len()].chars().next_back());
            let marked = match stars {
                1 => Some(Look::Emphasis),
                2 => Some(Look::Strong),
                _ => None,
            };
            let ends_at = marked
                .filter(|_| opens(before, Beside::of(after.chars().next())))
                .and_then(|_| closing(after, stars));
            match (marked, ends_at) {
                (Some(marked), Some(at)) => {
                    look = marked;
                    open = Some((stars, after.len() - at));
                }
                // stars that mark nothing are text, all of them that stand together
                _ => push(&rest[..stars], look, None),
            }
            rest = after;
        } else {
            // A backslash before a mark has the mark taken as text.
            let (taken, after) = match (c, after.chars().next()) {
                ('\\', Some(mark)) if mark.is_ascii_punctuation() => {
                    (&after[..mark.len_utf8()], &after[mark.len_utf8()..])
                }
                _ => (&rest[..c.len_utf8()], after),
            };
            push(taken, look, None);
            rest = after;
        }
    }
    out
}

/// Draws one line's runs, wrapped at the width there is. Returns the target of a link that was
/// clicked. `leads` says where a link's target leads to something that can be shown; a link
/// to anything else is drawn as text.
fn line(
    ui: &mut egui::Ui,
    spans: &[Span],
    size: f32,
    strong: bool,
    leads: &dyn Fn(&str) -> bool,
) -> Option<String> {
    let mut followed = None;
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 0.0;
        for span in spans {
            let text = egui::RichText::new(&span.text).size(size);
            let text = match span.look {
                Look::Plain if strong => text.strong(),
                Look::Plain => text,
                Look::Strong => text.strong(),
                Look::Emphasis => text.italics(),
                Look::Code => text.code(),
            };
            match &span.link {
                Some(target) if leads(target) => {
                    if ui.link(text).clicked() {
                        followed = Some(target.clone());
                    }
                }
                _ => {
                    ui.label(text);
                }
            }
        }
    });
    followed
}

const TEXT: f32 = 13.0;

/// Draws a document's blocks down `ui`. Returns the target of a link that was clicked; see
/// [`line`] for `leads`.
pub fn show(ui: &mut egui::Ui, blocks: &[Block], leads: &dyn Fn(&str) -> bool) -> Option<String> {
    let mut followed = None;
    for (n, block) in blocks.iter().enumerate() {
        match block {
            Block::Heading(level, spans) => {
                let size = match level {
                    1 => 20.0,
                    2 => 16.0,
                    _ => 14.0,
                };
                if n > 0 {
                    ui.add_space(8.0);
                }
                followed = line(ui, spans, size, true, leads).or(followed);
                ui.add_space(2.0);
            }
            Block::Paragraph(spans) => {
                followed = line(ui, spans, TEXT, false, leads).or(followed);
                ui.add_space(6.0);
            }
            Block::List { numbered, items } => {
                for (i, spans) in items.iter().enumerate() {
                    ui.horizontal_top(|ui| {
                        ui.add_space(8.0);
                        let mark = if *numbered {
                            format!("{}.", i + 1)
                        } else {
                            "\u{2022}".to_owned()
                        };
                        // in a row of its own, so that it sits as the item's first line does
                        ui.horizontal(|ui| ui.label(egui::RichText::new(mark).size(TEXT)));
                        ui.vertical(|ui| {
                            followed = line(ui, spans, TEXT, false, leads).or(followed.take());
                        });
                    });
                }
                ui.add_space(6.0);
            }
            Block::Code(code) => {
                egui::Frame::new()
                    .fill(ui.visuals().extreme_bg_color)
                    .inner_margin(6.0)
                    .corner_radius(3.0)
                    .show(ui, |ui| {
                        egui::ScrollArea::horizontal()
                            .id_salt(("code", n))
                            .show(ui, |ui| {
                                ui.add(
                                    egui::Label::new(
                                        egui::RichText::new(code).monospace().size(12.0),
                                    )
                                    .extend(),
                                );
                            });
                    });
                ui.add_space(6.0);
            }
            Block::Table(rows) => {
                egui::ScrollArea::horizontal()
                    .id_salt(("table", n))
                    .show(ui, |ui| {
                        egui::Grid::new(("table", n))
                            .striped(true)
                            .max_col_width(300.0)
                            .show(ui, |ui| {
                                for (r, row) in rows.iter().enumerate() {
                                    for cell in row {
                                        ui.vertical(|ui| {
                                            followed = line(ui, cell, TEXT, r == 0, leads)
                                                .or(followed.take());
                                        });
                                    }
                                    ui.end_row();
                                }
                            });
                    });
                ui.add_space(6.0);
            }
        }
    }
    followed
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plain(text: &str) -> Span {
        Span {
            text: text.to_owned(),
            look: Look::Plain,
            link: None,
        }
    }

    fn looked(text: &str, look: Look) -> Span {
        Span {
            text: text.to_owned(),
            look,
            link: None,
        }
    }

    #[test]
    fn a_line_is_read_into_its_runs() {
        assert_eq!(
            spans("Open **Analysis → Build Timeline** for the `--last` *one*."),
            [
                plain("Open "),
                looked("Analysis → Build Timeline", Look::Strong),
                plain(" for the "),
                looked("--last", Look::Code),
                plain(" "),
                looked("one", Look::Emphasis),
                plain("."),
            ]
        );
        assert_eq!(
            spans("See [integration boundaries](docs/integrations.md)."),
            [
                plain("See "),
                Span {
                    text: "integration boundaries".to_owned(),
                    look: Look::Plain,
                    link: Some("docs/integrations.md".to_owned()),
                },
                plain("."),
            ]
        );
    }

    #[test]
    fn marks_that_mark_nothing_are_text() {
        // names with underscores, a lone star, a star in code, an unclosed mark, brackets
        for text in [
            "cache_query_us and input_upload_us",
            "5 * 3 is 15",
            "an unclosed **strong",
            "an unclosed `code",
            "a [bracket] and (a parenthesis)",
            "trailing star*",
            // two stars with a space after them open nothing
            "2 ** 10 and x**",
            // three stars or more together are no mark
            "***a***",
            "a **** b",
            // a mark pairs with one of as many stars
            "**x*",
            "*x**",
            // in the middle of a word, a mark does not open before punctuation
            "a*.b*",
            // and does not end after punctuation with a word right behind it
            "**Note:**text",
            // backticks that nothing ends, however many
            "a `` b",
            "``a`",
        ] {
            assert_eq!(spans(text), [plain(text)], "{text}");
        }
        assert_eq!(
            spans("`a * b` and `**`"),
            [
                looked("a * b", Look::Code),
                plain(" and "),
                looked("**", Look::Code)
            ]
        );
        assert_eq!(spans(r"\*not emphasis\*"), [plain("*not emphasis*")]);
    }

    #[test]
    fn a_run_ends_at_the_mark_that_was_found_for_it() {
        // a star inside a strong run is text, and does not end the run
        assert_eq!(spans("**a*b**"), [looked("a*b", Look::Strong)]);
        // beside punctuation, a mark opens after a space and ends before one
        assert_eq!(
            spans("see **(a).** and (*b*)"),
            [
                plain("see "),
                looked("(a).", Look::Strong),
                plain(" and ("),
                looked("b", Look::Emphasis),
                plain(")"),
            ]
        );
        // inside a word, between letters, a mark opens and ends
        assert_eq!(
            spans("un**believ**able"),
            [plain("un"), looked("believ", Look::Strong), plain("able")]
        );
        // a mark that could open a run comes before the one that ends it: the later one opens
        assert_eq!(
            spans("a sibling *-graph.json is read *before* the trace"),
            [
                plain("a sibling *-graph.json is read "),
                looked("before", Look::Emphasis),
                plain(" the trace"),
            ]
        );
        assert_eq!(
            spans("**a **b**"),
            [plain("**a "), looked("b", Look::Strong)]
        );
        // a mark in code ends no run
        assert_eq!(spans("**a `**`"), [plain("**a "), looked("**", Look::Code)]);
        // nor does one in a link, or after a backslash
        assert_eq!(
            spans(r"*a [b*](c) \* d*"),
            [
                looked("a ", Look::Emphasis),
                Span {
                    text: "b*".to_owned(),
                    look: Look::Emphasis,
                    link: Some("c".to_owned()),
                },
                looked(" * d", Look::Emphasis),
            ]
        );
    }

    #[test]
    fn code_ends_where_as_many_backticks_stand_together_as_opened_it() {
        assert_eq!(spans("``a`b``"), [looked("a`b", Look::Code)]);
        // a space on each side sets code off from its backticks, and is not part of it
        assert_eq!(spans("`` `a` ``"), [looked("`a`", Look::Code)]);
        assert_eq!(spans("` a`"), [looked(" a", Look::Code)]);
        assert_eq!(spans("`  `"), [looked("  ", Look::Code)]);
        // the backticks that nothing ends are text, and the code after them is code
        assert_eq!(spans("``a `b`"), [plain("``a "), looked("b", Look::Code)]);
        // a link's label is drawn without the backticks of its code, and with the others
        assert_eq!(
            spans("[`a` ` b](c)"),
            [Span {
                text: "a ` b".to_owned(),
                look: Look::Plain,
                link: Some("c".to_owned()),
            }]
        );
    }

    /// Every text of up to `longest` characters out of `alphabet`.
    fn every_text(alphabet: &[char], longest: usize) -> Vec<String> {
        let mut texts = vec![String::new()];
        let mut last = texts.clone();
        for _ in 0..longest {
            last = last
                .iter()
                .flat_map(|text| alphabet.iter().map(move |c| format!("{text}{c}")))
                .collect();
            texts.extend(last.iter().cloned());
        }
        texts
    }

    fn count(text: &str, mark: char) -> usize {
        text.chars().filter(|c| *c == mark).count()
    }

    #[test]
    fn no_mark_is_lost_unless_it_marks_something() {
        // every text of up to seven of: a letter, a space, punctuation, a star, a backtick
        for text in every_text(&['a', ' ', '.', '*', '`'], 7) {
            let read = spans(&text);
            let drawn: String = read.iter().map(|span| span.text.as_str()).collect();
            let marked = |look: Look| read.iter().filter(|span| span.look == look).count();

            assert!(read.iter().all(|span| !span.text.is_empty()), "{text:?}");
            // Nothing but marks is ever left out, and the space that sets code off.
            let kept = |text: &str| text.replace(['*', '`', ' '], "");
            assert_eq!(kept(&drawn), kept(&text), "{text:?} is drawn as {drawn:?}");

            // A star that is not drawn is one of a pair of marks around strong or emphasized
            // text, and a backtick that is not drawn is one of those around code.
            let stars = count(&text, '*') - count(&drawn, '*');
            let backticks = count(&text, '`') - count(&drawn, '`');
            assert_eq!(stars % 2, 0, "{text:?} is drawn as {drawn:?}");
            assert_eq!(backticks % 2, 0, "{text:?} is drawn as {drawn:?}");
            assert_eq!(
                backticks > 0,
                marked(Look::Code) > 0,
                "{text:?} is drawn as {drawn:?}"
            );
            // Stars around nothing but code mark the code, which is drawn as code.
            let marks_something = read.iter().any(|span| span.look != Look::Plain);
            assert!(
                stars == 0 || marks_something,
                "{text:?} is drawn as {drawn:?}"
            );
            if stars + backticks == 0 {
                assert_eq!(drawn, text, "nothing is marked, so all of it is drawn");
            }

            // Without code to break a run in two, each run is one piece: two stars are gone
            // for each emphasized one and four for each strong one, and no run begins or ends
            // with a space.
            if !text.contains('`') {
                assert_eq!(
                    stars,
                    2 * marked(Look::Emphasis) + 4 * marked(Look::Strong),
                    "{text:?} is drawn as {read:?}"
                );
                for span in read.iter().filter(|span| span.look != Look::Plain) {
                    assert!(
                        !span.text.starts_with(' ') && !span.text.ends_with(' '),
                        "{text:?} is drawn as {read:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn a_pipe_in_code_or_after_a_backslash_ends_no_cell() {
        let texts = |line: &str| -> Vec<String> {
            cells(line)
                .iter()
                .map(|cell| cell.iter().map(|span| span.text.as_str()).collect())
                .collect()
        };
        assert_eq!(texts("| `a|b` | c |"), ["a|b", "c"]);
        assert_eq!(texts(r"| a \| b | c |"), ["a | b", "c"]);
        // a backtick that nothing ends is text, and the pipes after it still end cells
        assert_eq!(texts("| a ` b | c |"), ["a ` b", "c"]);
    }

    #[test]
    fn a_row_of_dashes_below_the_heading_rule_is_a_row_of_cells() {
        let table = "| a | b |\n| - | - |\n| - | - |\n| 1 | 2 |";
        let row = |cells: [&str; 2]| cells.map(|cell| vec![plain(cell)]).to_vec();
        assert_eq!(
            parse(table),
            [Block::Table(vec![
                row(["a", "b"]),
                row(["-", "-"]),
                row(["1", "2"]),
            ])]
        );
    }

    #[test]
    fn a_document_is_read_into_its_blocks() {
        let text = "\
# Title

A paragraph
over two lines.

## Section

- one
  more of one
- two

1. first
2. second

    indented code
      keeps its indent

    and its blank lines

```sh
fenced code
```

| a | b |
|---|---|
| `x | y` | z |
";
        assert_eq!(
            parse(text),
            [
                Block::Heading(1, vec![plain("Title")]),
                Block::Paragraph(vec![plain("A paragraph over two lines.")]),
                Block::Heading(2, vec![plain("Section")]),
                Block::List {
                    numbered: false,
                    items: vec![vec![plain("one more of one")], vec![plain("two")]],
                },
                Block::List {
                    numbered: true,
                    items: vec![vec![plain("first")], vec![plain("second")]],
                },
                Block::Code("indented code\n  keeps its indent\n\nand its blank lines".to_owned()),
                Block::Code("fenced code".to_owned()),
                Block::Table(vec![
                    vec![vec![plain("a")], vec![plain("b")]],
                    vec![vec![looked("x | y", Look::Code)], vec![plain("z")]],
                ]),
            ]
        );
    }

    #[test]
    fn a_list_goes_on_over_a_blank_line_and_ends_at_a_paragraph() {
        assert_eq!(
            parse("- one\n\n- two\n\nAfter.\n- three"),
            [
                Block::List {
                    numbered: false,
                    items: vec![vec![plain("one")], vec![plain("two")]],
                },
                Block::Paragraph(vec![plain("After.")]),
                Block::List {
                    numbered: false,
                    items: vec![vec![plain("three")]],
                },
            ]
        );
    }
}
