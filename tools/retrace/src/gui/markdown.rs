/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

//! Markdown read into blocks and drawn: retrace's own documents are written in it.
//!
//! `pulldown-cmark` reads the text. What is drawn as what it is: headings, paragraphs, lists,
//! code blocks, tables, and within a line strong and emphasized text, code and links. The rest
//! of Markdown is drawn by the text it holds, so that a document that uses more than this still
//! reads: see [`Reader`].

use eframe::egui;
use pulldown_cmark::Event;
use pulldown_cmark::Options;
use pulldown_cmark::Parser;
use pulldown_cmark::Tag;
use pulldown_cmark::TagEnd;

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

/// Reads a document into its blocks.
pub fn parse(text: &str) -> Vec<Block> {
    // A line of a document from Windows ends in two characters, and where code goes on over
    // the end of a line, `pulldown-cmark` reads each of the two as a space.
    let text = text.replace("\r\n", "\n");
    let mut reader = Reader::default();
    Parser::new_ext(&text, Options::ENABLE_TABLES).for_each(|event| reader.read(event));
    reader.blocks
}

/// A document as far as it has been read. What is drawn is blocks that follow one another, so
/// what Markdown puts inside something else is read as follows:
///
/// - A quote is the blocks it holds.
/// - A list item is one line: the paragraphs it holds, one after the other. The items of a
///   list inside a list are items of the outer one. A heading, code or a table inside an item
///   is a block after the items so far, and the items after it are a list of their own.
/// - HTML is text, of an image there is its description, and a rule is not drawn.
#[derive(Default)]
struct Reader {
    blocks: Vec<Block>,
    /// The runs of the line that is being read, or the text of the code block that is.
    runs: Vec<Span>,
    /// The looks of the marks that the text is inside, the innermost last.
    looks: Vec<Look>,
    /// Where the link that the text is in leads.
    link: Option<String>,
    /// How many lists are open, one inside the other.
    lists: usize,
    /// Whether the outermost of them is numbered, and its items so far.
    numbered: bool,
    items: Vec<Vec<Span>>,
    /// The rows so far of the table that is open, and the cells so far of its last row.
    rows: Vec<Vec<Vec<Span>>>,
    row: Vec<Vec<Span>>,
}

impl Reader {
    fn read(&mut self, event: Event) {
        match event {
            Event::Start(Tag::Strong) => self.looks.push(Look::Strong),
            Event::Start(Tag::Emphasis) => self.looks.push(Look::Emphasis),
            Event::End(TagEnd::Strong | TagEnd::Emphasis) => {
                self.looks.pop();
            }
            Event::Start(Tag::Link { dest_url, .. }) => self.link = Some(dest_url.into_string()),
            Event::End(TagEnd::Link) => self.link = None,
            Event::Text(text) | Event::Html(text) | Event::InlineHtml(text) => {
                self.run(&text, self.look());
            }
            // a link's label is drawn in one look, the code in it too
            Event::Code(code) if self.link.is_some() => self.run(&code, self.look()),
            Event::Code(code) => self.run(&code, Look::Code),
            // a line goes on where a line of the document ends
            Event::SoftBreak | Event::HardBreak => self.run(" ", self.look()),

            // the paragraphs of a list item are one line
            Event::Start(Tag::Paragraph | Tag::HtmlBlock) if !self.runs.is_empty() => {
                self.run(" ", Look::Plain);
            }
            Event::End(TagEnd::Paragraph | TagEnd::HtmlBlock) if self.lists == 0 => {
                let runs = std::mem::take(&mut self.runs);
                self.blocks.push(Block::Paragraph(runs));
            }
            Event::Start(Tag::List(first)) => {
                // the item that the list is inside ends where the list begins
                self.item_ends();
                if self.lists == 0 {
                    self.numbered = first.is_some();
                }
                self.lists += 1;
            }
            Event::End(TagEnd::Item) => self.item_ends(),
            Event::End(TagEnd::List(_)) => {
                self.lists -= 1;
                if self.lists == 0 {
                    self.list_ends();
                }
            }
            Event::Start(Tag::Heading { .. } | Tag::CodeBlock(_) | Tag::Table(_)) => {
                self.list_ends();
            }
            Event::End(TagEnd::Heading(level)) => {
                let runs = std::mem::take(&mut self.runs);
                self.blocks.push(Block::Heading(level as u8, runs));
            }
            Event::End(TagEnd::CodeBlock) => {
                let runs = std::mem::take(&mut self.runs);
                let code: String = runs.into_iter().map(|run| run.text).collect();
                // the end of its last line is not part of it
                let code = code.strip_suffix('\n').unwrap_or(&code);
                self.blocks.push(Block::Code(code.to_owned()));
            }
            Event::End(TagEnd::TableCell) => {
                let cell = std::mem::take(&mut self.runs);
                self.row.push(cell);
            }
            Event::End(TagEnd::TableHead | TagEnd::TableRow) => {
                let row = std::mem::take(&mut self.row);
                self.rows.push(row);
            }
            Event::End(TagEnd::Table) => {
                let rows = std::mem::take(&mut self.rows);
                self.blocks.push(Block::Table(rows));
            }
            _ => {}
        }
    }

