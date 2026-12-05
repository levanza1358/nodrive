//! Office preview. A docx/pptx/odt/odp becomes plain text, and an xlsx/ods becomes the cell grid, both
//! as JSON the web client can draw. The bytes never leave the server, so no converter runs in the
//! browser and no old binary Office format has to be handled: those answer "unsupported" instead of
//! producing a broken preview.

use std::io::Read;
use std::path::Path;

use axum::body::Body;
use axum::http::{Method, Request};
use axum::response::Response;
use serde_json::{json, Value};

use crate::http::error_json;
use crate::paths::clean_path;
use crate::server::AppState;

const PREVIEW_MAX_ROWS: usize = 400;
const PREVIEW_MAX_COLS: usize = 40;
const PREVIEW_MAX_TEXT: usize = 200 * 1024;

fn extension(path: &Path) -> String {
    path.extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_lowercase()
}

#[derive(Debug)]
pub enum PreviewError {
    Unsupported,
    Read(String),
}

/// Render an Office document as the JSON the client draws.
pub fn preview_file(path: &Path) -> Result<Value, PreviewError> {
    match extension(path).as_str() {
        ext @ ("docx" | "pptx" | "odt" | "odp") => {
            let file = std::fs::File::open(path).map_err(|e| PreviewError::Read(e.to_string()))?;
            let mut archive =
                zip::ZipArchive::new(file).map_err(|e| PreviewError::Read(e.to_string()))?;
            let part = match ext {
                "pptx" => "ppt/presentation.xml",
                "odt" | "odp" => "content.xml",
                _ => "word/document.xml",
            };
            let data = zip_part(&mut archive, part).ok_or_else(|| {
                PreviewError::Read(format!("missing part {part}"))
            })?;
            let mut text = extract_text(&data);
            if text.len() > PREVIEW_MAX_TEXT {
                text.truncate(PREVIEW_MAX_TEXT);
                text.push_str("\n…");
            }
            Ok(json!({"kind": "text", "text": text}))
        }
        "xlsx" | "ods" => {
            let ods = extension(path) == "ods";
            let file = std::fs::File::open(path).map_err(|e| PreviewError::Read(e.to_string()))?;
            let mut archive =
                zip::ZipArchive::new(file).map_err(|e| PreviewError::Read(e.to_string()))?;
            let sheets = if ods {
                ods_tables(&mut archive)?
            } else {
                xlsx_tables(&mut archive)?
            };
            Ok(json!({"kind": "sheet", "sheets": sheets}))
        }
        _ => Err(PreviewError::Unsupported),
    }
}

/// `GET /api/v1/preview/<path>`.
pub async fn endpoint(state: &AppState, req: Request<Body>) -> Response {
    if req.method() != Method::GET {
        return crate::http::method_not_allowed("GET required");
    }
    let path = req.uri().path().to_string();
    let rest = path.trim_start_matches("/api/v1/preview");
    let rest = rest.trim_start_matches('/').to_string();
    endpoint_path(state, req, &rest).await
}

pub async fn endpoint_path(state: &AppState, req: Request<Body>, raw: &str) -> Response {
    if req.method() != Method::GET {
        return crate::http::method_not_allowed("GET required");
    }
    let Ok(path) = clean_path(raw) else {
        return error_json(400, "invalid_path", "invalid path");
    };
    if path.is_empty() {
        return error_json(400, "invalid_path", "invalid path");
    }
    let path = state.canonical(&path);
    let live = {
        let meta = state.meta.lock().unwrap();
        meta.files.get(&path).map(|s| !s.deleted).unwrap_or(false)
    };
    if !live {
        return error_json(404, "not_found", "file not found");
    }
    let Ok(physical) = state.safe_path(&path, true) else {
        return error_json(400, "invalid_path", "invalid path");
    };
    match preview_file(&physical) {
        Ok(value) => crate::http::write_json(200, &value),
        Err(PreviewError::Unsupported) => error_json(
            415,
            "unsupported_file",
            "Preview is not available for this file type.",
        ),
        Err(PreviewError::Read(_)) => error_json(
            422,
            "preview_failed",
            "This file could not be read for preview.",
        ),
    }
}

/// Read one member of the archive, capped at 16 MiB: a hostile document must not be able to make the
/// preview allocate without bound.
fn zip_part(archive: &mut zip::ZipArchive<std::fs::File>, name: &str) -> Option<Vec<u8>> {
    let member = archive.by_name(name).ok()?;
    let mut data = Vec::new();
    member.take(16 << 20).read_to_end(&mut data).ok()?;
    Some(data)
}

