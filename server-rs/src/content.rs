//! The content index: the extracted text of one file version, cached on disk and keyed by path. A
//! search that matches a filename never reads a document; a content search reads only versions whose
//! cached text is missing or stale.

use std::io::Read;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use crate::server::AppState;

pub const SEARCH_MAX_FILE: u64 = 2 << 20;
pub const SEARCH_MAX_TEXT: usize = 256 * 1024;
pub const SEARCH_MAX_SCAN: usize = 20000;

pub fn index_dir(state_dir: &Path) -> PathBuf {
    state_dir.join("index")
}

/// A filesystem-safe name for a path: the path itself would need escaping and could exceed a
/// filename limit on a deep tree.
pub fn index_key(path: &str) -> String {
    let sum = Sha256::digest(path.as_bytes());
    hex::encode(&sum[..16])
}

#[derive(serde::Serialize, serde::Deserialize)]
struct IndexEntry {
    version: String,
    text: String,
}

/// The searchable text of a file, from the cache when the version matches.
pub fn content_text(state: &AppState, path: &str, version: &str) -> String {
    let file = index_dir(&state.state_dir).join(index_key(path));
    if let Ok(bytes) = std::fs::read(&file) {
        if let Ok(cached) = serde_json::from_slice::<IndexEntry>(&bytes) {
            if cached.version == version {
                return cached.text;
            }
        }
    }
    let Ok(physical) = state.safe_path(path, true) else {
        return String::new();
    };
    let Ok(info) = std::fs::metadata(&physical) else {
        return String::new();
    };
    if info.len() > SEARCH_MAX_FILE {
        return String::new();
    }
    let mut text = extract_search_text(&physical);
    if text.len() > SEARCH_MAX_TEXT {
        text.truncate(SEARCH_MAX_TEXT);
    }
    // A failed cache write costs a re-read next time, never a wrong answer.
    if std::fs::create_dir_all(index_dir(&state.state_dir)).is_ok() {
        if let Ok(bytes) = serde_json::to_vec(&IndexEntry {
            version: version.to_string(),
            text: text.clone(),
        }) {
            let _ = std::fs::write(&file, bytes);
        }
    }
    text
}

pub fn drop_index(state: &AppState, path: &str) {
    let _ = std::fs::remove_file(index_dir(&state.state_dir).join(index_key(path)));
}

/// Turn a file into plain text. Only formats with a readable text layer are covered.
pub fn extract_search_text(physical: &Path) -> String {
    let ext = physical
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_lowercase();
    match ext.as_str() {
        "txt" | "md" | "markdown" | "log" | "csv" | "tsv" | "json" | "xml" | "yaml" | "yml"
        | "toml" | "ini" | "js" | "ts" | "jsx" | "tsx" | "css" | "scss" | "html" | "htm"
        | "py" | "go" | "rs" | "java" | "c" | "h" | "cpp" | "cs" | "php" | "rb" | "sh" | "bat"
        | "ps1" | "sql" | "conf" | "env" | "rtf" => std::fs::read(physical)
            .map(|b| String::from_utf8_lossy(&b).into_owned())
            .unwrap_or_default(),
        "docx" | "pptx" | "xlsx" | "odt" | "odp" | "ods" => {
            let Ok(file) = std::fs::File::open(physical) else {
                return String::new();
            };
            let Ok(mut archive) = zip::ZipArchive::new(file) else {
                return String::new();
            };
            let mut out = String::new();
            for i in 0..archive.len() {
                let Ok(member) = archive.by_index(i) else {
                    continue;
                };
                let name = member.name().to_string();
                if name.ends_with("document.xml")
                    || name.ends_with("content.xml")
                    || name.starts_with("xl/sharedStrings")
                    || name.starts_with("ppt/slides/slide")
                {
                    let mut data = Vec::new();
                    let _ = member.take(SEARCH_MAX_TEXT as u64).read_to_end(&mut data);
                    out.push_str(&crate::preview::extract_text(&data));
                    out.push('\n');
                }
            }
            out
        }
        "pdf" => std::fs::read(physical)
            .map(|b| pdf_text(&b))
            .unwrap_or_default(),
        _ => String::new(),
    }
}

