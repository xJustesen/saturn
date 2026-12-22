//! What the assistant is told about the notebook: a cell's source and its
//! outputs as text for the model, with the figures as images.

use jupyter_protocol::{Media, MediaType};

use crate::ai::Image;
use crate::notebook::{Cell, CellKind, Notebook, Output, StreamName};
use crate::render::html;
use crate::ui::chat::Item;
use crate::ui::text::clean_text;

/// Longest text kept from one output: the head and the tail survive.
const MAX_OUTPUT_CHARS: usize = 4000;
/// Most figures sent with one cell.
const MAX_IMAGES: usize = 4;
/// Largest figure sent, in base64 characters (about 3.7 MB of image).
const MAX_IMAGE_B64: usize = 5_000_000;

/// A PNG of a plotly figure that has none in the notebook: the cached render.
pub type PlotlyPng<'a> = &'a dyn Fn(&serde_json::Value) -> Option<Vec<u8>>;

pub fn kind_name(kind: CellKind) -> &'static str {
    match kind {
        CellKind::Code => "code",
        CellKind::Markdown => "markdown",
        CellKind::Raw => "raw",
    }
}

/// `text` cut to `MAX_OUTPUT_CHARS`, keeping the start and the end.
fn clip(text: &str) -> String {
    let n = text.chars().count();
    if n <= MAX_OUTPUT_CHARS {
        return text.to_string();
    }
    let head: String = text.chars().take(MAX_OUTPUT_CHARS * 3 / 4).collect();
    let tail: String = text.chars().skip(n - MAX_OUTPUT_CHARS / 4).collect();
    format!(
        "{head}\n… [{} characters left out] …\n{tail}",
        n - MAX_OUTPUT_CHARS
    )
}

/// The text a model can read from rich output, by preference.
fn media_text(media: &Media) -> Option<(&'static str, String)> {
    let find = |f: &dyn Fn(&MediaType) -> Option<String>| media.content.iter().find_map(f);
    if let Some(s) = find(&|m| {
        if let MediaType::Markdown(s) = m {
            Some(s.clone())
        } else {
            None
        }
    }) {
        return Some(("text/markdown", s));
    }
    if let Some(s) = find(&|m| {
        if let MediaType::Plain(s) = m {
            Some(s.clone())
        } else {
            None
        }
    }) {
        return Some(("text/plain", s));
    }
    if let Some(s) = find(&|m| {
        if let MediaType::Html(s) = m {
            Some(html::to_text(s))
        } else {
            None
        }
    }) {
        return Some(("text/html", s));
    }
    find(&|m| {
        if let MediaType::Latex(s) = m {
            Some(s.clone())
        } else {
            None
        }
    })
    .map(|s| ("text/latex", s))
}

fn media_image(media: &Media, plotly_png: PlotlyPng) -> Option<Image> {
    let b64 = |s: &str| s.chars().filter(|c| !c.is_whitespace()).collect::<String>();
    for m in &media.content {
        match m {
            MediaType::Png(s) => {
                return Some(Image {
                    media_type: "image/png".into(),
                    data: b64(s),
                });
            }
            MediaType::Jpeg(s) => {
                return Some(Image {
                    media_type: "image/jpeg".into(),
                    data: b64(s),
                });
            }
            MediaType::Gif(s) => {
                return Some(Image {
                    media_type: "image/gif".into(),
                    data: b64(s),
                });
            }
            _ => {}
        }
    }
    media.content.iter().find_map(|m| match m {
        MediaType::Plotly(fig) => plotly_png(fig).map(|png| Image::png(&png)),
        _ => None,
    })
}

/// One cell for the model: its source and outputs as tagged text, and its
/// figures in the order the text mentions them. `number` counts from 1.
pub fn cell_context(cell: &Cell, number: usize, plotly_png: PlotlyPng) -> (String, Vec<Image>) {
    cell_context_from(cell, number, 0, plotly_png)
}

/// Several cells, their figures numbered through. `cells` pairs each cell
/// with its number (from 1).
pub fn cells_context(cells: &[(usize, &Cell)], plotly_png: PlotlyPng) -> (String, Vec<Image>) {
    let mut text = String::new();
    let mut images = Vec::new();
    for (number, cell) in cells {
        let (t, imgs) = cell_context_from(cell, *number, images.len(), plotly_png);
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str(&t);
        images.extend(imgs);
    }
    (text, images)
}

