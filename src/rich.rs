//! Copied text with its formatting and pictures, for viewers that can take it (`rc`). They
//! have the plain text already: this replaces it once the pictures are ready.
use base64::Engine;
use std::fmt::Write;

/// Largest message, as the viewer's limit for clipboard transfers.
pub const MAX_MESSAGE: usize = 15 << 20;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Run {
    pub text: String,
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
    pub strike: bool,
    pub link: Option<String>,
}

pub enum Piece {
    Text(Run),
    Picture { mime: &'static str, data: Vec<u8> },
}

/// 0x08, the lengths of text and HTML (u32), both, and the first picture as PNG if there
/// is one. The picture is left out if all of it would be too large.
pub fn message(text: &str, html: &str, png: Option<&[u8]>) -> Option<Vec<u8>> {
    let size = 9 + text.len() + html.len();
    if size > MAX_MESSAGE {
        return None;
    }
    let png = png.filter(|p| size + p.len() <= MAX_MESSAGE).unwrap_or(&[]);
    let mut msg = Vec::with_capacity(size + png.len());
    msg.push(0x08);
    msg.extend_from_slice(&(text.len() as u32).to_be_bytes());
    msg.extend_from_slice(&(html.len() as u32).to_be_bytes());
    msg.extend_from_slice(text.as_bytes());
    msg.extend_from_slice(html.as_bytes());
    msg.extend_from_slice(png);
    Some(msg)
}

pub fn to_html(pieces: Vec<Piece>) -> String {
    let mut out = String::from("<meta charset=\"utf-8\">");
    // The lists open at this point, outermost first.
    let mut lists: Vec<&str> = Vec::new();
    for mut line in lines(pieces) {
        let Some((level, number)) = take_marker(&mut line) else {
            close(&mut out, &mut lists, 0);
            out.push_str("<p style=\"margin:0\">");
            write_line(&mut out, &line);
            out.push_str("</p>");
            continue;
        };
        let tag = if number.is_some() { "ol" } else { "ul" };
        close(&mut out, &mut lists, level);
        if lists.len() == level && lists.last() != Some(&tag) {
            close(&mut out, &mut lists, level - 1);
        }
        if lists.len() == level {
            out.push_str("</li><li>");
        }
        while lists.len() < level {
            match number.filter(|&n| n != 1 && lists.len() + 1 == level) {
                Some(n) => write!(out, "<{tag} start=\"{n}\"><li>").unwrap(),
                None => write!(out, "<{tag}><li>").unwrap(),
            }
            lists.push(tag);
        }
        write_line(&mut out, &line);
    }
    close(&mut out, &mut lists, 0);
    out
}

/// Ends lists until `level` of them are open.
fn close(out: &mut String, lists: &mut Vec<&str>, level: usize) {
    while lists.len() > level {
        write!(out, "</li></{}>", lists.pop().unwrap()).unwrap();
    }
}

fn lines(pieces: Vec<Piece>) -> Vec<Vec<Piece>> {
    let mut lines = vec![Vec::new()];
    for piece in pieces {
        let run = match piece {
            Piece::Text(run) => run,
            picture => {
                lines.last_mut().unwrap().push(picture);
                continue;
            }
        };
        let text = run.text.replace("\r\n", "\n");
        for (i, part) in text.split(['\n', '\r', '\u{2029}']).enumerate() {
            if i > 0 {
                lines.push(Vec::new());
            }
            // Placeholders of what isn't a picture, such as an attached document.
            let part = part.replace('\u{fffc}', "");
            if !part.is_empty() {
                lines.last_mut().unwrap().push(Piece::Text(Run {
                    text: part,
                    ..run.clone()
                }));
            }
        }
    }
    if lines.last().is_some_and(|l| l.is_empty()) {
        lines.pop();
    }
    lines
}

/// Removes what macOS puts before a list item (tabs, a bullet or number, a tab) and returns
/// how deep the item is, and its number.
fn take_marker(line: &mut [Piece]) -> Option<(usize, Option<u32>)> {
    let start: String = line
        .iter()
        .map_while(|p| match p {
            Piece::Text(r) => Some(r.text.as_str()),
            Piece::Picture { .. } => None,
        })
        .flat_map(str::chars)
        .take(24)
        .collect();
    let level = start.chars().take_while(|&c| c == '\t').count();
    let marker = start[level..].split_once('\t')?.0;
    let number = marker.strip_suffix(['.', ')']).and_then(|n| n.parse().ok());
    let bullet = matches!(marker, "•" | "◦" | "▪" | "■" | "⁃" | "-" | "–" | "*");
    if level == 0 || level > 8 || (number.is_none() && !bullet) {
        return None;
    }
    let mut left = level + marker.chars().count() + 1;
    for piece in line.iter_mut() {
        let Piece::Text(run) = piece else { break };
        let n = left.min(run.text.chars().count());
        run.text = run.text.chars().skip(n).collect();
        left -= n;
        if left == 0 {
            break;
        }
    }
    Some((level, number))
}

fn write_line(out: &mut String, line: &[Piece]) {
    let start = out.len();
    for piece in line {
        match piece {
            Piece::Picture { mime, data } => {
                write!(out, "<img src=\"data:{mime};base64,").unwrap();
                base64::engine::general_purpose::STANDARD.encode_string(data, out);
                out.push_str("\" style=\"max-width:100%\">");
            }
            Piece::Text(run) if !run.text.is_empty() => write_run(out, run),
            Piece::Text(_) => {}
        }
    }
    if out.len() == start {
        out.push_str("<br>");
    }
}

fn write_run(out: &mut String, run: &Run) {
    let link = run.link.as_deref().filter(|l| {
        let l = l.to_ascii_lowercase();
        ["http://", "https://", "mailto:", "tel:"]
            .iter()
            .any(|s| l.starts_with(s))
    });
    if let Some(link) = link {
        out.push_str("<a href=\"");
        escape(out, link);
        out.push_str("\">");
    }
    let tags = [
        (run.bold, "b"),
        (run.italic, "i"),
        // Links look underlined anyway.
        (run.underline && link.is_none(), "u"),
        (run.strike, "s"),
    ];
    for (_, tag) in tags.iter().filter(|t| t.0) {
        write!(out, "<{tag}>").unwrap();
    }
    escape(out, &run.text);
    for (_, tag) in tags.iter().rev().filter(|t| t.0) {
        write!(out, "</{tag}>").unwrap();
    }
    if link.is_some() {
        out.push_str("</a>");
    }
}

fn escape(out: &mut String, text: &str) {
    let mut space = false;
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\t' => out.push_str("&emsp;"),
            '\u{2028}' => out.push_str("<br>"),
            // HTML would show several spaces as one.
            ' ' if space => out.push_str("&nbsp;"),
            c => out.push(c),
        }
        space = c == ' ' && !space;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(text: &str) -> Piece {
        Piece::Text(Run {
            text: text.into(),
            ..Default::default()
        })
    }