/// Find every stream payload, inflate it, and read the text operators. A scanned PDF has no text
/// layer at all and correctly yields nothing.
pub fn pdf_text(bytes: &[u8]) -> String {
    let mut out = String::new();
    for chunk in find_streams(bytes, 64) {
        let mut raw = chunk.to_vec();
        if raw.first() == Some(&0x78) {
            // zlib header: inflate it. Anything else is an image or an uncompressed stream.
            let mut inflated = Vec::new();
            let decoder = flate2::read::ZlibDecoder::new(&raw[..]);
            if decoder.take(SEARCH_MAX_TEXT as u64).read_to_end(&mut inflated).is_err() {
                continue;
            }
            if !inflated.is_empty()
                && !inflated.windows(3).any(|w| w == b" BT")
                && !inflated.starts_with(b"BT")
            {
                continue;
            }
            raw = inflated;
        }
        if !raw.windows(2).any(|w| w == b"BT") {
            continue;
        }
        for text in extract_pdf_strings(&raw, 512) {
            out.push_str(&text);
            out.push(' ');
        }
    }
    out
}

/// The payload of every `stream ... endstream` pair, skipping the EOL that follows `stream`.
fn find_streams(bytes: &[u8], limit: usize) -> Vec<&[u8]> {
    let mut out = Vec::new();
    let mut cursor = 0usize;
    while out.len() < limit {
        let Some(pos) = find(&bytes[cursor..], b"stream") else {
            break;
        };
        let mut start = cursor + pos + b"stream".len();
        if bytes.get(start) == Some(&b'\r') {
            start += 1;
        }
        if bytes.get(start) == Some(&b'\n') {
            start += 1;
        }
        let Some(end_pos) = find(&bytes[start..], b"endstream") else {
            break;
        };
        out.push(&bytes[start..start + end_pos]);
        cursor = start + end_pos + b"endstream".len();
    }
    out
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.len() > haystack.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// Every `(...)` literal in the stream, with the PDF string escapes undone.
fn extract_pdf_strings(bytes: &[u8], limit: usize) -> Vec<String> {
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < bytes.len() && out.len() < limit {
        if bytes[i] != b'(' {
            i += 1;
            continue;
        }
        let mut depth = 1usize;
        let start = i + 1;
        let mut j = start;
        let mut escaped = false;
        while j < bytes.len() {
            match bytes[j] {
                b'\\' if !escaped => {
                    escaped = true;
                    j += 1;
                    continue;
                }
                b'(' if !escaped => depth += 1,
                b')' if !escaped => {
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                }
                _ => {}
            }
            escaped = false;
            j += 1;
        }
        if j >= bytes.len() {
            break;
        }
        let raw = String::from_utf8_lossy(&bytes[start..j]).into_owned();
        out.push(
            raw.replace("\\(", "(")
                .replace("\\)", ")")
                .replace("\\\\", "\\"),
        );
        i = j + 1;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn index_keys_are_stable_and_short() {
        let a = index_key("a/b.pdf");
        assert_eq!(a.len(), 32);
        assert_eq!(a, index_key("a/b.pdf"));
        assert_ne!(a, index_key("a/B.pdf"));
    }

    #[test]
    fn plain_text_is_searchable() {
        let dir = std::env::temp_dir().join(format!("ndrs-idx-{}", crate::auth::new_session_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("note.txt");
        std::fs::write(&file, "hello indexed world").unwrap();
        assert_eq!(extract_search_text(&file), "hello indexed world");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pdf_text_operators_are_read_without_a_text_layer_being_invented() {
        let raw = b"BT /F1 12 Tf (Hello) Tj (Wor\\)ld) Tj ET";
        let text = extract_pdf_strings(raw, 10);
        assert_eq!(text, vec!["Hello".to_string(), "Wor)ld".to_string()]);
        // A body with no BT block yields nothing.
        assert!(pdf_text(b"%PDF-1.4 nothing here").is_empty());
    }
}