/// `cell_context` with its figures numbered after `first_image` earlier ones.
fn cell_context_from(
    cell: &Cell,
    number: usize,
    first_image: usize,
    plotly_png: PlotlyPng,
) -> (String, Vec<Image>) {
    let mut out = format!(
        "<cell number=\"{number}\" id=\"{}\" kind=\"{}\"",
        cell.id,
        kind_name(cell.kind)
    );
    if let Some(n) = cell.execution_count {
        out.push_str(&format!(" execution_count=\"{n}\""));
    }
    out.push_str(&format!(">\n<source>\n{}\n</source>\n", cell.text()));
    let mut images = Vec::new();
    for o in &cell.outputs {
        match o {
            Output::Stream { name, text } => {
                let name = if *name == StreamName::Stderr {
                    "stderr"
                } else {
                    "stdout"
                };
                out.push_str(&format!(
                    "<output type=\"{name}\">\n{}\n</output>\n",
                    clip(&clean_text(text))
                ));
            }
            Output::Error {
                ename,
                evalue,
                traceback,
            } => {
                let tb = clean_text(&traceback.join("\n")).into_owned();
                out.push_str(&format!(
                    "<output type=\"error\">\n{ename}: {evalue}\n{}\n</output>\n",
                    clip(&tb)
                ));
            }
            Output::DisplayData { data, .. } | Output::ExecuteResult { data, .. } => {
                let image = media_image(data, plotly_png);
                let has_image = image.is_some();
                let text = media_text(data);
                match image {
                    Some(_) if images.len() >= MAX_IMAGES => {
                        out.push_str(
                            "<output type=\"figure\">[not attached: too many figures]</output>\n",
                        );
                    }
                    Some(img) if img.data.len() > MAX_IMAGE_B64 => {
                        out.push_str("<output type=\"figure\">[not attached: the image is too large]</output>\n");
                    }
                    Some(img) => {
                        images.push(img);
                        out.push_str(&format!(
                            "<output type=\"figure\">[attached as image {}]</output>\n",
                            first_image + images.len()
                        ));
                    }
                    None => {}
                }
                // A figure's text form is only its repr; skip it when the image went along.
                if let Some((mime, text)) = text
                    && !has_image
                {
                    out.push_str(&format!(
                        "<output type=\"{mime}\">\n{}\n</output>\n",
                        clip(&clean_text(&text))
                    ));
                }
            }
        }
    }
    out.push_str("</cell>");
    (out, images)
}

/// The preamble of a user turn about the cell at `idx`: where the user is,
/// and that cell in full.
pub fn focus_context(nb: &Notebook, idx: usize, plotly_png: PlotlyPng) -> (String, Vec<Image>) {
    let Some(cell) = nb.cells.get(idx) else {
        return (String::new(), Vec::new());
    };
    let (body, images) = cell_context(cell, idx + 1, plotly_png);
    let text = format!(
        "<saturn-context>\nNotebook {} ({}), {} cells. The user is looking at cell {}:\n{body}\n</saturn-context>",
        nb.title(),
        nb.language().unwrap_or("unknown language"),
        nb.cells.len(),
        idx + 1,
    );
    (text, images)
}

/// What every session is told about where it runs.
pub const SYSTEM_PROMPT: &str = "\
You are the assistant built into saturn, a terminal Jupyter notebook editor. The user talks to you from a narrow \
side panel next to their open notebook, so keep answers short and use plain markdown; avoid wide tables and long code \
blocks. Each message starts with a <saturn-context> block that shows the cell the user is looking at, with its \
outputs and figures; treat it as what \"this\", \"the plot\" or \"the error\" refer to. The open notebook belongs to \
saturn: never read or change its .ipynb file with file tools or NotebookEdit, because saturn holds it in memory and \
would overwrite your change. Work on the notebook with the saturn tools instead: notebook_outline and read_cells to \
look at other cells, propose_edit to change a cell, insert_cell and delete_cell to add or remove one, and run_cells \
to execute code and see the results. Edits, new cells and deletions are shown to the user in the notebook as a diff \
that they accept or reject, so make the change with the tool rather than pasting the code into the chat, and say in \
a sentence what you proposed. Cells are numbered from 1; the numbers shift when cells are added or removed.";