    /// The look of the text that is being read: that of the innermost mark it is inside.
    fn look(&self) -> Look {
        self.looks.last().copied().unwrap_or(Look::Plain)
    }

    /// Adds `text` to the line that is being read, in the link that it is in.
    fn run(&mut self, text: &str, look: Look) {
        match self.runs.last_mut() {
            Some(last) if last.look == look && last.link == self.link => last.text.push_str(text),
            _ => self.runs.push(Span {
                text: text.to_owned(),
                look,
                link: self.link.clone(),
            }),
        }
    }

    /// The line that was being read is an item of the list that is open.
    fn item_ends(&mut self) {
        if !self.runs.is_empty() {
            let item = std::mem::take(&mut self.runs);
            self.items.push(item);
        }
    }

    /// The items so far are a list, where there are any.
    fn list_ends(&mut self) {
        self.item_ends();
        if !self.items.is_empty() {
            let items = std::mem::take(&mut self.items);
            self.blocks.push(Block::List {
                numbered: self.numbered,
                items,
            });
        }
    }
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

    /// The runs of `text`, which is one paragraph.
    fn runs(text: &str) -> Vec<Span> {
        match parse(text).as_slice() {
            [Block::Paragraph(runs)] => runs.clone(),
            read => panic!("{text} is read as {read:?}"),
        }
    }

    #[test]
    fn a_line_is_read_into_its_runs() {
        assert_eq!(
            runs("Open **Analysis → Build Timeline** for the `--last` *one*."),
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
            runs("See [integration boundaries](docs/integrations.md)."),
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
        // text inside two marks has the look of the inner one
        assert_eq!(
            runs("**a *b* c**"),
            [
                looked("a ", Look::Strong),
                looked("b", Look::Emphasis),
                looked(" c", Look::Strong),
            ]
        );
        // a link's label is in one look, the code in it too
        assert_eq!(
            runs("*[`a` b](c)*"),
            [Span {
                text: "a b".to_owned(),
                look: Look::Emphasis,
                link: Some("c".to_owned()),
            }]
        );
        // a paragraph is one line, however many lines of the document it is written on, and
        // however those end
        assert_eq!(
            runs("one **two\nthree**  \nfour `five\r\nsix`"),
            [
                plain("one "),
                looked("two three", Look::Strong),
                plain(" four "),
                looked("five six", Look::Code),
            ]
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

Code:

    indented code
      keeps its indent

    and its blank lines

```sh
fenced code
```

| a | b |
|---|---|
| `x \\| y` | z |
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
                Block::Paragraph(vec![plain("Code:")]),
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

    #[test]
    fn what_is_inside_something_else_is_read_as_blocks_and_lines() {
        let bullets = |items: &[&str]| Block::List {
            numbered: false,
            items: items.iter().map(|item| vec![plain(item)]).collect(),
        };
        // a quote is the blocks it holds
        assert_eq!(
            parse("> quoted\n>\n> - one"),
            [Block::Paragraph(vec![plain("quoted")]), bullets(&["one"])]
        );
        // an item's paragraphs are one line, and the items of a list inside it follow it
        assert_eq!(
            parse("1. one\n\n   more of one\n   - inside\n\n2. two"),
            [Block::List {
                numbered: true,
                items: vec![
                    vec![plain("one more of one")],
                    vec![plain("inside")],
                    vec![plain("two")]
                ],
            }]
        );
        // code, a table or a heading inside an item comes after the items so far, and the
        // items after it are a list of their own
        assert_eq!(
            parse(
                "- one\n- two\n\n  ```\n  code\n  ```\n- three\n\n  | a |\n  |---|\n- four\n\n  # Title"
            ),
            [
                bullets(&["one", "two"]),
                Block::Code("code".to_owned()),
                bullets(&["three"]),
                Block::Table(vec![vec![vec![plain("a")]]]),
                bullets(&["four"]),
                Block::Heading(1, vec![plain("Title")]),
            ]
        );
        // HTML is text, of an image there is its description, and a rule is not drawn
        assert_eq!(
            parse("<b>bold</b> and ![a picture](picture.png)\n\n---\n\n<div>\nhtml\n</div>"),
            [
                Block::Paragraph(vec![plain("<b>bold</b> and a picture")]),
                Block::Paragraph(vec![plain("<div>\nhtml\n</div>")]),
            ]
        );
        assert_eq!(
            parse("- one\n\n  <div>html</div>"),
            [bullets(&["one <div>html</div>"])]
        );
    }
}
