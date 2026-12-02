package main

import (
	"archive/zip"
	"bytes"
	"encoding/xml"
	"errors"
	"io"
	"net/http"
	"path/filepath"
	"strconv"
	"strings"
	"unicode"
)

// Preview limits keep one huge workbook from turning into a multi-megabyte JSON body.
const (
	previewMaxRows = 400
	previewMaxCols = 40
	previewMaxText = 200 * 1024
)

type previewTable struct {
	Name string     `json:"name"`
	Rows [][]string `json:"rows"`
	More bool       `json:"more,omitempty"`
}

// previewFile renders an Office document as JSON the web client can draw. Binary formats from older
// Office versions have no readable structure here, so they are reported as unsupported instead of
// producing a broken preview.
func previewFile(path string) (any, error) {
	ext := strings.ToLower(strings.TrimPrefix(filepath.Ext(path), "."))
	switch ext {
	case "docx", "pptx", "odt", "odp":
		z, err := zip.OpenReader(path)
		if err != nil {
			return nil, err
		}
		defer z.Close()
		part := "word/document.xml"
		if ext == "pptx" {
			part = "ppt/presentation.xml"
		} else if ext == "odt" || ext == "odp" {
			part = "content.xml"
		}
		data, err := zipPart(z, part)
		if err != nil {
			return nil, err
		}
		text := extractText(data)
		if len(text) > previewMaxText {
			text = text[:previewMaxText] + "\n…"
		}
		return map[string]any{"kind": "text", "text": text}, nil
	case "xlsx", "ods":
		z, err := zip.OpenReader(path)
		if err != nil {
			return nil, err
		}
		defer z.Close()
		var tables []previewTable
		if ext == "xlsx" {
			tables, err = xlsxTables(z)
		} else {
			tables, err = odsTables(z)
		}
		if err != nil {
			return nil, err
		}
		return map[string]any{"kind": "sheet", "sheets": tables}, nil
	}
	return nil, errPreviewUnsupported
}

var errPreviewUnsupported = errors.New("preview unsupported")

// previewEndpoint reads an Office document and answers with the text or the cell grid the web
// client can render. The bytes stay on the server, so the browser never needs a converter.
func (s *server) previewEndpoint(w http.ResponseWriter, r *http.Request) {
	if r.Method != http.MethodGet {
		errorJSON(w, http.StatusMethodNotAllowed, "method_not_allowed", "GET required")
		return
	}
	path, err := cleanPath(strings.TrimPrefix(r.URL.Path, "/api/v1/preview/"))
	if err != nil || path == "" {
		errorJSON(w, http.StatusBadRequest, "invalid_path", "invalid path")
		return
	}
	path = s.canonical(path)
	s.mu.Lock()
	state, ok := s.meta.Files[path]
	s.mu.Unlock()
	if !ok || state.Deleted {
		errorJSON(w, http.StatusNotFound, "not_found", "file not found")
		return
	}
	physical, err := s.safePath(path, true)
	if err != nil {
		errorJSON(w, http.StatusBadRequest, "invalid_path", "invalid path")
		return
	}
	out, err := previewFile(physical)
	if errors.Is(err, errPreviewUnsupported) {
		errorJSON(w, http.StatusUnsupportedMediaType, "unsupported_file", "Preview is not available for this file type.")
		return
	}
	if err != nil {
		errorJSON(w, http.StatusUnprocessableEntity, "preview_failed", "This file could not be read for preview.")
		return
	}
	writeJSON(w, http.StatusOK, out)
}

func zipPart(z *zip.ReadCloser, name string) ([]byte, error) {
	for _, f := range z.File {
		if f.Name == name {
			rc, err := f.Open()
			if err != nil {
				return nil, err
			}
			defer rc.Close()
			return io.ReadAll(io.LimitReader(rc, 16<<20))
		}
	}
	return nil, errors.New("missing part " + name)
}

// extractText pulls the run text out of an OOXML/ODF document. The same element names carry the
// content in Word, PowerPoint, and both OpenDocument text formats, so one walker covers them.
func extractText(data []byte) string {
	var out strings.Builder
	d := xml.NewDecoder(bytes.NewReader(data))
	d.Strict = false
	inText := false
	for {
		tok, err := d.Token()
		if err != nil {
			break
		}
		switch t := tok.(type) {
		case xml.StartElement:
			switch t.Name.Local {
			case "p":
				if out.Len() > 0 {
					out.WriteString("\n")
				}
			case "t", "span":
				inText = true
			case "tab":
				out.WriteString("\t")
			case "s":
				out.WriteString(" ")
			case "br", "line-break":
				out.WriteString("\n")
			}
		case xml.CharData:
			if inText {
				out.Write(t)
			}
		case xml.EndElement:
			if t.Name.Local == "t" || t.Name.Local == "span" {
				inText = false
			}
		}
		if out.Len() > previewMaxText*2 {
			break
		}
	}
	return strings.TrimRightFunc(out.String(), unicode.IsSpace)
}

