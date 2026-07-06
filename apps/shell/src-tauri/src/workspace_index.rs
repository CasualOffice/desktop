// On-device workspace RAG (north-star O2): read a local folder and extract
// PLAIN TEXT from each document. Retrieval only needs the text — not
// full-fidelity parsing — so this stays deliberately small and dependency-light
// (a docx is a zip of XML; we pull the text runs out of word/document.xml). The
// extracted text is handed to the webview, which pushes it into the shared
// WorkspaceIndex the AI searches. Nothing leaves the machine.

use std::io::Read;
use std::path::Path;

/// A document's plain text, sent to the webview to index.
#[derive(serde::Serialize)]
pub struct WorkspaceDocDto {
    /// Stable id — the absolute file path.
    pub id: String,
    /// Display name (file name) for citations.
    pub name: String,
    pub text: String,
}

const MAX_FILES: usize = 200;
const MAX_CHARS_PER_FILE: usize = 100_000;

/// Read a folder (non-recursive) and extract plain text from every supported
/// document. Unsupported / empty / unreadable files are skipped.
#[tauri::command]
pub fn read_workspace_folder(path: String) -> Result<Vec<WorkspaceDocDto>, String> {
    let dir = Path::new(&path);
    if !dir.is_dir() {
        return Err(format!("{path} is not a folder"));
    }

    let mut docs = Vec::new();
    for entry in std::fs::read_dir(dir)
        .map_err(|e| format!("read_dir: {e}"))?
        .flatten()
    {
        if docs.len() >= MAX_FILES {
            break;
        }
        let p = entry.path();
        if !p.is_file() {
            continue;
        }
        let name = p
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default()
            .to_string();
        let ext = p
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or_default()
            .to_lowercase();

        let text = match ext.as_str() {
            "docx" => std::fs::read(&p).ok().and_then(|b| docx_to_text(&b).ok()),
            "xlsx" | "xlsm" => std::fs::read(&p).ok().and_then(|b| xlsx_to_text(&b).ok()),
            "txt" | "md" | "markdown" | "text" | "csv" | "tsv" => std::fs::read_to_string(&p).ok(),
            _ => None,
        };

        let Some(text) = text else { continue };
        let trimmed = text.trim();
        if trimmed.is_empty() {
            continue;
        }
        let capped: String = trimmed.chars().take(MAX_CHARS_PER_FILE).collect();
        docs.push(WorkspaceDocDto {
            id: p.to_string_lossy().to_string(),
            name,
            text: capped,
        });
    }
    Ok(docs)
}

/// Extract plain text from a .docx (zip) by reading word/document.xml.
fn docx_to_text(bytes: &[u8]) -> Result<String, String> {
    let mut zip =
        zip::ZipArchive::new(std::io::Cursor::new(bytes)).map_err(|e| format!("zip: {e}"))?;
    let mut xml = String::new();
    zip.by_name("word/document.xml")
        .map_err(|_| "no word/document.xml".to_string())?
        .read_to_string(&mut xml)
        .map_err(|e| format!("read document.xml: {e}"))?;
    Ok(xml_body_to_text(&xml))
}

/// Extract plain text from a .xlsx (zip) via the shared-string table — the
/// labels, headers, and text cells. Enough for retrieval + citation (numbers
/// live in the sheet XML without their column context, so we skip them).
fn xlsx_to_text(bytes: &[u8]) -> Result<String, String> {
    let mut zip =
        zip::ZipArchive::new(std::io::Cursor::new(bytes)).map_err(|e| format!("zip: {e}"))?;
    let mut xml = String::new();
    zip.by_name("xl/sharedStrings.xml")
        .map_err(|_| "no sharedStrings.xml".to_string())?
        .read_to_string(&mut xml)
        .map_err(|e| format!("read sharedStrings.xml: {e}"))?;
    // Each shared string is an <si>; separate them by newline so distinct cells
    // become distinct lines for the chunker.
    Ok(unescape_xml(&strip_tags(&xml.replace("</si>", "\n"))))
}

/// Turn WordprocessingML body XML into plain text: paragraphs → blank lines,
/// breaks/tabs preserved, all other tags stripped, then XML entities decoded.
fn xml_body_to_text(xml: &str) -> String {
    let with_breaks = xml
        .replace("</w:p>", "\n\n")
        .replace("<w:br/>", "\n")
        .replace("<w:br />", "\n")
        .replace("<w:tab/>", "\t")
        .replace("<w:tab />", "\t");
    unescape_xml(&strip_tags(&with_breaks))
}

/// Drop everything between `<` and `>`, keeping only text nodes.
fn strip_tags(s: &str) -> String {
    let mut out = String::with_capacity(s.len() / 2);
    let mut in_tag = false;
    for ch in s.chars() {
        match ch {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ if !in_tag => out.push(ch),
            _ => {}
        }
    }
    out
}

fn unescape_xml(s: &str) -> String {
    s.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_paragraph_text_from_wordml() {
        let xml = r#"<w:document><w:body>
            <w:p><w:r><w:t>Hello world</w:t></w:r></w:p>
            <w:p><w:r><w:t xml:space="preserve">Second </w:t><w:t>paragraph</w:t></w:r></w:p>
        </w:body></w:document>"#;
        let text = xml_body_to_text(xml);
        assert!(text.contains("Hello world"));
        assert!(text.contains("Second paragraph"));
        // Paragraphs are separated by a blank line so the chunker splits them.
        assert!(text.contains("Hello world\n\n"));
    }

    #[test]
    fn decodes_xml_entities() {
        let xml = "<w:p><w:r><w:t>A &amp; B &lt;tag&gt;</w:t></w:r></w:p>";
        assert!(xml_body_to_text(xml).contains("A & B <tag>"));
    }

    #[test]
    fn extracts_shared_strings_from_xlsx() {
        // Mirrors xlsx_to_text's transform on a sharedStrings.xml body, including
        // a multi-run cell (<si> with several <r><t>…).
        let xml = r#"<sst><si><t>Revenue</t></si><si><r><t>Q3 </t></r><r><t>2026</t></r></si></sst>"#;
        let text = unescape_xml(&strip_tags(&xml.replace("</si>", "\n")));
        assert!(text.contains("Revenue"));
        assert!(text.contains("Q3 2026"));
    }
}
