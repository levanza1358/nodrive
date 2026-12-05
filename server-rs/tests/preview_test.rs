//! Parity with the Go suite that used to live in `server/preview_test.go`: a workbook becomes a cell grid, a document becomes text, and
//! anything else is refused rather than half-rendered.

mod common;

use std::io::Write;

use common::test_server;

/// Build a zip from parts, which is what every Office file really is.
fn zip_bytes(parts: &[(&str, &str)]) -> Vec<u8> {
    let mut buf = Vec::new();
    {
        let mut writer = zip::ZipWriter::new(std::io::Cursor::new(&mut buf));
        let options: zip::write::SimpleFileOptions = Default::default();
        for (name, body) in parts {
            writer.start_file(*name, options).unwrap();
            writer.write_all(body.as_bytes()).unwrap();
        }
        writer.finish().unwrap();
    }
    buf
}

async fn preview(t: &common::TestServer, path: &str) -> common::Reply {
    t.send("GET", &format!("/api/v1/preview/{path}"), "").await
}

#[tokio::test]
async fn preview_workbook_cells() {
    let t = test_server();
    let body = zip_bytes(&[
        (
            "xl/workbook.xml",
            r#"<workbook><sheets><sheet name="Rekap" sheetId="1" r:id="rId1"/></sheets></workbook>"#,
        ),
        (
            "xl/_rels/workbook.xml.rels",
            r#"<Relationships><Relationship Id="rId1" Target="worksheets/sheet1.xml"/></Relationships>"#,
        ),
        (
            "xl/sharedStrings.xml",
            "<sst><si><t>Bottle</t></si><si><r><t>Total</t></r><r><t> Rp</t></r></si></sst>",
        ),
        (
            "xl/worksheets/sheet1.xml",
            r#"<worksheet><sheetData><row r="1"><c r="A1" t="s"><v>0</v></c><c r="C1" t="s"><v>1</v></c></row><row r="2"><c r="A2"><v>2</v></c><c r="B2" t="inlineStr"><is><t>note</t></is></c></row></sheetData></worksheet>"#,
        ),
    ]);
    // The upload body is not UTF-8, so it goes through the byte path rather than the string helper.
    let reply = common::send_bytes(
        &t.state,
        "PUT",
        "/api/v1/files/rab.xlsx",
        body,
        &[("if-none-match", "*")],
    )
    .await;
    assert_eq!(reply.status, 200, "upload: {}", reply.text());

    let out = preview(&t, "rab.xlsx").await;
    assert_eq!(out.status, 200, "preview: {}", out.text());
    let json = out.json();
    assert_eq!(json["kind"], "sheet");
    let sheets = json["sheets"].as_array().unwrap();
    assert_eq!(sheets.len(), 1, "unexpected preview: {}", out.text());
    assert_eq!(sheets[0]["name"], "Rekap");
    let rows = sheets[0]["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 2, "want 2 rows, got {rows:?}");
    assert_eq!(rows[0][0], "Bottle");
    assert_eq!(rows[0][2], "Total Rp", "shared strings misplaced: {}", rows[0]);
    assert_eq!(rows[1][0], "2");
    assert_eq!(rows[1][1], "note");
}

#[tokio::test]
async fn preview_document_text() {
    let t = test_server();
    let body = zip_bytes(&[(
        "word/document.xml",
        "<document><body><w:p><w:r><w:t>Rekap anggaran</w:t></w:r></w:p><w:p><w:r><w:t>baris kedua</w:t></w:r></w:p></body></document>",
    )]);
    let reply = common::send_bytes(
        &t.state,
        "PUT",
        "/api/v1/files/catatan.docx",
        body,
        &[("if-none-match", "*")],
    )
    .await;
    assert_eq!(reply.status, 200, "upload: {}", reply.text());

    let out = preview(&t, "catatan.docx").await;
    assert_eq!(out.status, 200, "preview: {}", out.text());
    let json = out.json();
    assert_eq!(json["kind"], "text");
    let text = json["text"].as_str().unwrap();
    assert!(text.contains("Rekap anggaran"), "{text}");
    assert!(text.contains("baris kedua"), "{text}");
}

#[tokio::test]
async fn preview_rejects_other_types_and_missing_files() {
    let t = test_server();
    assert_eq!(t.put("photo.png", "not-an-image").await.status, 200);
    assert_eq!(preview(&t, "photo.png").await.status, 415);
    assert_eq!(preview(&t, "ghost.xlsx").await.status, 404);
}