/// Pull the run text out of an OOXML/ODF document. Word, PowerPoint and both OpenDocument text
/// formats use the same element names for this, so one walker covers all four.
pub fn extract_text(data: &[u8]) -> String {
    use quick_xml::events::Event;
    use quick_xml::Reader;

    let mut reader = Reader::from_reader(data);
    reader.config_mut().trim_text(false);
    let mut out = String::new();
    let mut in_text = false;
    let mut buf = Vec::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => match local_name(e.name().as_ref()) {
                "p" => {
                    if !out.is_empty() {
                        out.push('\n');
                    }
                }
                "t" | "span" => in_text = true,
                "tab" => out.push('\t'),
                "s" => out.push(' '),
                "br" | "line-break" => out.push('\n'),
                _ => {}
            },
            Ok(Event::Text(e)) => {
                if in_text {
                    if let Ok(text) = e.unescape() {
                        out.push_str(&text);
                    }
                }
            }
            Ok(Event::End(e)) => {
                if matches!(local_name(e.name().as_ref()), "t" | "span") {
                    in_text = false;
                }
            }
            Ok(Event::Eof) => break,
            Err(_) => break,
            _ => {}
        }
        buf.clear();
        if out.len() > PREVIEW_MAX_TEXT * 2 {
            break;
        }
    }
    out.trim_end().to_string()
}

fn local_name(raw: &[u8]) -> &str {
    let name = match raw.iter().position(|b| *b == b':') {
        Some(i) => &raw[i + 1..],
        None => raw,
    };
    std::str::from_utf8(name).unwrap_or("")
}

#[derive(serde::Serialize)]
struct PreviewTable {
    name: String,
    rows: Vec<Vec<String>>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    more: bool,
}

fn xlsx_tables(
    archive: &mut zip::ZipArchive<std::fs::File>,
) -> Result<Vec<PreviewTable>, PreviewError> {
    use quick_xml::events::Event;
    use quick_xml::Reader;

    let book = zip_part(archive, "xl/workbook.xml")
        .ok_or_else(|| PreviewError::Read("missing xl/workbook.xml".into()))?;

    // Sheets in order, with the relationship id that points at each one's XML.
    let mut sheets: Vec<(String, String)> = Vec::new();
    let mut reader = Reader::from_reader(book.as_slice());
    let mut buf = Vec::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) | Ok(Event::Empty(e)) => {
                if local_name(e.name().as_ref()) == "sheet" {
                    let mut name = String::new();
                    let mut rid = String::new();
                    for attr in e.attributes().flatten() {
                        let key = local_name(attr.key.as_ref()).to_string();
                        let value = String::from_utf8_lossy(&attr.value).into_owned();
                        if key == "name" {
                            name = value;
                        } else if key == "id" {
                            rid = value;
                        }
                    }
                    sheets.push((name, rid));
                }
            }
            Ok(Event::Eof) => break,
            Err(e) => return Err(PreviewError::Read(e.to_string())),
            _ => {}
        }
        buf.clear();
    }

    let mut shared: Vec<String> = Vec::new();
    if let Some(raw) = zip_part(archive, "xl/sharedStrings.xml") {
        let mut reader = Reader::from_reader(raw.as_slice());
        let mut buf = Vec::new();
        let mut current: Option<String> = None;
        let mut depth_text = false;
        loop {
            match reader.read_event_into(&mut buf) {
                Ok(Event::Start(e)) => match local_name(e.name().as_ref()) {
                    "si" => current = Some(String::new()),
                    "t" => depth_text = true,
                    _ => {}
                },
                Ok(Event::Text(e)) if depth_text => {
                    if let (Some(text), Ok(value)) = (current.as_mut(), e.unescape()) {
                        text.push_str(&value);
                    }
                }
                Ok(Event::End(e)) => match local_name(e.name().as_ref()) {
                    "si" => {
                        shared.push(current.take().unwrap_or_default());
                    }
                    "t" => depth_text = false,
                    _ => {}
                },
                Ok(Event::Eof) => break,
                Err(_) => break,
                _ => {}
            }
            buf.clear();
        }
    }

    let mut targets: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    if let Some(raw) = zip_part(archive, "xl/_rels/workbook.xml.rels") {
        let mut reader = Reader::from_reader(raw.as_slice());
        let mut buf = Vec::new();
        loop {
            match reader.read_event_into(&mut buf) {
                Ok(Event::Start(e)) | Ok(Event::Empty(e)) => {
                    if local_name(e.name().as_ref()) == "Relationship" {
                        let mut id = String::new();
                        let mut target = String::new();
                        for attr in e.attributes().flatten() {
                            let key = local_name(attr.key.as_ref()).to_string();
                            let value = String::from_utf8_lossy(&attr.value).into_owned();
                            if key == "Id" {
                                id = value;
                            } else if key == "Target" {
                                target = value;
                            }
                        }
                        let target = target.trim_start_matches('/');
                        let target = if target.starts_with("xl/") {
                            target.to_string()
                        } else {
                            format!("xl/{target}")
                        };
                        targets.insert(id, target);
                    }
                }
                Ok(Event::Eof) => break,
                Err(_) => break,
                _ => {}
            }
            buf.clear();
        }
    }

    let mut tables = Vec::new();
    for (name, rid) in sheets {
        let Some(target) = targets.get(&rid) else {
            continue;
        };
        let Some(raw) = zip_part(archive, target) else {
            continue;
        };
        let rows = parse_xlsx_sheet(&raw, &shared);
        tables.push(PreviewTable {
            name,
            rows: rows.0,
            more: rows.1,
        });
    }
    Ok(tables)
}