/// Longest conversation handed over to another subscription; the end survives.
const MAX_HANDOFF_CHARS: usize = 40_000;

/// The panel's conversation so far, for an assistant that takes it over from
/// another vendor's. The last user message is left out: it is sent again.
pub fn handoff(items: &[Item]) -> String {
    let last = items.iter().rposition(|i| matches!(i, Item::User(_))).unwrap_or(items.len());
    let text = |items: &[Item]| {
        let lines = items.iter().filter_map(|item| match item {
            Item::User(t) => Some(format!("User: {t}")),
            Item::Assistant(t) => Some(format!("Assistant: {t}")),
            Item::Tool { name, detail, .. } => Some(format!("[used {name} {detail}]")),
            Item::Notice { .. } => None,
        });
        lines.collect::<Vec<_>>().join("\n\n")
    };
    let before = text(&items[..last]);
    let partial = text(items.get(last + 1..).unwrap_or_default());
    let mut out = String::new();
    if !before.is_empty() {
        let skip = before.chars().count().saturating_sub(MAX_HANDOFF_CHARS);
        let before: String = before.chars().skip(skip).collect();
        out.push_str(&format!(
            "You take over this conversation from another assistant. What was said so far:\n\
             <conversation>\n{before}\n</conversation>\n\n"
        ));
    }
    if !partial.is_empty() {
        out.push_str(&format!(
            "Another assistant began to answer the message below and was cut off. Carry on from there:\n\
             <partial-answer>\n{partial}\n</partial-answer>\n\n"
        ));
    }
    out
}