type xlsxWorkbook struct {
	Sheets []struct {
		Name string `xml:"name,attr"`
		RID  string `xml:"id,attr"`
	} `xml:"sheets>sheet"`
}

type xlsxRels struct {
	Items []struct {
		ID     string `xml:"Id,attr"`
		Target string `xml:"Target,attr"`
	} `xml:"Relationship"`
}

type xlsxSharedStrings struct {
	Items []struct {
		Text string `xml:"t"`
		Runs []struct {
			Text string `xml:"t"`
		} `xml:"r"`
	} `xml:"si"`
}

type xlsxWorksheet struct {
	Rows []struct {
		Cells []struct {
			Ref   string `xml:"r,attr"`
			Type  string `xml:"t,attr"`
			Value string `xml:"v"`
			Inlin struct {
				Text string `xml:"t"`
			} `xml:"is"`
		} `xml:"c"`
	} `xml:"sheetData>row"`
}

func xlsxTables(z *zip.ReadCloser) ([]previewTable, error) {
	book, err := zipPart(z, "xl/workbook.xml")
	if err != nil {
		return nil, err
	}
	var wb xlsxWorkbook
	if err := xml.Unmarshal(book, &wb); err != nil {
		return nil, err
	}
	shared := map[int]string{}
	if raw, err := zipPart(z, "xl/sharedStrings.xml"); err == nil {
		var ss xlsxSharedStrings
		if xml.Unmarshal(raw, &ss) == nil {
			for i, item := range ss.Items {
				if item.Text != "" {
					shared[i] = item.Text
					continue
				}
				var joined strings.Builder
				for _, run := range item.Runs {
					joined.WriteString(run.Text)
				}
				shared[i] = joined.String()
			}
		}
	}
	targets := map[string]string{}
	if raw, err := zipPart(z, "xl/_rels/workbook.xml.rels"); err == nil {
		var rels xlsxRels
		if xml.Unmarshal(raw, &rels) == nil {
			for _, item := range rels.Items {
				target := strings.TrimPrefix(item.Target, "/")
				if !strings.HasPrefix(target, "xl/") {
					target = "xl/" + target
				}
				targets[item.ID] = target
			}
		}
	}
	var tables []previewTable
	for _, sheet := range wb.Sheets {
		data, err := zipPart(z, targets[sheet.RID])
		if err != nil {
			continue
		}
		var ws xlsxWorksheet
		if xml.Unmarshal(data, &ws) != nil {
			continue
		}
		table := previewTable{Name: sheet.Name}
		for _, row := range ws.Rows {
			if len(table.Rows) >= previewMaxRows {
				table.More = true
				break
			}
			cells := make([]string, 0, len(row.Cells))
			for _, cell := range row.Cells {
				if len(cells) >= previewMaxCols {
					table.More = true
					break
				}
				col := columnIndex(cell.Ref)
				for len(cells) < col && len(cells) < previewMaxCols {
					cells = append(cells, "")
				}
				switch cell.Type {
				case "s":
					index, _ := strconv.Atoi(cell.Value)
					cells = append(cells, shared[index])
				case "inlineStr":
					cells = append(cells, cell.Inlin.Text)
				default:
					cells = append(cells, cell.Value)
				}
			}
			table.Rows = append(table.Rows, cells)
		}
		tables = append(tables, table)
	}
	return tables, nil
}

// columnIndex turns a cell reference such as "AB12" into a zero-based column number.
func columnIndex(ref string) int {
	n := 0
	for _, r := range ref {
		if r < 'A' || r > 'Z' {
			break
		}
		n = n*26 + int(r-'A'+1)
	}
	if n == 0 {
		return 0
	}
	return n - 1
}

type odsContent struct {
	Tables []struct {
		Name string `xml:"name,attr"`
		Rows []struct {
			Cells []struct {
				Repeated int    `xml:"number-columns-repeated,attr"`
				Text     string `xml:"p"`
				Value    string `xml:"value,attr"`
			} `xml:"table-row>table-cell"`
		} `xml:"table"`
	} `xml:"body>spreadsheet"`
}

func odsTables(z *zip.ReadCloser) ([]previewTable, error) {
	raw, err := zipPart(z, "content.xml")
	if err != nil {
		return nil, err
	}
	var doc odsContent
	d := xml.NewDecoder(bytes.NewReader(raw))
	if err := d.Decode(&doc); err != nil {
		return nil, err
	}
	var tables []previewTable
	for _, sheet := range doc.Tables {
		table := previewTable{Name: sheet.Name}
		for _, row := range sheet.Rows {
			if len(table.Rows) >= previewMaxRows {
				table.More = true
				break
			}
			cells := make([]string, 0, len(row.Cells))
			for _, cell := range row.Cells {
				value := cell.Text
				if value == "" {
					value = cell.Value
				}
				repeat := cell.Repeated
				if repeat < 1 {
					repeat = 1
				}
				for i := 0; i < repeat && len(cells) < previewMaxCols; i++ {
					cells = append(cells, value)
				}
			}
			table.Rows = append(table.Rows, cells)
		}
		tables = append(tables, table)
	}
	return tables, nil
}