fn parse_xlsx_sheet(raw: &[u8], shared: &[String]) -> (Vec<Vec<String>>, bool) {
    use quick_xml::events::Event;
    use quick_xml::Reader;

    let mut reader = Reader::from_reader(raw);
    reader.config_mut().trim_text(false);
    let mut rows: Vec<Vec<String>> = Vec::new();
    let mut more = false;
    let mut cells: Vec<String> = Vec::new();
    let mut in_row = false;
    let mut cell_ref = String::new();
    let mut cell_type = String::new();
    let mut value = String::new();
    let mut inline = String::new();
    let mut capture = "";
    let mut buf = Vec::new();

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => match local_name(e.name().as_ref()) {
                "row" => {
                    if rows.len() >= PREVIEW_MAX_ROWS {
                        more = true;
                        break;
                    }
                    in_row = true;
                    cells.clear();
                }
                "c" => {
                    cell_ref.clear();
                    cell_type.clear();
                    value.clear();
                    inline.clear();
                    for attr in e.attributes().flatten() {
                        let key = local_name(attr.key.as_ref()).to_string();
                        let data = String::from_utf8_lossy(&attr.value).into_owned();
                        if key == "r" {
                            cell_ref = data;
                        } else if key == "t" {
                            cell_type = data;
                        }
                    }
                }
                "v" => capture = "v",
                "t" if cell_type == "inlineStr" => capture = "t",
                _ => {}
            },
            Ok(Event::Text(e)) => {
                if !capture.is_empty() {
                    if let Ok(text) = e.unescape() {
                        if capture == "v" {
                            value.push_str(&text);
                        } else {
                            inline.push_str(&text);
                        }
                    }
                }
            }
            Ok(Event::End(e)) => match local_name(e.name().as_ref()) {
                "v" | "t" => capture = "",
                "c" => {
                    if cells.len() >= PREVIEW_MAX_COLS {
                        more = true;
                    } else {
                        let col = column_index(&cell_ref);
                        let text = match cell_type.as_str() {
                            "s" => shared
                                .get(value.trim().parse::<usize>().unwrap_or(usize::MAX))
                                .cloned()
                                .unwrap_or_default(),
                            "inlineStr" => inline.clone(),
                            _ => value.clone(),
                        };
                        while cells.len() < col && cells.len() < PREVIEW_MAX_COLS {
                            cells.push(String::new());
                        }
                        if cells.len() < PREVIEW_MAX_COLS {
                            cells.push(text);
                        } else {
                            more = true;
                        }
                    }
                }
                "row" => {
                    if in_row {
                        rows.push(std::mem::take(&mut cells));
                        in_row = false;
                    }
                }
                _ => {}
            },
            Ok(Event::Eof) => break,
            Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    (rows, more)
}

/// "AB12" → 27. A reference with no leading letters is column zero.
pub fn column_index(reference: &str) -> usize {
    let mut n = 0usize;
    for b in reference.bytes() {
        if !b.is_ascii_uppercase() {
            break;
        }
        n = n * 26 + (b - b'A' + 1) as usize;
    }
    n.saturating_sub(1)
}

