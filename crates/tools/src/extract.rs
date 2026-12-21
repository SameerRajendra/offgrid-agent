//! Text extraction for fs_read: PDF (pdf-extract), Word and PowerPoint
//! (the XML inside the zip), spreadsheets (calamine).

use std::io::{Cursor, Read};
use std::path::Path;

use quick_xml::Reader;
use quick_xml::events::Event;

/// Maximum uncompressed XML size read from a single Office zip part.
const MAX_XML_BYTES: u64 = 32 * 1024 * 1024;

/// Kinds fs_read extracts instead of reading as text.
pub fn is_document(path: &Path) -> bool {
    matches!(ext(path).as_str(), "pdf" | "docx" | "pptx" | "xlsx" | "xlsm" | "xls" | "ods" | "odt")
}

fn ext(path: &Path) -> String {
    path.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase()
}

/// Extracted plain text, or why it failed.
pub fn extract(path: &Path, bytes: &[u8]) -> Result<String, String> {
    let text = match ext(path).as_str() {
        "pdf" => pdf_extract::extract_text_from_mem(bytes).map_err(|e| format!("PDF text extraction failed: {e}"))?,
        "docx" => office_xml(bytes, |n| n == "word/document.xml", "w:t", "w:p")?,
        "odt" => office_xml(bytes, |n| n == "content.xml", "text:p", "text:p")?,
        "pptx" => {
            let mut slides = zip_names(bytes)?.into_iter().filter(|n| n.starts_with("ppt/slides/slide") && n.ends_with(".xml")).collect::<Vec<_>>();
            slides.sort_by_key(|n| n.trim_start_matches("ppt/slides/slide").trim_end_matches(".xml").parse::<u32>().unwrap_or(0));
            let mut out = String::new();
            for (i, name) in slides.iter().enumerate() {
                let t = office_xml(bytes, |n| n == name, "a:t", "a:p")?;
                out.push_str(&format!("## Slide {}\n{}\n\n", i + 1, t.trim()));
            }
            out
        }
        "xlsx" | "xlsm" | "xls" | "ods" => spreadsheet(bytes)?,
        other => return Err(format!("no extractor for .{other}")),
    };
    let cleaned: String = text.lines().map(str::trim_end).collect::<Vec<_>>().join("\n");
    if cleaned.trim().is_empty() {
        return Err("the document has no extractable text (it may be scanned images)".into());
    }
    Ok(cleaned)
}

fn zip_names(bytes: &[u8]) -> Result<Vec<String>, String> {
    let z = zip::ZipArchive::new(Cursor::new(bytes)).map_err(|e| format!("not a valid Office file: {e}"))?;
    Ok(z.file_names().filter_map(Result::ok).map(|n| n.into_owned()).collect())
}

