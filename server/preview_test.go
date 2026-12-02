package main

import (
	"archive/zip"
	"bytes"
	"encoding/json"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
)

func zipBytes(t *testing.T, parts map[string]string) []byte {
	t.Helper()
	var buf bytes.Buffer
	zw := zip.NewWriter(&buf)
	for name, body := range parts {
		w, err := zw.Create(name)
		if err != nil {
			t.Fatal(err)
		}
		if _, err := w.Write([]byte(body)); err != nil {
			t.Fatal(err)
		}
	}
	if err := zw.Close(); err != nil {
		t.Fatal(err)
	}
	return buf.Bytes()
}

func previewCall(s *server, path string) *httptest.ResponseRecorder {
	w := httptest.NewRecorder()
	s.previewEndpoint(w, httptest.NewRequest("GET", "/api/v1/preview/"+path, nil))
	return w
}

func TestPreviewWorkbookCells(t *testing.T) {
	s, _, _ := testServer(t)
	body := zipBytes(t, map[string]string{
		"xl/workbook.xml": `<workbook><sheets><sheet name="Rekap" sheetId="1" r:id="rId1"/></sheets></workbook>`,
		"xl/_rels/workbook.xml.rels": `<Relationships><Relationship Id="rId1" Target="worksheets/sheet1.xml"/></Relationships>`,
		"xl/sharedStrings.xml": `<sst><si><t>Bottle</t></si><si><r><t>Total</t></r><r><t> Rp</t></r></si></sst>`,
		"xl/worksheets/sheet1.xml": `<worksheet><sheetData>` +
			`<row r="1"><c r="A1" t="s"><v>0</v></c><c r="C1" t="s"><v>1</v></c></row>` +
			`<row r="2"><c r="A2"><v>2</v></c><c r="B2" t="inlineStr"><is><t>note</t></is></c></row>` +
			`</sheetData></worksheet>`,
	})
	if w := request(s, "PUT", "/api/v1/files/rab.xlsx", bytes.NewReader(body), map[string]string{"If-None-Match": "*"}); w.Code != 200 {
		t.Fatalf("upload status %d: %s", w.Code, w.Body.String())
	}
	w := previewCall(s, "rab.xlsx")
	if w.Code != 200 {
		t.Fatalf("preview status %d: %s", w.Code, w.Body.String())
	}
	var out struct {
		Kind   string         `json:"kind"`
		Sheets []previewTable `json:"sheets"`
	}
	if err := json.Unmarshal(w.Body.Bytes(), &out); err != nil {
		t.Fatal(err)
	}
	if out.Kind != "sheet" || len(out.Sheets) != 1 || out.Sheets[0].Name != "Rekap" {
		t.Fatalf("unexpected preview: %s", w.Body.String())
	}
	rows := out.Sheets[0].Rows
	if len(rows) != 2 {
		t.Fatalf("want 2 rows, got %+v", rows)
	}
	if rows[0][0] != "Bottle" || rows[0][2] != "Total Rp" {
		t.Fatalf("shared strings misplaced: %+v", rows[0])
	}
	if rows[1][0] != "2" || rows[1][1] != "note" {
		t.Fatalf("second row wrong: %+v", rows[1])
	}
}

func TestPreviewDocumentText(t *testing.T) {
	s, _, _ := testServer(t)
	body := zipBytes(t, map[string]string{
		"word/document.xml": `<document><body>` +
			`<w:p><w:r><w:t>Rekap anggaran</w:t></w:r></w:p>` +
			`<w:p><w:r><w:t>baris kedua</w:t></w:r></w:p>` +
			`</body></document>`,
	})
	if w := request(s, "PUT", "/api/v1/files/catatan.docx", bytes.NewReader(body), map[string]string{"If-None-Match": "*"}); w.Code != 200 {
		t.Fatalf("upload status %d: %s", w.Code, w.Body.String())
	}
	w := previewCall(s, "catatan.docx")
	if w.Code != 200 {
		t.Fatalf("preview status %d: %s", w.Code, w.Body.String())
	}
	var out struct {
		Kind string `json:"kind"`
		Text string `json:"text"`
	}
	if err := json.Unmarshal(w.Body.Bytes(), &out); err != nil {
		t.Fatal(err)
	}
	if out.Kind != "text" || !strings.Contains(out.Text, "Rekap anggaran") || !strings.Contains(out.Text, "baris kedua") {
		t.Fatalf("unexpected text preview: %s", w.Body.String())
	}
}

func TestPreviewRejectsOtherTypesAndMissingFiles(t *testing.T) {
	s, _, _ := testServer(t)
	if w := request(s, "PUT", "/api/v1/files/photo.png", strings.NewReader("not-an-image"), map[string]string{"If-None-Match": "*"}); w.Code != 200 {
		t.Fatalf("upload status %d: %s", w.Code, w.Body.String())
	}
	if w := previewCall(s, "photo.png"); w.Code != http.StatusUnsupportedMediaType {
		t.Fatalf("unsupported type status %d", w.Code)
	}
	if w := previewCall(s, "ghost.xlsx"); w.Code != http.StatusNotFound {
		t.Fatalf("missing file status %d", w.Code)
	}
}