fn ods_tables(
    archive: &mut zip::ZipArchive<std::fs::File>,
) -> Result<Vec<PreviewTable>, PreviewError> {
    use quick_xml::events::Event;
    use quick_xml::Reader;

    let raw = zip_part(archive, "content.xml")
        .ok_or_else(|| PreviewError::Read("missing content.xml".into()))?;
    let mut reader = Reader::from_reader(raw.as_slice());
    reader.config_mut().trim_text(false);
    let mut tables: Vec<PreviewTable> = Vec::new();
    let mut rows: Vec<Vec<String>> = Vec::new();
    let mut cells: Vec<String> = Vec::new();
    let mut in_table = false;
    let mut in_cell = false;
    let mut cell_repeat = 1usize;
    let mut cell_value = String::new();
    let mut cell_text = String::new();
    let mut more = false;
    let mut capture = false;
    let mut buf = Vec::new();

    // A row repeats too: `table:number-rows-repeated` is what an ODS uses for a long empty tail.
    let mut row_repeat = 1usize;

    loop {
        let event = match reader.read_event_into(&mut buf) {
            Ok(e) => e,
            Err(_) => break,
        };
        let self_closing = matches!(&event, Event::Empty(_));
        match event {
            Event::Start(e) | Event::Empty(e) => {
                match local_name(e.name().as_ref()) {
                    "table" => {
                        in_table = true;
                        rows.clear();
                        more = false;
                        let name = e
                            .attributes()
                            .flatten()
                            .find(|a| local_name(a.key.as_ref()) == "name")
                            .map(|a| String::from_utf8_lossy(&a.value).into_owned())
                            .unwrap_or_default();
                        tables.push(PreviewTable {
                            name,
                            rows: Vec::new(),
                            more: false,
                        });
                    }
                    "table-row" => {
                        cell_repeat = 1;
                        row_repeat = 1;
                        for attr in e.attributes().flatten() {
                            if local_name(attr.key.as_ref()) == "number-rows-repeated" {
                                row_repeat = String::from_utf8_lossy(&attr.value)
                                    .parse()
                                    .unwrap_or(1)
                                    .max(1);
                            }
                        }
                    }
                    "table-cell" => {
                        in_cell = !self_closing;
                        cell_value.clear();
                        cell_text.clear();
                        cell_repeat = 1;
                        for attr in e.attributes().flatten() {
                            let key = local_name(attr.key.as_ref()).to_string();
                            let data = String::from_utf8_lossy(&attr.value).into_owned();
                            if key == "number-columns-repeated" {
                                cell_repeat = data.parse().unwrap_or(1).max(1);
                            } else if key == "value" {
                                cell_value = data;
                            }
                        }
                        if self_closing {
                            push_cell(&mut cells, &mut more, cell_repeat, &cell_text, &cell_value);
                        }
                    }
                    "p" if in_cell => {
                        if !cell_text.is_empty() {
                            cell_text.push('\n');
                        }
                        capture = true;
                    }
                    _ => {}
                }
            }
            Event::Text(e) if capture => {
                if let Ok(text) = e.unescape() {
                    cell_text.push_str(&text);
                }
            }
            Event::End(e) => match local_name(e.name().as_ref()) {
                "p" => capture = false,
                "table-cell" => {
                    push_cell(&mut cells, &mut more, cell_repeat, &cell_text, &cell_value);
                    in_cell = false;
                }
                "table-row" => {
                    for _ in 0..row_repeat {
                        if rows.len() >= PREVIEW_MAX_ROWS {
                            more = true;
                            break;
                        }
                        rows.push(std::mem::take(&mut cells));
                    }
                    cells.clear();
                }
                "table" => {
                    if in_table {
                        if let Some(last) = tables.last_mut() {
                            last.rows = std::mem::take(&mut rows);
                            last.more = more;
                        }
                        in_table = false;
                    }
                }
                _ => {}
            },
            Event::Eof => break,
            _ => {}
        }
        buf.clear();
    }
    Ok(tables)
}

/// Append one cell, honouring the repeat count but never past the column cap.
fn push_cell(cells: &mut Vec<String>, more: &mut bool, repeat: usize, text: &str, value: &str) {
    let content = if text.is_empty() { value } else { text };
    let room = PREVIEW_MAX_COLS.saturating_sub(cells.len());
    for _ in 0..repeat.min(room) {
        cells.push(content.to_string());
    }
    if repeat > room {
        *more = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cell_references_become_columns() {
        assert_eq!(column_index("A1"), 0);
        assert_eq!(column_index("B2"), 1);
        assert_eq!(column_index("AB12"), 27);
        assert_eq!(column_index(""), 0);
    }

    #[test]
    fn document_text_keeps_paragraph_breaks() {
        let xml = br#"<w:document><w:body>
            <w:p><w:r><w:t>Rekap anggaran</w:t></w:r></w:p>
            <w:p><w:r><w:t>baris kedua</w:t></w:r></w:p>
        </w:body></w:document>"#;
        let text = extract_text(xml);
        assert!(text.contains("Rekap anggaran"), "{text}");
        assert!(text.contains("baris kedua"), "{text}");
        assert!(text.contains('\n'), "{text}");
    }
}