/// Concatenates the text of `text_tag` elements, with a newline after each `para_tag`.
fn office_xml(bytes: &[u8], pick: impl Fn(&str) -> bool, text_tag: &str, para_tag: &str) -> Result<String, String> {
    let mut z = zip::ZipArchive::new(Cursor::new(bytes)).map_err(|e| format!("not a valid Office file: {e}"))?;
    let name = z.file_names().filter_map(Result::ok).find(|n| pick(n)).map(|n| n.into_owned()).ok_or("document part not found")?;
    let mut xml = String::new();
    let entry = z.by_name(&name).map_err(|e| e.to_string())?;
    let read = entry.take(MAX_XML_BYTES + 1).read_to_string(&mut xml).map_err(|e| e.to_string())?;
    if read as u64 > MAX_XML_BYTES {
        return Err(format!("{name} decompresses to more than {} MB; refusing to read it", MAX_XML_BYTES / (1024 * 1024)));
    }
    let mut r = Reader::from_str(&xml);
    let mut out = String::new();
    let mut in_text = false;
    loop {
        match r.read_event() {
            Ok(Event::Start(e)) if AsRef::<str>::as_ref(&e.name()) == text_tag || (text_tag == "text:p" && AsRef::<str>::as_ref(&e.name()) == "text:h") => {
                in_text = true
            }
            Ok(Event::End(e)) if AsRef::<str>::as_ref(&e.name()) == text_tag || (text_tag == "text:p" && AsRef::<str>::as_ref(&e.name()) == "text:h") => {
                in_text = false;
                if text_tag == para_tag {
                    out.push('\n');
                }
            }
            Ok(Event::End(e)) if AsRef::<str>::as_ref(&e.name()) == para_tag => out.push('\n'),
            Ok(Event::Empty(e)) if matches!(AsRef::<str>::as_ref(&e.name()), "w:tab" | "a:tab") => out.push('\t'),
            Ok(Event::Empty(e)) if matches!(AsRef::<str>::as_ref(&e.name()), "w:br" | "a:br") => out.push('\n'),
            Ok(Event::Text(t)) if in_text => out.push_str(&t),
            Ok(Event::GeneralRef(g)) if in_text => {
                if let Some(s) = decode_xml_ref(&g) {
                    out.push_str(&s);
                }
            }
            Ok(Event::Eof) => break,
            Err(e) => return Err(format!("bad XML in {name}: {e}")),
            _ => {}
        }
    }
    Ok(out)
}

fn decode_xml_ref(g: &str) -> Option<String> {
    match g {
        "amp" => Some("&".into()),
        "lt" => Some("<".into()),
        "gt" => Some(">".into()),
        "quot" => Some("\"".into()),
        "apos" => Some("'".into()),
        s if s.starts_with("#x") || s.starts_with("#X") => u32::from_str_radix(&s[2..], 16).ok().and_then(char::from_u32).map(|c| c.to_string()),
        s if s.starts_with('#') => s[1..].parse::<u32>().ok().and_then(char::from_u32).map(|c| c.to_string()),
        _ => None,
    }
}

fn spreadsheet(bytes: &[u8]) -> Result<String, String> {
    use calamine::{Reader as _, open_workbook_auto_from_rs};
    let mut wb = open_workbook_auto_from_rs(Cursor::new(bytes.to_vec())).map_err(|e| format!("cannot open spreadsheet: {e}"))?;
    let mut out = String::new();
    for name in wb.sheet_names().to_vec() {
        let Ok(range) = wb.worksheet_range(&name) else { continue };
        out.push_str(&format!("## Sheet: {name}\n"));
        for row in range.rows() {
            let cells: Vec<String> = row
                .iter()
                .map(|c| {
                    let s = c.to_string();
                    if s.contains(',') || s.contains('"') { format!("\"{}\"", s.replace('"', "\"\"")) } else { s }
                })
                .collect();
            out.push_str(&cells.join(","));
            out.push('\n');
        }
        out.push('\n');
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn docx(body_xml: &str) -> Vec<u8> {
        let mut buf = Cursor::new(Vec::new());
        {
            let mut z = zip::ZipWriter::new(&mut buf);
            z.start_file("word/document.xml", zip::write::SimpleFileOptions::default()).unwrap();
            write!(z, r#"<?xml version="1.0"?><w:document xmlns:w="x"><w:body>{body_xml}</w:body></w:document>"#).unwrap();
            z.finish().unwrap();
        }
        buf.into_inner()
    }

    #[test]
    fn word_paragraphs_and_entities() {
        let b = docx(r#"<w:p><w:r><w:t>Quarterly </w:t></w:r><w:r><w:t>report</w:t></w:r></w:p><w:p><w:r><w:t>R&amp;D up 5% &#8212; Q3&#x2019;s best</w:t></w:r></w:p>"#);
        let t = extract(Path::new("a.docx"), &b).unwrap();
        assert_eq!(t, "Quarterly report\nR&D up 5% \u{2014} Q3\u{2019}s best");
        assert!(is_document(Path::new("X.PDF")) && !is_document(Path::new("a.txt")));
        assert!(extract(Path::new("a.docx"), b"not a zip").is_err());
    }
}