    fn html(pieces: Vec<Piece>) -> String {
        to_html(pieces)
            .replace("<meta charset=\"utf-8\">", "")
            .replace("<p style=\"margin:0\">", "<p>")
    }

    #[test]
    fn keeps_text_and_pictures_in_order() {
        let picture = |b: &[u8]| Piece::Picture {
            mime: "image/png",
            data: b.to_vec(),
        };
        let got = html(vec![
            text("one\n"),
            picture(b"abc"),
            text("\n\ntwo "),
            picture(b"d"),
            text("\u{fffc} three\n"),
        ]);
        assert_eq!(
            got,
            "<p>one</p><p><img src=\"data:image/png;base64,YWJj\" style=\"max-width:100%\"></p>\
             <p><br></p><p>two <img src=\"data:image/png;base64,ZA==\" style=\"max-width:100%\"> \
             three</p>"
        );
    }

    #[test]
    fn keeps_formatting_and_escapes_the_rest() {
        let got = html(vec![
            Piece::Text(Run {
                text: "a<b".into(),
                bold: true,
                italic: true,
                ..Default::default()
            }),
            Piece::Text(Run {
                text: "x  y\tz".into(),
                underline: true,
                link: Some("https://example.com/?a=1&b=\"".into()),
                ..Default::default()
            }),
            Piece::Text(Run {
                text: "no".into(),
                link: Some("javascript:alert(1)".into()),
                ..Default::default()
            }),
        ]);
        assert_eq!(
            got,
            "<p><b><i>a&lt;b</i></b><a href=\"https://example.com/?a=1&amp;b=&quot;\">\
             x &nbsp;y&emsp;z</a>no</p>"
        );
    }

    #[test]
    fn turns_markers_into_lists() {
        assert_eq!(
            html(vec![text(
                "\t•\tone\n\t•\ttwo\n\t\t◦\tin\n\t•\tthree\n\t3.\tc\n\t4.\td\nend\n\tindented"
            )]),
            "<ul><li>one</li><li>two<ul><li>in</li></ul></li><li>three</li></ul>\
             <ol start=\"3\"><li>c</li><li>d</li></ol><p>end</p><p>&emsp;indented</p>"
        );
    }

    #[test]
    fn leaves_the_picture_out_of_a_message_that_is_too_large() {
        let msg = message("té", "<b>", Some(b"png")).unwrap();
        assert_eq!(msg, b"\x08\0\0\0\x03\0\0\0\x03t\xc3\xa9<b>png");
        let png = vec![0; MAX_MESSAGE];
        assert_eq!(message("", "a", Some(&png)).unwrap().len(), 10);
        assert!(message("", &"a".repeat(MAX_MESSAGE), None).is_none());
    }
}