/// What the lean process behind the inline prompt is told.
pub const INLINE_PROMPT: &str = "\
You are the inline editor of saturn, a terminal Jupyter notebook. Each message shows one notebook cell in a \
<saturn-context> block, followed by an instruction for that cell. Carry the instruction out by calling propose_edit \
with the cell's number and the complete new source; the user reviews it as a diff. Keep what the instruction does not \
ask to change, and match the style of the code or prose that is there. Do not explain an edit. If the instruction is a \
question, or cannot be carried out by editing this cell, answer in one short plain sentence instead.";

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Map;

    fn none(_: &serde_json::Value) -> Option<Vec<u8>> {
        None
    }

    fn media(types: Vec<MediaType>) -> Media {
        Media { content: types }
    }

    #[test]
    fn a_handoff_carries_the_conversation_and_the_cut_off_answer() {
        let user = |t: &str| Item::User(t.into());
        let said = |t: &str| Item::Assistant(t.into());
        let notice = Item::Notice { text: "limit".into(), error: false };
        assert_eq!(handoff(&[user("only")]), "");
        let text = handoff(&[user("one"), said("two"), user("again"), said("half"), notice]);
        assert!(text.contains("User: one\n\nAssistant: two\n</conversation>"), "{text}");
        assert!(text.contains("<partial-answer>\nAssistant: half\n</partial-answer>"), "{text}");
        assert!(!text.contains("again") && !text.contains("limit"), "{text}");
    }

    #[test]
    fn source_streams_and_errors_become_tagged_text() {
        let mut cell = Cell::new(CellKind::Code, "print('hi')\n1/0");
        cell.execution_count = Some(7);
        cell.outputs.push(Output::Stream {
            name: StreamName::Stdout,
            text: "hi\n".into(),
        });
        cell.outputs.push(Output::Error {
            ename: "ZeroDivisionError".into(),
            evalue: "division by zero".into(),
            traceback: vec!["\u{1b}[31mTraceback\u{1b}[0m".into(), "  line 2".into()],
        });
        let (text, images) = cell_context(&cell, 3, &none);
        assert!(images.is_empty());
        assert!(text.starts_with("<cell number=\"3\" id=\""), "{text}");
        assert!(
            text.contains("kind=\"code\" execution_count=\"7\">"),
            "{text}"
        );
        assert!(
            text.contains("<source>\nprint('hi')\n1/0\n</source>"),
            "{text}"
        );
        assert!(
            text.contains("<output type=\"stdout\">\nhi\n\n</output>"),
            "{text}"
        );
        assert!(
            text.contains("ZeroDivisionError: division by zero\nTraceback\n  line 2"),
            "{text}"
        );
        assert!(!text.contains('\u{1b}'), "{text}");
    }

    #[test]
    fn figures_go_along_as_images_and_drop_their_repr() {
        let mut cell = Cell::new(CellKind::Code, "plot()");
        cell.outputs.push(Output::DisplayData {
            data: media(vec![
                MediaType::Plain("<Figure size 640x480>".into()),
                MediaType::Png("aGk=\n".into()),
            ]),
            metadata: Map::new(),
            display_id: None,
        });
        cell.outputs.push(Output::ExecuteResult {
            execution_count: 1,
            data: media(vec![
                MediaType::Html("<table><tr><td>1</td></tr></table>".into()),
                MediaType::Plain("   a\n0  1".into()),
            ]),
            metadata: Map::new(),
        });
        let (text, images) = cell_context(&cell, 1, &none);
        assert_eq!(
            images,
            vec![Image {
                media_type: "image/png".into(),
                data: "aGk=".into()
            }]
        );
        assert!(text.contains("[attached as image 1]"), "{text}");
        assert!(!text.contains("Figure size"), "{text}");
        assert!(
            text.contains("<output type=\"text/plain\">\n   a\n0  1\n</output>"),
            "{text}"
        );
    }

    #[test]
    fn plotly_figures_use_the_cached_render() {
        let mut cell = Cell::new(CellKind::Code, "fig");
        cell.outputs.push(Output::DisplayData {
            data: media(vec![MediaType::Plotly(serde_json::json!({"data": []}))]),
            metadata: Map::new(),
            display_id: None,
        });
        let png = |_: &serde_json::Value| Some(b"png".to_vec());
        let (_, images) = cell_context(&cell, 1, &png);
        assert_eq!(images, vec![Image::png(b"png")]);
        assert!(cell_context(&cell, 1, &none).1.is_empty());
    }

    #[test]
    fn figures_of_several_cells_are_numbered_through() {
        let figure = || Output::DisplayData {
            data: media(vec![MediaType::Png("aGk=".into())]),
            metadata: Map::new(),
            display_id: None,
        };
        let mut a = Cell::new(CellKind::Code, "a");
        a.outputs.push(figure());
        let mut b = Cell::new(CellKind::Code, "b");
        b.outputs.push(figure());
        let (text, images) = cells_context(&[(2, &a), (5, &b)], &none);
        assert_eq!(images.len(), 2);
        assert!(
            text.contains("<cell number=\"2\"") && text.contains("<cell number=\"5\""),
            "{text}"
        );
        assert!(
            text.contains("[attached as image 1]") && text.contains("[attached as image 2]"),
            "{text}"
        );
    }

    #[test]
    fn long_output_keeps_its_head_and_tail() {
        let text = format!("start{}end", "x".repeat(3 * MAX_OUTPUT_CHARS));
        let cut = clip(&text);
        assert!(cut.starts_with("start") && cut.ends_with("end"));
        assert!(cut.contains("characters left out"));
        assert!(cut.chars().count() < MAX_OUTPUT_CHARS + 60);
    }

    #[test]
    fn the_focused_cell_is_introduced_with_the_notebook() {
        let mut nb = Notebook::empty();
        nb.cells = vec![
            Cell::new(CellKind::Markdown, "# Title"),
            Cell::new(CellKind::Code, "x = 1"),
        ];
        let (text, _) = focus_context(&nb, 1, &none);
        assert!(
            text.starts_with("<saturn-context>\nNotebook Untitled.ipynb"),
            "{text}"
        );
        assert!(
            text.contains("2 cells. The user is looking at cell 2:"),
            "{text}"
        );
        assert!(text.contains("<source>\nx = 1\n</source>"), "{text}");
        assert!(text.ends_with("</saturn-context>"), "{text}");
    }
}
