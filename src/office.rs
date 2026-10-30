//! OOXML layer — Word (.docx) and Excel (.xlsx) packages.
//!
//! Office Open XML files are zips of XML parts. This module reads packages
//! through the `zip` crate, does targeted string-level surgery on the XML
//! parts it understands, and re-zips the rest untouched. Every operation
//! goes through `Engine`'s sandboxed I/O, same as the PDF layer.
//!
//! Supported ops:
//! - common: `info`, `scrub`, `set-metadata`, `extract-text`,
//!   `extract-images`, `toc`, `compress`, `repair`, `convert` (to
//!   txt/html/csv/pdf), `docx-merge`
//! - xlsx: `sheets keep|drop|order` (sheet surgery)
//!
//! Ops that have no office equivalent (rotate, watermark, page numbers,
//! split-by-pages, encrypt) are reported PDF-only.

use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::path::Path;

use lopdf::dictionary;
use lopdf::{Document, Object, Stream};
use serde::Serialize;
use zip::write::{SimpleFileOptions, ZipWriter};
use zip::{CompressionMethod, ZipArchive};

use crate::engine::{
    display_path, escape_pdf_string, xml_escape, zip_store, ConvertReport, Engine,
    ExtractImagesReport, ExtractTextReport, RepairReport, ScrubReport, TocEntry, TocReport,
};
use crate::error::{AppError, AppResult};

/// File family, detected from magic bytes + package layout.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Format {
    Pdf,
    Docx,
    Xlsx,
}

impl Format {
    pub fn as_str(&self) -> &'static str {
        match self {
            Format::Pdf => "pdf",
            Format::Docx => "docx",
            Format::Xlsx => "xlsx",
        }
    }
}

/// Office package family.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum OfficeKind {
    Docx,
    Xlsx,
}

impl OfficeKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            OfficeKind::Docx => "docx",
            OfficeKind::Xlsx => "xlsx",
        }
    }
}

/// An opened office package: family + every zip part (name -> bytes).
pub struct OfficeDoc {
    pub kind: OfficeKind,
    pub parts: BTreeMap<String, Vec<u8>>,
}

impl OfficeDoc {
    pub fn load(bytes: &[u8]) -> AppResult<Self> {
        let reader = std::io::Cursor::new(bytes);
        let mut archive = ZipArchive::new(reader)
            .map_err(|e| AppError::Operation(format!("not a readable office package: {e}")))?;
        let mut parts = BTreeMap::new();
        for i in 0..archive.len() {
            let mut entry =
                archive.by_index(i).map_err(|e| AppError::Operation(format!("zip entry {i}: {e}")))?;
            let name = entry.name().to_string();
            let mut data = Vec::new();
            entry
                .read_to_end(&mut data)
                .map_err(|e| AppError::Operation(format!("zip read {name}: {e}")))?;
            parts.insert(name, data);
        }
        let kind = detect_office_kind(&parts)?;
        Ok(Self { kind, parts })
    }

    pub fn part(&self, name: &str) -> Option<&[u8]> {
        self.parts.get(name).map(|b| b.as_slice())
    }

    pub fn part_text(&self, name: &str) -> Option<&str> {
        self.part(name).and_then(|b| std::str::from_utf8(b).ok())
    }

    pub fn has(&self, name: &str) -> bool {
        self.parts.contains_key(name)
    }
}

fn detect_office_kind(parts: &BTreeMap<String, Vec<u8>>) -> AppResult<OfficeKind> {
    let ct = parts
        .get("[Content_Types].xml")
        .map(|b| b.as_slice())
        .ok_or_else(|| AppError::Operation("not an office package: [Content_Types].xml missing".into()))?;
    let s = String::from_utf8_lossy(ct);
    if s.contains("wordprocessingml") || s.contains("word/document.xml") {
        Ok(OfficeKind::Docx)
    } else if s.contains("spreadsheetml") || s.contains("xl/workbook.xml") {
        Ok(OfficeKind::Xlsx)
    } else {
        Err(AppError::Operation(
            "zip file with no word/ or xl/ parts — not a recognized office package".into(),
        ))
    }
}

// ── string-level XML helpers ──────────────────────────────────────────────

/// Decode the handful of XML entities that actually occur in OOXML text.
fn xml_unescape(s: &str) -> String {
    s.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\u{22}")
        .replace("&apos;", "\u{27}")
        .replace("&amp;", "&")
}

/// Inner content of every element whose opening tag starts with `open`
/// (e.g. `open = "w:p"` matches `<w:p>` and `<w:p w:rsidR="…">`, but not
/// `<w:pPr>`). Self-closing elements contribute an empty string, in order.
fn element_bodies(xml: &str, open: &str) -> Vec<String> {
    let needle = format!("<{open}");
    let close = format!("</{open}>");
    let mut out = Vec::new();
    let mut from = 0usize;
    while let Some(rel) = xml[from..].find(&needle) {
        let start = from + rel + needle.len();
        if start >= xml.len() {
            break;
        }
        match xml[start..].chars().next() {
            Some(c) if c == '>' || c.is_whitespace() => {}
            _ => {
                from = start + 1;
                continue;
            }
        }
        // Find the end of the opening tag.
        let open_end_rel = match xml[start..].find('>') {
            Some(rel) => rel,
            None => break,
        };
        let open_end = start + open_end_rel + 1;
        if xml[start..open_end].ends_with("/>") {
            out.push(String::new());
            from = open_end;
            continue;
        }
        let close_rel = match xml[open_end..].find(&close) {
            Some(rel) => rel,
            None => break,
        };
        let end = open_end + close_rel;
        out.push(xml[open_end..end].to_string());
        from = end + close.len();
    }
    out
}

/// Full opening tags (in order) for elements whose opening tag starts with
/// `open` (e.g. `"w:p"` matches `<w:p>` and `<w:p w:rsidR="…">`, not `<w:pPr>`).
fn element_open_tags(xml: &str, open: &str) -> Vec<String> {
    element_open_tags_at(xml, open)
        .into_iter()
        .map(|(_, t)| t)
        .collect()
}

/// Attribute pairs from an opening tag: `<sheet name="S" r:id="rId1"/>`
/// -> [("name", "S"), ("r:id", "rId1")].
fn tag_attrs(tag: &str) -> Vec<(String, String)> {
    let inner = tag
        .trim_start_matches('<')
        .trim_end_matches(['/', '>'])
        .trim();
    let mut rest = inner;
    // Skip the element name (up to the first whitespace) so the first
    // attribute is parsed as its own name, not as `<name> <attr>`.
    if let Some(ws) = rest.find(|c: char| c.is_whitespace()) {
        rest = &rest[ws + 1..];
    }
    let mut out = Vec::new();
    while let Some(eq) = rest.find('=') {
        let name = rest[..eq].trim().to_string();
        rest = &rest[eq + 1..];
        if !rest.starts_with('"') {
            break;
        }
        // `rest` starts with `"`; find the CLOSING quote (search from 1).
        let Some(close) = rest[1..].find('"') else {
            break;
        };
        out.push((name, xml_unescape(&rest[1..close + 1])));
        rest = &rest[close + 2..];
    }
    out
}

fn attr(attrs: &[(String, String)], name: &str) -> Option<String> {
    attrs.iter().find(|(n, _)| n == name).map(|(_, v)| v.clone())
}

fn find_any(hay: &str, needles: &[&str]) -> Option<usize> {
    needles
        .iter()
        .filter_map(|n| hay.find(n))
        .min()
}

// ── core properties (docProps/core.xml) ───────────────────────────────────

const CORE_XML_TEMPLATE: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<cp:coreProperties xmlns:cp="http://schemas.openxmlformats.org/package/2006/metadata/core-properties" xmlns:dc="http://purl.org/dc/elements/1.1/" xmlns:dcterms="http://purl.org/dc/terms/" xmlns:dcmitype="http://purl.org/dc/dcmitype/" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance" xmlns:cs="http://schemas.openxmlformats.org/officeDocument/2006/custom-properties">"#;

const CORE_PROPS: &[(&str, &str)] = &[
    ("Title", "dc:title"),
    ("Author", "dc:creator"),
    ("Subject", "dc:subject"),
    ("Description", "dc:description"),
    ("Keywords", "cp:keywords"),
    ("LastModifiedBy", "cp:lastModifiedBy"),
];

fn core_field(xml: &str, tag: &str) -> Option<String> {
    element_bodies(xml, tag)
        .into_iter()
        .find_map(|body| {
            let body = body.trim();
            (!body.is_empty()).then(|| xml_unescape(body)).filter(|s| !s.is_empty())
        })
}

/// Build a minimal valid core.xml with the requested fields filled in.
/// Timestamps are kept from `existing` when present, else stamped now (UTC).
fn build_core_xml(existing: Option<&str>, pairs: &[(String, String)]) -> String {
    let existing_xml = existing.unwrap_or("");
    let mut fields: BTreeMap<String, String> = BTreeMap::new();
    for (key, _tag) in CORE_PROPS {
        let explicit = pairs.iter().find(|(k, _)| k.eq_ignore_ascii_case(key));
        let stored = core_field(existing_xml, tag_of(key));
        match (explicit, stored) {
            (Some((_, v)), _) => {
                fields.insert(key.to_string(), v.clone());
            }
            (None, Some(stored)) => {
                fields.insert(key.to_string(), stored);
            }
            _ => {}
        }
    }
    let mut inner = String::new();
    for (key, tag) in CORE_PROPS {
        if let Some(v) = fields.get(*key) {
            inner.push_str(&format!("<{tag}>{}</{tag}>", xml_escape(v)));
        }
    }
    let modified = core_field(existing_xml, "dcterms:modified").unwrap_or_else(|| {
        let secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let days = secs / 86400;
        let rem = secs % 86400;
        let (y, m, dd) = civil_from_days(days as i64);
        format!("{y:04}-{m:02}-{dd:02}T{h:02}:{min:02}:00Z", h = rem / 3600, min = (rem % 3600) / 60)
    });
    let created = core_field(existing_xml, "dcterms:created").unwrap_or_else(|| modified.clone());
    format!(
        r#"{CORE_XML_TEMPLATE}<dc:title>{}</dc:title><dc:creator>{}</dc:creator><dcterms:created xsi:type="dcterms:W3CDTF">{created}</dcterms:created><dcterms:modified xsi:type="dcterms:W3CDTF">{modified}</dcterms:modified>{inner}</cp:coreProperties>"#,
        fields.get("Title").map(|s| s.as_str()).unwrap_or(""),
        fields.get("Author").map(|s| s.as_str()).unwrap_or("")
    )
}

fn tag_of(key: &str) -> &'static str {
    CORE_PROPS
        .iter()
        .find(|(n, _)| n.eq_ignore_ascii_case(key))
        .map(|(_, t)| *t)
        .unwrap_or("dc:title")
}

/// Civil calendar date (year, month, day) from days since 1970-01-01
/// (the classic civil-from-days algorithm; good enough for timestamps).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719468;
    let era = (if z >= 0 { z } else { z - 146096 }) / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = (if mp < 10 { mp + 3 } else { mp - 9 }) as u32;
    let y = yoe + era * 400 + if m <= 2 { 1 } else { 0 };
    (y, m, d)
}

/// An empty but valid core.xml — used by scrub.
fn scrubbed_core_xml() -> String {
    format!(
        r#"{CORE_XML_TEMPLATE}<dc:title/><dc:creator/><dcterms:created xsi:type="dcterms:W3CDTF">1970-01-01T00:00:00Z</dcterms:created><dcterms:modified xsi:type="dcterms:W3CDTF">1970-01-01T00:00:00Z</dcterms:modified></cp:coreProperties>"#
    )
}

fn drop_part(doc: &mut OfficeDoc, part: &str) -> bool {
    if doc.parts.remove(part).is_none() {
        return false;
    }
    // [Content_Types].xml: drop the Override for this part.
    if let Some(ct) = doc.part_text("[Content_Types].xml") {
        let target = format!("/{part}");
        let rebuilt = filter_tags(ct, "Override", |a| {
            attr(&a, "PartName")
                .map(|p| p.trim_end_matches('/') != target)
                .unwrap_or(true)
        });
        doc.parts.insert("[Content_Types].xml".into(), rebuilt.into_bytes());
    }
    // .rels: drop any relationship whose Target is this part.
    let leaf = part.trim_start_matches('/').rsplit('/').next().unwrap_or(part);
    let rels_key = format!("_rels/{leaf}.rels");
    if let Some(rels) = doc.part_text(&rels_key) {
        let kept = filter_tags(rels, "Relationship", |a| {
            attr(&a, "Target")
                .map(|t| t.trim_start_matches('/') != part.trim_start_matches('/'))
                .unwrap_or(true)
        });
        doc.parts.insert(rels_key.clone(), kept.into_bytes());
    }
    true
}

/// Reassemble `xml` keeping only the opening tags of elements starting with
/// `open` (matched against `attrs`) — everything between tags is preserved.
fn filter_tags(xml: &str, open: &str, keep: impl Fn(&[(String, String)]) -> bool) -> String {
    let mut out = String::new();
    let mut rest = xml;
    loop {
        let Some(pos) = rest.find(&format!("<{open}")) else {
            out.push_str(rest);
            break;
        };
        let after = pos + open.len() + 1;
        match rest[after..].chars().next() {
            Some(c) if c == '>' || c.is_whitespace() => {}
            _ => {
                // e.g. `<w:pPr` when scanning `<w:p` — not our tag.
                out.push_str(&rest[..pos + 1 + open.len() + 1]);
                rest = &rest[after + 1..];
                continue;
            }
        }
        let tag_end_rel = match rest[after..].find('>') {
            Some(r) => r + 1,
            None => break,
        };
        let tag = rest[pos..after + tag_end_rel].to_string();
        if keep(&tag_attrs(&tag)) {
            out.push_str(&rest[..after + tag_end_rel]);
        }
        rest = &rest[after + tag_end_rel..];
    }
    out
}

// ── docx helpers ───────────────────────────────────────────────────────────

/// One paragraph's text: w:t runs, w:tab -> '\t', w:br/w:cr -> '\n'.
fn docx_para_text(body: &str) -> String {
    let mut s = String::new();
    let mut rest = body;
    while let Some(idx) = find_any(
        rest,
        &["<w:t>", "<w:t ", "<w:tab/>", "<w:br/", "<w:cr/"],
    ) {
        let tok = &rest[idx..];
        if tok.starts_with("<w:tab/>") {
            s.push('\t');
        } else if tok.starts_with("<w:br") || tok.starts_with("<w:cr") {
            s.push('\n');
        } else {
            // <w:t> or <w:t xml:space="preserve">
            let open_end = tok.find('>').map(|i| idx + i + 1).unwrap_or(idx);
            let rest2 = &rest[open_end..];
            let Some(close_rel) = rest2.find("</w:t>") else {
                break;
            };
            s.push_str(&xml_unescape(&rest2[..close_rel]));
            rest = &rest[open_end + close_rel + 6..];
            continue;
        }
        rest = &rest[idx + 1..];
    }
    s
}

/// Full document text: paragraph bodies joined with newlines.
fn docx_text(document_xml: &str) -> String {
    element_bodies(document_xml, "w:p")
        .iter()
        .map(|body| docx_para_text(body))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Heading paragraphs (pStyle HeadingN or outlineLvl), in document order.
fn docx_headings(document_xml: &str) -> Vec<String> {
    let mut out = Vec::new();
    for body in element_bodies(document_xml, "w:p") {
        let is_heading = element_open_tags(&body, "w:pStyle")
            .iter()
            .filter_map(|tag| attr(&tag_attrs(tag), "w:val"))
            .any(|v| v.starts_with("Heading"))
            || element_bodies(&body, "w:outlineLvl").iter().any(|_| true);
        if is_heading {
            let t = docx_para_text(&body);
            if !t.trim().is_empty() {
                out.push(t);
            }
        }
    }
    out
}

/// Content between <w:body> and </w:body> (the section that merge appends).
fn docx_body_inner(document_xml: &str) -> AppResult<String> {
    let start = document_xml
        .find("<w:body>")
        .ok_or_else(|| AppError::Operation("word/document.xml has no <w:body>".into()))?;
    let end = document_xml
        .rfind("</w:body>")
        .ok_or_else(|| AppError::Operation("word/document.xml has no </w:body>".into()))?;
    Ok(document_xml[start + "<w:body>".len()..end].to_string())
}

// ── xlsx helpers ───────────────────────────────────────────────────────────

struct SheetRef {
    name: String,
    rid: String,
    tag: String,
}

fn xlsx_sheet_refs(doc: &OfficeDoc) -> Vec<SheetRef> {
    let Some(wb) = doc.part_text("xl/workbook.xml") else {
        return Vec::new();
    };
    element_open_tags(wb, "sheet")
        .into_iter()
        .map(|tag| {
            let a = tag_attrs(&tag);
            SheetRef {
                name: attr(&a, "name").unwrap_or_default(),
                rid: attr(&a, "r:id").unwrap_or_default(),
                tag,
            }
        })
        .collect()
}

/// Map a relationship Id to its part name (e.g. "xl/worksheets/sheet1.xml").
fn xlsx_rel_targets(doc: &OfficeDoc) -> BTreeMap<String, String> {
    let Some(rels) = doc.part_text("xl/_rels/workbook.xml.rels") else {
        return BTreeMap::new();
    };
    element_open_tags(rels, "Relationship")
        .into_iter()
        .map(|tag| {
            let a = tag_attrs(&tag);
            let id = attr(&a, "Id").unwrap_or_default();
            let target = attr(&a, "Target").unwrap_or_default();
            let part = if let Some(t) = target.strip_prefix('/') {
                t.to_string()
            } else if target.starts_with("xl/") {
                target
            } else {
                format!("xl/{target}")
            };
            (id, part)
        })
        .collect()
}

fn shared_strings(doc: &OfficeDoc) -> Vec<String> {
    let Some(ss) = doc.part_text("xl/sharedStrings.xml") else {
        return Vec::new();
    };
    element_bodies(ss, "si")
        .iter()
        .map(|body| {
            element_bodies(body, "t")
                .iter()
                .map(|t| xml_unescape(t.trim()))
                .collect::<Vec<_>>()
                .join("")
        })
        .collect()
}

/// Column letters -> 0-based index (A=0, B=1, …, Z=25, AA=26, …).
fn col_index(letters: &str) -> usize {
    letters
        .bytes()
        .map(|b| (b - b'A') as usize)
        .fold(0, |acc, b| acc * 26 + b + 1)
        - 1
}

/// Opening tags with their exact byte positions: `vec![(pos_of_lt, full_tag)]`.
/// Positions come straight from a single cursor scan, so they are always
/// correct (no re-derivation).
fn element_open_tags_at(xml: &str, open: &str) -> Vec<(usize, String)> {
    let needle = format!("<{open}");
    let mut out = Vec::new();
    let mut from = 0usize;
    while let Some(rel) = xml[from..].find(&needle) {
        let start = from + rel;
        let after = start + needle.len();
        if after >= xml.len() {
            break;
        }
        match xml[after..].chars().next() {
            Some(c) if c == '>' || c.is_whitespace() => {}
            _ => {
                from = after + 1;
                continue;
            }
        }
        let Some(end_rel) = xml[after..].find('>') else {
            break;
        };
        let end = after + end_rel + 1;
        out.push((start, xml[start..end].to_string()));
        from = end;
    }
    out
}

/// A worksheet's cells as CSV lines (rows, in row-number order).
fn xlsx_sheet_csv(doc: &OfficeDoc, part: &str, shared: &[String]) -> String {
    let Some(xml) = doc.part_text(part) else {
        return String::new();
    };
    let rows = element_open_tags_at(xml, "row");
    let mut out: Vec<(u32, String)> = Vec::new();
    let mut auto = 0u32;
    for (i, (pos, tag)) in rows.iter().enumerate() {
        auto += 1;
        let a = tag_attrs(tag);
        let row_num = attr(&a, "r").and_then(|v| v.parse::<u32>().ok()).unwrap_or(auto);
        let body_start = pos + tag.len();
        let body_end = rows.get(i + 1).map(|(n, _)| *n).unwrap_or(xml.len());
        let body = &xml[body_start..body_end.min(xml.len())];
        // Cells inside this row's span.
        let cells = element_open_tags_at(body, "c");
        let mut row_cells: Vec<(usize, String)> = Vec::new();
        for (j, (cpos, ctag)) in cells.iter().enumerate() {
            let ca = tag_attrs(ctag);
            let col = attr(&ca, "r")
                .map(|r| {
                    col_index(
                        &r.chars()
                            .take_while(|c| c.is_ascii_uppercase())
                            .collect::<String>(),
                    )
                })
                .unwrap_or(row_cells.len());
            let span_end = cells.get(j + 1).map(|(n, _)| *n).unwrap_or(body.len());
            let cspan = &body[cpos + ctag.len()..span_end];
            let typ = attr(&ca, "t").unwrap_or_default();
            let v_raw = element_bodies(cspan, "v")
                .into_iter()
                .next()
                .unwrap_or_default();
            let val = match typ.as_str() {
                "s" => shared
                    .get(v_raw.trim().parse::<usize>().ok().unwrap_or(0))
                    .cloned()
                    .unwrap_or_default(),
                "inlineStr" => element_bodies(cspan, "t")
                    .into_iter()
                    .map(|t| xml_unescape(t.trim()))
                    .collect::<Vec<_>>()
                    .join(""),
                "str" => xml_unescape(v_raw.trim()),
                _ => xml_unescape(v_raw.trim()),
            };
            row_cells.push((col, val));
        }
        row_cells.sort_by_key(|(c, _)| *c);
        let max_col = row_cells.iter().map(|(c, _)| *c).max().unwrap_or(0) + 1;
        let mut line = String::new();
        for i in 0..max_col {
            if i > 0 {
                line.push(',');
            }
            let cell = row_cells
                .iter()
                .find(|(c, _)| *c == i)
                .map(|(_, v)| v.as_str())
                .unwrap_or("");
            line.push_str(&csv_field(cell));
        }
        out.push((row_num, line));
    }
    out.sort_by_key(|(r, _)| *r);
    out.iter().map(|(_, l)| l.as_str()).collect::<Vec<_>>().join("\n")
}

fn csv_field(s: &str) -> String {
    if s.contains(',') || s.contains('\u{22}') || s.contains('\n') {
        let inner = s.replace('\u{22}', "\u{22}\u{22}");
        format!("\u{22}{inner}\u{22}")
    } else {
        s.to_string()
    }
}

// ── text-to-PDF (office convert target=pdf) ───────────────────────────────

fn build_text_pdf(label: &str, pages: &[Vec<String>]) -> Document {
    let mut doc = Document::with_version("1.7");
    let info_id = doc.add_object(dictionary! {
        "Title" => label,
        "Creator" => "LocalPDF-TUI",
    });
    let pages_id = doc.new_object_id();
    let font_id = doc.add_object(dictionary! {
        "Type" => "Font",
        "Subtype" => "Type1",
        "BaseFont" => "Helvetica",
    });
    let resources_id = doc.add_object(dictionary! {
        "Font" => dictionary! { "F1" => font_id },
    });
    let mut kids = Vec::new();
    for lines in pages {
        let content: String = lines
            .iter()
            .map(|l| format!("({}) Tj T*", escape_pdf_string(l)))
            .collect::<Vec<_>>()
            .join(" ");
        let stream = format!("BT /F1 10 Tf 50 742 Td 12 TL {content} ET").into_bytes();
        let content_id = doc.add_object(Stream::new(dictionary! {}, stream));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "MediaBox" => vec![Object::Real(0.0), Object::Real(0.0), Object::Real(612.0), Object::Real(792.0)],
            "Contents" => content_id,
            "Resources" => resources_id,
        });
        kids.push(page_id);
    }
    doc.objects.insert(
        pages_id,
        Object::Dictionary(dictionary! {
            "Type" => "Pages",
            "Kids" => Object::Array(kids.iter().map(|id| Object::Reference(*id)).collect()),
            "Count" => Object::Integer(pages.len() as i64),
        }),
    );
    let catalog_id = doc.add_object(dictionary! {
        "Type" => "Catalog",
        "Pages" => pages_id,
    });
    doc.trailer.set("Root", catalog_id);
    doc.trailer.set("Info", info_id);
    doc
}

// ── reports ────────────────────────────────────────────────────────────────

#[derive(Debug, Serialize)]
pub struct OfficeInfoReport {
    pub status: &'static str,
    pub operation: &'static str,
    pub source_file: String,
    pub kind: &'static str,
    pub file_size_bytes: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub paragraphs: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub words: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub characters: Option<u32>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub sheets: Vec<String>,
    pub images: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
}

/// Report for office write operations. `pages` is repurposed as a domain
/// count (zip parts / sheets / paragraphs) — see `detail` for context.
#[derive(Debug, Serialize)]
pub struct OfficeOpReport {
    pub status: &'static str,
    pub operation: &'static str,
    pub kind: &'static str,
    pub source_file: String,
    pub output_file: String,
    pub parts: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

// ── Engine methods ─────────────────────────────────────────────────────────

impl Engine {
    /// Detect the format family of a readable file.
    pub fn detect_kind(&self, input: &Path) -> AppResult<Format> {
        let resolved = self.resolve(input)?;
        let bytes = fs::read(&resolved).map_err(|e| AppError::Io(resolved.display().to_string(), e))?;
        if bytes.starts_with(b"%PDF") {
            return Ok(Format::Pdf);
        }
        if !bytes.starts_with(b"PK\x03\x04") {
            return Err(AppError::Operation(
                "unrecognized file type — need .pdf, .docx, or .xlsx".into(),
            ));
        }
        let kind = OfficeDoc::load(&bytes)?.kind;
        Ok(match kind {
            OfficeKind::Docx => Format::Docx,
            OfficeKind::Xlsx => Format::Xlsx,
        })
    }

    /// Open an office package through the sandboxed resolver.
    fn open_office(&self, input: &Path) -> AppResult<(OfficeDoc, std::path::PathBuf)> {
        let resolved = self.resolve(input)?;
        let bytes = fs::read(&resolved).map_err(|e| AppError::Io(resolved.display().to_string(), e))?;
        let doc = OfficeDoc::load(&bytes)?;
        Ok((doc, resolved))
    }

    /// Re-zip a package with deflate (level 1..9).
    fn save_office(
        &self,
        doc: &OfficeDoc,
        output: &Path,
        level: u32,
    ) -> AppResult<(std::path::PathBuf, u32)> {
        let dest = self.resolve_destination(output)?;
        let file = fs::File::create(&dest).map_err(|e| AppError::Io(dest.display().to_string(), e))?;
        let mut zw = ZipWriter::new(file);
        let level = level.clamp(1, 9);
        for (name, data) in &doc.parts {
            let opts = SimpleFileOptions::default()
                .compression_method(CompressionMethod::Deflated)
                .compression_level(Some(i64::from(level)));
            zw.start_file(name, opts)
                .map_err(|e| AppError::Operation(format!("zip write {name}: {e}")))?;
            zw.write_all(data)
                .map_err(|e| AppError::Io(dest.display().to_string(), e))?;
        }
        zw.finish()
            .map_err(|e| AppError::Operation(format!("zip finish: {e}")))?;
        Ok((dest, doc.parts.len() as u32))
    }

    /// `info` for office packages: structure counts + core properties.
    pub fn office_info(&self, input: &Path) -> AppResult<OfficeInfoReport> {
        let (doc, resolved) = self.open_office(input)?;
        let file_size_bytes = fs::metadata(&resolved).map(|m| m.len()).unwrap_or(0);
        let core = doc.part_text("docProps/core.xml");
        let title = core.and_then(|c| core_field(c, "dc:title"));
        let author = core.and_then(|c| core_field(c, "dc:creator"));
        let images = doc
            .parts
            .keys()
            .filter(|k| k.contains("media/"))
            .count() as u32;
        let mut r = OfficeInfoReport {
            status: "success",
            operation: "info",
            source_file: display_path(&resolved),
            kind: doc.kind.as_str(),
            file_size_bytes,
            paragraphs: None,
            words: None,
            characters: None,
            sheets: Vec::new(),
            images,
            title,
            author,
        };
        match doc.kind {
            OfficeKind::Docx => {
                let Some(dxml) = doc.part_text("word/document.xml") else {
                    return Err(AppError::Operation("docx has no word/document.xml".into()));
                };
                let text = docx_text(dxml);
                r.paragraphs = Some(element_bodies(dxml, "w:p").len() as u32);
                r.words = Some(text.split_whitespace().count() as u32);
                r.characters = Some(text.chars().count() as u32);
            }
            OfficeKind::Xlsx => {
                let refs = xlsx_sheet_refs(&doc);
                r.sheets = refs.iter().map(|s| s.name.clone()).collect();
            }
        }
        Ok(r)
    }

    /// `scrub` — replace core properties with an empty template; drop
    /// custom properties when present.
    pub fn office_scrub(&self, input: &Path, output: &Path) -> AppResult<ScrubReport> {
        let (mut doc, resolved) = self.open_office(input)?;
        let mut removed: Vec<&'static str> = Vec::new();
        if doc.has("docProps/core.xml") {
            doc.parts
                .insert("docProps/core.xml".into(), scrubbed_core_xml().into_bytes());
            removed.push("core-properties");
        }
        if drop_part(&mut doc, "docProps/custom.xml") {
            removed.push("custom-properties");
        }
        // app.xml carries Application / Company / "last printed" / total
        // editing time — replace with an empty shell (Word/Excel rebuild it).
        if doc.has("docProps/app.xml") {
            doc.parts.insert(
                "docProps/app.xml".into(),
                br#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><Properties xmlns="http://schemas.openxmlformats.org/officeDocument/2006/extended-properties" xmlns:vt="http://schemas.openxmlformats.org/officeDocument/2006/docPropsVTypes"></Properties>"#.to_vec(),
            );
            removed.push("app-properties");
        }
        let (written, parts) = self.save_office(&doc, output, 9)?;
        Ok(ScrubReport {
            status: "success",
            operation: "scrub",
            source_file: display_path(&resolved),
            output_file: display_path(&written),
            pages: parts,
            removed,
        })
    }

    /// `set-metadata` — write Title/Author/Subject/Description/Keywords/
    /// LastModifiedBy into docProps/core.xml.
    pub fn office_set_metadata(
        &self,
        input: &Path,
        pairs: &[(String, String)],
        output: &Path,
    ) -> AppResult<OfficeOpReport> {
        let (mut doc, resolved) = self.open_office(input)?;
        let mut canonical: Vec<(String, String)> = Vec::new();
        for (k, v) in pairs {
            match CORE_PROPS.iter().find(|(n, _)| n.eq_ignore_ascii_case(k)) {
                Some((name, _)) => canonical.push((name.to_string(), v.clone())),
                None => {
                    let supported = CORE_PROPS
                        .iter()
                        .map(|(n, _)| *n)
                        .collect::<Vec<_>>()
                        .join(", ");
                    return Err(AppError::Operation(format!(
                        "unknown metadata key '{k}' — supported: {supported}"
                    )));
                }
            }
        }
        if canonical.is_empty() {
            return Err(AppError::Operation(
                "no metadata keys given (e.g. Title=Q3 Report)".into(),
            ));
        }
        let had_core = doc.has("docProps/core.xml");
        let existing = doc.part_text("docProps/core.xml");
        doc.parts.insert(
            "docProps/core.xml".into(),
            build_core_xml(existing, &canonical).into_bytes(),
        );
        if !had_core {
            ensure_core_wired(&mut doc);
        }
        let (written, _parts) = self.save_office(&doc, output, 9)?;
        Ok(office_op_report(
            "metadata",
            &doc,
            &resolved,
            &written,
            Some(format!(
                "set {} field{}",
                canonical.len(),
                if canonical.len() == 1 { "" } else { "s" }
            )),
        ))
    }

    /// `extract-text`: full document text (docx) or a CSV dump of every
    /// sheet (xlsx, `# SheetName` header lines).
    pub fn office_extract_text(
        &self,
        input: &Path,
        output: Option<&Path>,
    ) -> AppResult<ExtractTextReport> {
        let (doc, resolved) = self.open_office(input)?;
        let (text, pages) = match doc.kind {
            OfficeKind::Docx => {
                let Some(dxml) = doc.part_text("word/document.xml") else {
                    return Err(AppError::Operation("docx has no word/document.xml".into()));
                };
                (docx_text(dxml), 1)
            }
            OfficeKind::Xlsx => {
                let shared = shared_strings(&doc);
                let refs = xlsx_sheet_refs(&doc);
                let targets = xlsx_rel_targets(&doc);
                let mut out = String::new();
                for s in &refs {
                    let part = targets.get(&s.rid).cloned().unwrap_or_default();
                    out.push_str(&format!("# {}\n", s.name));
                    out.push_str(&xlsx_sheet_csv(&doc, &part, &shared));
                    out.push_str("\n\n");
                }
                (out.trim_end().to_string(), refs.len() as u32)
            }
        };
        let characters = text.chars().count() as u32;
        let output_file = if let Some(out) = output {
            let dest = self.resolve_destination(out)?;
            fs::write(&dest, text.as_bytes())
                .map_err(|e| AppError::Io(dest.display().to_string(), e))?;
            Some(display_path(&dest))
        } else {
            None
        };
        Ok(ExtractTextReport {
            status: "success",
            operation: "extract-text",
            source_file: display_path(&resolved),
            pages,
            characters,
            output_file,
            text: if output.is_some() { None } else { Some(text) },
        })
    }

    /// `extract-images`: copy every embedded media part into `out_dir`.
    pub fn office_extract_images(
        &self,
        input: &Path,
        out_dir: &Path,
    ) -> AppResult<ExtractImagesReport> {
        let (doc, resolved) = self.open_office(input)?;
        let dir = self.resolve_destination(out_dir)?;
        fs::create_dir_all(&dir)
            .map_err(|e| AppError::Io("create output dir".to_string(), e))?;
        let prefix = match doc.kind {
            OfficeKind::Docx => "word/media/",
            OfficeKind::Xlsx => "xl/media/",
        };
        let mut files: Vec<String> = Vec::new();
        let mut skipped = 0u32;
        for (name, data) in &doc.parts {
            if !name.starts_with(prefix) {
                continue;
            }
            let fname = name[prefix.len()..].to_string();
            let dest = dir.join(&fname);
            match fs::write(&dest, data) {
                Ok(()) => files.push(fname),
                Err(e) => {
                    eprintln!(
                        "warning: could not write {}: {}",
                        display_path(&dest),
                        e
                    );
                    skipped += 1;
                }
            }
        }
        Ok(ExtractImagesReport {
            status: "success",
            operation: "extract-images",
            source_file: display_path(&resolved),
            found: files.len() as u32 + skipped,
            files,
            skipped,
            output_dir: display_path(&dir),
        })
    }

    /// `toc`: heading titles (docx) or sheet names (xlsx). No page numbers
    /// — office documents don't expose them through the parts we read.
    pub fn office_toc(&self, input: &Path) -> AppResult<TocReport> {
        let (doc, resolved) = self.open_office(input)?;
        let (entries, pages) = match doc.kind {
            OfficeKind::Docx => {
                let Some(dxml) = doc.part_text("word/document.xml") else {
                    return Err(AppError::Operation("docx has no word/document.xml".into()));
                };
                let entries = docx_headings(dxml)
                    .into_iter()
                    .map(|t| TocEntry { title: t, page: None })
                    .collect();
                (entries, 0)
            }
            OfficeKind::Xlsx => {
                let refs = xlsx_sheet_refs(&doc);
                let entries = refs
                    .iter()
                    .map(|s| TocEntry { title: s.name.clone(), page: None })
                    .collect();
                (entries, refs.len() as u32)
            }
        };
        Ok(TocReport {
            status: "success",
            operation: "toc",
            source_file: display_path(&resolved),
            pages,
            entries,
        })
    }

    /// `compress`: re-zip the package with deflate. Office packages are
    /// often stored or weakly compressed, so this usually shrinks them.
    pub fn office_compress(
        &self,
        input: &Path,
        output: &Path,
        level: u32,
    ) -> AppResult<OfficeOpReport> {
        match level {
            0..=9 => {}
            _ => {
                return Err(AppError::Operation(format!(
                    "--level must be 0-9 (got {level})"
                )));
            }
        }
        let (doc, resolved) = self.open_office(input)?;
        let level = level.clamp(1, 9);
        let (written, parts) = self.save_office(&doc, output, level)?;
        Ok(office_op_report(
            "compress",
            &doc,
            &resolved,
            &written,
            Some(format!("deflate-{level}, {parts} parts")),
        ))
    }

    /// `repair`: validate the package reads, then re-zip it cleanly.
    pub fn office_repair(&self, input: &Path, output: &Path) -> AppResult<RepairReport> {
        let (doc, resolved) = self.open_office(input)?;
        match doc.kind {
            OfficeKind::Docx if !doc.has("word/document.xml") => {
                return Err(AppError::Operation("docx package missing word/document.xml".into()))
            }
            OfficeKind::Xlsx if !doc.has("xl/workbook.xml") => {
                return Err(AppError::Operation("xlsx package missing xl/workbook.xml".into()))
            }
            _ => {}
        }
        let (written, parts) = self.save_office(&doc, output, 9)?;
        Ok(RepairReport {
            status: "success",
            operation: "repair",
            source_file: display_path(&resolved),
            output_file: display_path(&written),
            pages: parts,
            recovered: true,
            recovery_kind: Some("rezipped"),
        })
    }

    /// xlsx sheet surgery: `op` is `keep` | `drop` | `order`, `spec` a
    /// 1-based comma list (`3,1,2`). `order` must name every sheet.
    pub fn xlsx_sheets_op(
        &self,
        input: &Path,
        op: &str,
        spec: &str,
        output: &Path,
    ) -> AppResult<OfficeOpReport> {
        let (mut doc, resolved) = self.open_office(input)?;
        if doc.kind != OfficeKind::Xlsx {
            return Err(AppError::Operation("sheet ops need an .xlsx file".into()));
        }
        let refs = xlsx_sheet_refs(&doc);
        let n = refs.len() as u32;
        if n == 0 {
            return Err(AppError::Operation("workbook has no sheets".into()));
        }
        let op = op.to_ascii_lowercase();
        let nums: Vec<u32> = spec
            .split(',')
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .map(|s| {
                s.parse::<u32>()
                    .map_err(|_| AppError::Operation(format!("sheet spec '{s}' is not a 1-based number")))
            })
            .collect::<AppResult<Vec<_>>>()?;
        if nums.is_empty() && op != "drop" {
            return Err(AppError::Operation("empty sheet spec".into()));
        }
        let kept: Vec<usize>;
        match op.as_str() {
            "keep" | "drop" => {
                if nums.iter().any(|v| *v == 0 || *v > n) {
                    return Err(AppError::Operation(format!(
                        "sheet index out of range (1..{n})"
                    )));
                }
                let dropped: std::collections::BTreeSet<u32> =
                    nums.iter().copied().collect();
                kept = if op == "keep" {
                    let mut v = nums;
                    v.sort_by_key(|i| *i);
                    v.dedup();
                    v.into_iter().map(|v| (v - 1) as usize).collect()
                } else {
                    (1..=n).filter(|i| !dropped.contains(i)).map(|i| (i - 1) as usize).collect()
                };
            }
            "order" => {
                if nums.len() != n as usize || nums.iter().any(|v| *v == 0 || *v > n) {
                    return Err(AppError::Operation(format!(
                        "'order' must name every sheet exactly once (1..{n})"
                    )));
                }
                let mut seen = std::collections::BTreeSet::new();
                if !nums.iter().all(|v| seen.insert(*v)) {
                    return Err(AppError::Operation("'order' lists a sheet twice".into()));
                }
                kept = nums.into_iter().map(|v| (v - 1) as usize).collect();
            }
            other => {
                return Err(AppError::Operation(format!(
                    "unknown sheet op '{other}' — use keep, drop, or order"
                )));
            }
        }
        if kept.is_empty() {
            return Err(AppError::Operation("operation would leave zero sheets".into()));
        }
        let targets = xlsx_rel_targets(&doc);
        let kept_rids: std::collections::BTreeSet<String> =
            kept.iter().map(|i| refs[*i].rid.clone()).collect();
        let drop_parts: Vec<String> = (0..n as usize)
            .filter(|i| !kept.contains(i))
            .filter_map(|i| targets.get(&refs[i].rid).cloned())
            .filter(|p| !p.is_empty())
            .collect();

        // 1. workbook.xml: replace the <sheets> block with the kept refs.
        let wb = doc.part_text("xl/workbook.xml").unwrap().to_string();
        let Some(s_start) = wb.find("<sheets>") else {
            return Err(AppError::Operation("workbook.xml has no <sheets> block".into()));
        };
        let Some(s_end) = wb.find("</sheets>") else {
            return Err(AppError::Operation("workbook.xml has no </sheets>".into()));
        };
        let inner: String = kept.iter().map(|i| refs[*i].tag.clone()).collect::<Vec<_>>().join("");
        let new_wb = format!(
            "{}<sheets>{inner}</sheets>{}",
            &wb[..s_start + "<sheets>".len()],
            &wb[s_end..]
        );
        doc.parts.insert("xl/workbook.xml".into(), new_wb.into_bytes());

        // 2. workbook rels: keep non-worksheet rels + kept sheets' rels.
        // When sheets are dropped, the calcChain rel goes too (Excel
        // rebuilds the chain on open; a stale one triggers a repair prompt).
        let rels = doc
            .part_text("xl/_rels/workbook.xml.rels")
            .unwrap_or("")
            .to_string();
        let new_rels = filter_tags(&rels, "Relationship", |a| {
            let typ = attr(&a, "Type").unwrap_or_default();
            if typ.ends_with("/calcChain") && !drop_parts.is_empty() {
                return false;
            }
            if !typ.contains("worksheet") {
                return true;
            }
            kept_rids.contains(&attr(&a, "Id").unwrap_or_default())
        });
        doc.parts
            .insert("xl/_rels/workbook.xml.rels".into(), new_rels.into_bytes());

        // 3. [Content_Types].xml: drop the Overrides for removed sheets
        // (and calcChain's, when sheets were dropped).
        if !drop_parts.is_empty() {
            let ct = doc.part_text("[Content_Types].xml").unwrap_or("").to_string();
            let mut rebuilt = ct;
            for p in &drop_parts {
                rebuilt = filter_tags(&rebuilt, "Override", |a| {
                    attr(&a, "PartName")
                        .map(|v| v.trim_end_matches('/') != format!("/{p}"))
                        .unwrap_or(true)
                });
            }
            rebuilt = filter_tags(&rebuilt, "Override", |a| {
                attr(&a, "PartName")
                    .map(|v| v.trim_end_matches('/') != "/xl/calcChain.xml")
                    .unwrap_or(true)
            });
            doc.parts.insert("[Content_Types].xml".into(), rebuilt.into_bytes());
        }

        // 4. drop the removed sheet parts themselves (+ calcChain).
        for p in &drop_parts {
            doc.parts.remove(p);
        }
        if !drop_parts.is_empty() {
            doc.parts.remove("xl/calcChain.xml");
        }

        let (written, _parts) = self.save_office(&doc, output, 9)?;
        let names: Vec<String> = kept.iter().map(|i| refs[*i].name.clone()).collect();
        Ok(office_op_report(
            "sheets",
            &doc,
            &resolved,
            &written,
            Some(format!("{op}: kept [{names:?}]")),
        ))
    }

    /// docx merge: append each subsequent document's body (with remapped
    /// relationship ids and copied media) into the first one.
    pub fn docx_merge(
        &self,
        inputs: &[std::path::PathBuf],
        output: &Path,
    ) -> AppResult<OfficeOpReport> {
        if inputs.len() < 2 {
            return Err(AppError::Operation("docx merge needs at least two files".into()));
        }
        let (mut base, first) = self.open_office(&inputs[0])?;
        if base.kind != OfficeKind::Docx {
            return Err(AppError::Operation("docx merge needs .docx files".into()));
        }
        let mut merged: Vec<std::path::PathBuf> = Vec::new();
        for next in &inputs[1..] {
            let (src, _) = self.open_office(next)?;
            if src.kind != OfficeKind::Docx {
                return Err(AppError::Operation("docx merge needs .docx files".into()));
            }
            merge_doc_into(&mut base, &src)?;
            merged.push(next.clone());
        }
        let (written, _parts) = self.save_office(&base, output, 9)?;
        let sources: Vec<String> = std::iter::once(display_path(&first))
            .chain(merged.iter().map(|p| display_path(p)))
            .collect();
        Ok(office_op_report(
            "docx-merge",
            &base,
            &first,
            &written,
            Some(format!("merged {} documents", sources.len())),
        ))
    }

    /// office → txt / html / csv / pdf (text rendering).
    pub fn office_convert(
        &self,
        input: &Path,
        target: &str,
        output: Option<&Path>,
    ) -> AppResult<ConvertReport> {
        let (doc, resolved) = self.open_office(input)?;
        let target_static: &'static str = match target {
            "txt" => "txt",
            "html" => "html",
            "csv" => "csv",
            "pdf" => "pdf",
            other => {
                return Err(AppError::Operation(format!(
                    "office convert targets are txt, html, csv, pdf (got '{other}')"
                )))
            }
        };
        if target_static == "csv" && doc.kind != OfficeKind::Xlsx {
            return Err(AppError::Operation("csv export needs an .xlsx source".into()));
        }
        let text = match doc.kind {
            OfficeKind::Docx => {
                let Some(dxml) = doc.part_text("word/document.xml") else {
                    return Err(AppError::Operation("docx has no word/document.xml".into()));
                };
                docx_text(dxml)
            }
            OfficeKind::Xlsx => {
                let shared = shared_strings(&doc);
                let refs = xlsx_sheet_refs(&doc);
                let targets = xlsx_rel_targets(&doc);
                let mut out = String::new();
                for s in &refs {
                    let part = targets.get(&s.rid).cloned().unwrap_or_default();
                    out.push_str(&format!("# {}\n", s.name));
                    out.push_str(&xlsx_sheet_csv(&doc, &part, &shared));
                    out.push_str("\n\n");
                }
                out.trim_end().to_string()
            }
        };
        let stem = resolved
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("office")
            .to_string();
        let dest = match output {
            Some(o) => self.resolve_destination(o)?,
            None => self.resolve_destination(&std::path::PathBuf::from(format!(
                "{stem}.{target_static}"
            )))?,
        };
        let pages = match target_static {
            "txt" => {
                fs::write(&dest, text.as_bytes())
                    .map_err(|e| AppError::Io(dest.display().to_string(), e))?;
                0
            }
            "csv" => {
                fs::write(&dest, text.as_bytes())
                    .map_err(|e| AppError::Io(dest.display().to_string(), e))?;
                0
            }
            "html" => {
                let html = office_html(&stem, &doc, &text);
                fs::write(&dest, html.as_bytes())
                    .map_err(|e| AppError::Io(dest.display().to_string(), e))?;
                0
            }
            "pdf" => {
                // Wrap, then flatten so pagination counts physical lines.
                let wrapped: Vec<String> = text
                    .lines()
                    .map(wrap_line)
                    .collect::<Vec<_>>()
                    .join("\n")
                    .lines()
                    .map(|l| l.to_string())
                    .collect();
                let mut pages_vec: Vec<Vec<String>> = Vec::new();
                for chunk in wrapped.chunks(48) {
                    pages_vec.push(chunk.to_vec());
                }
                if pages_vec.is_empty() {
                    pages_vec.push(Vec::new());
                }
                let mut pdf = build_text_pdf(&stem, &pages_vec);
                pdf.save(&dest).map_err(|e| AppError::Operation(e.to_string()))?;
                pages_vec.len() as u32
            }
            // `target_static` is constrained to the four targets above.
            _ => unreachable!("validated target"),
        };
        Ok(ConvertReport {
            status: "success",
            operation: "convert",
            source_file: display_path(&resolved),
            target: target_static,
            output_file: display_path(&dest),
            pages,
            characters: text.chars().count() as u32,
        })
    }

    /// Demo/test fixture: a small valid .docx (heading + 3 paragraphs).
    pub fn generate_sample_docx(&self, name: &str, title: &str) -> AppResult<std::path::PathBuf> {
        let title = xml_escape(title);
        let document = format!(
            r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body><w:p><w:pPr><w:pStyle w:val="Heading1"/></w:pPr><w:r><w:t>{title}</w:t></w:r></w:p><w:p><w:r><w:t>Sample document generated by LocalPDF-TUI. It carries a heading, three paragraphs, and one tab stop so the office layer has real structure to chew on.</w:t></w:r></w:p><w:p><w:r><w:t>Second paragraph</w:t></w:r><w:tab/><w:r><w:t>after a tab</w:t></w:r></w:p><w:p><w:r><w:t>Third paragraph.</w:t></w:r></w:p><w:sectPr><w:pgSz w:w="11906" w:h="16838"/></w:sectPr></w:body></w:document>"#
        );
        let core = format!(
            r#"{CORE_XML_TEMPLATE}<dc:title>{title}</dc:title><dc:creator>LocalPDF-TUI</dc:creator><dcterms:created xsi:type="dcterms:W3CDTF">2026-01-01T00:00:00Z</dcterms:created><dcterms:modified xsi:type="dcterms:W3CDTF">2026-01-01T00:00:00Z</dcterms:modified></cp:coreProperties>"#
        );
        let entries = vec![
            (
                "[Content_Types].xml".to_string(),
                br#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/><Override PartName="/docProps/core.xml" ContentType="application/vnd.openxmlformats-package.core-properties+xml"/></Types>"#.to_vec(),
            ),
            (
                "_rels/.rels".to_string(),
                br#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="word/document.xml"/><Relationship Id="rId2" Type="http://schemas.openxmlformats.org/package/2006/relationships/metadata/core-properties" Target="docProps/core.xml"/></Relationships>"#.to_vec(),
            ),
            ("word/document.xml".to_string(), document.into_bytes()),
            ("docProps/core.xml".to_string(), core.into_bytes()),
        ];
        let bytes = zip_store(&entries);
        let dest = self.resolve_destination(std::path::Path::new(name))?;
        fs::write(&dest, &bytes).map_err(|e| AppError::Io(dest.display().to_string(), e))?;
        Ok(dest)
    }

    /// Demo/test fixture: a small valid .xlsx (two sheets: inline-string
    /// data + shared-string notes).
    pub fn generate_sample_xlsx(&self, name: &str) -> AppResult<std::path::PathBuf> {
        let workbook = br#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><sheets><sheet name="Data" sheetId="1" r:id="rId1"/><sheet name="Notes" sheetId="2" r:id="rId2"/></sheets></workbook>"#.to_vec();
        let rels = br#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/><Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet2.xml"/><Relationship Id="rId3" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/styles" Target="styles.xml"/><Relationship Id="rId4" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/sharedStrings" Target="sharedStrings.xml"/></Relationships>"#.to_vec();
        let sheet1 = br#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheetData><row r="1"><c r="A1" t="inlineStr"><is><t>Item</t></is></c><c r="B1" t="inlineStr"><is><t>Qty</t></is></c><c r="C1" t="inlineStr"><is><t>Price</t></is></c></row><row r="2"><c r="A2" t="inlineStr"><is><t>Widget</t></is></c><c r="B2"><v>3</v></c><c r="C2"><v>9.5</v></c></row><row r="3"><c r="A3" t="inlineStr"><is><t>Gadget</t></is></c><c r="B3"><v>7</v></c><c r="C3"><v>4.25</v></c></row></sheetData></worksheet>"#.to_vec();
        let sheet2 = br#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheetData><row r="1"><c r="A1" t="s"><v>0</v></c></row><row r="2"><c r="A2" t="s"><v>1</v></c></row></sheetData></worksheet>"#.to_vec();
        let shared = br#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><sst xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" count="2" uniqueCount="2"><si><t>hello</t></si><si><t>world</t></si></sst>"#.to_vec();
        let styles = br#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><styleSheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><fonts count="1"><font><sz val="11"/></font></fonts><fills count="1"><fill><patternFill patternType="none"/></fill></fills><borders count="1"><border/></borders><cellStyleXfs count="1"><xf/></cellStyleXfs><cellXfs count="1"><xf/></cellXfs></styleSheet>"#.to_vec();
        let core = format!(
            r#"{CORE_XML_TEMPLATE}<dc:title>Sample workbook</dc:title><dc:creator>LocalPDF-TUI</dc:creator><dcterms:created xsi:type="dcterms:W3CDTF">2026-01-01T00:00:00Z</dcterms:created><dcterms:modified xsi:type="dcterms:W3CDTF">2026-01-01T00:00:00Z</dcterms:modified></cp:coreProperties>"#
        );
        let entries = vec![
            (
                "[Content_Types].xml".to_string(),
                br#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/><Override PartName="/xl/worksheets/sheet1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/><Override PartName="/xl/worksheets/sheet2.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/><Override PartName="/xl/styles.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.styles+xml"/><Override PartName="/xl/sharedStrings.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sharedStrings+xml"/><Override PartName="/docProps/core.xml" ContentType="application/vnd.openxmlformats-package.core-properties+xml"/></Types>"#.to_vec(),
            ),
            (
                "_rels/.rels".to_string(),
                br#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/><Relationship Id="rId2" Type="http://schemas.openxmlformats.org/package/2006/relationships/metadata/core-properties" Target="docProps/core.xml"/></Relationships>"#.to_vec(),
            ),
            ("xl/workbook.xml".to_string(), workbook),
            ("xl/_rels/workbook.xml.rels".to_string(), rels),
            ("xl/worksheets/sheet1.xml".to_string(), sheet1),
            ("xl/worksheets/sheet2.xml".to_string(), sheet2),
            ("xl/sharedStrings.xml".to_string(), shared),
            ("xl/styles.xml".to_string(), styles),
            ("docProps/core.xml".to_string(), core.into_bytes()),
        ];
        let bytes = zip_store(&entries);
        let dest = self.resolve_destination(std::path::Path::new(name))?;
        fs::write(&dest, &bytes).map_err(|e| AppError::Io(dest.display().to_string(), e))?;
        Ok(dest)
    }
}

// ── shared plumbing for office write ops ──────────────────────────────────

fn office_op_report(
    operation: &'static str,
    doc: &OfficeDoc,
    resolved: &Path,
    written: &Path,
    detail: Option<String>,
) -> OfficeOpReport {
    OfficeOpReport {
        status: "success",
        operation,
        kind: doc.kind.as_str(),
        source_file: display_path(resolved),
        output_file: display_path(written),
        parts: doc.parts.len() as u32,
        detail,
    }
}

/// Wire a freshly created docProps/core.xml into the package (content-type
/// override + root relationship) when the part was not there before.
fn ensure_core_wired(doc: &mut OfficeDoc) {
    if let Some(ct) = doc.part_text("[Content_Types].xml") {
        if !ct.contains("docProps/core.xml") {
            let mut rebuilt = ct.to_string();
            let pos = rebuilt.rfind("</Types>").unwrap_or(rebuilt.len());
            rebuilt.insert_str(
                pos,
                r#"<Override PartName="/docProps/core.xml" ContentType="application/vnd.openxmlformats-package.core-properties+xml"/>"#,
            );
            doc.parts.insert("[Content_Types].xml".into(), rebuilt.into_bytes());
        }
    }
    if let Some(rels) = doc.part_text("_rels/.rels") {
        if !rels.contains("docProps/core.xml") {
            let mut rebuilt = rels.to_string();
            let pos = rebuilt.rfind("</Relationships>").unwrap_or(rebuilt.len());
            rebuilt.insert_str(
                pos,
                r#"<Relationship Id="rId900" Type="http://schemas.openxmlformats.org/package/2006/relationships/metadata/core-properties" Target="docProps/core.xml"/>"#,
            );
            doc.parts.insert("_rels/.rels".into(), rebuilt.into_bytes());
        }
    }
}

/// Guarantee that `base` contains the src media part named `rel`
/// (`"media/image1.png"` style) with exactly the source's bytes:
/// reuses an identical part, or copies under a collision-free name.
/// Returns the part name the relationship target should use.
fn ensure_media_part(base: &mut OfficeDoc, src: &OfficeDoc, rel: &str) -> String {
    // `rel` is the filename within `word/media/` (the target is
    // `media/<rel>` relative to the document part).
    let part = format!("word/media/{rel}");
    let Some(data) = src.parts.get(&part) else {
        return rel.to_string(); // external or missing: keep the name as-is
    };
    if base
        .part(&part)
        .map(|b| b == data)
        .unwrap_or(false)
    {
        return rel.to_string(); // identical content already in base
    }
    let (stem, ext) = match rel.rfind('.') {
        Some(i) if i > 0 => (&rel[..i], &rel[i..]),
        _ => (rel, ""),
    };
    let mut n = 1u32;
    loop {
        let cand = format!("{stem}_{n}{ext}");
        let cand_part = format!("word/media/{cand}");
        match base.part(&cand_part) {
            None => {
                base.parts.insert(cand_part, data.clone());
                return cand;
            }
            Some(b) if b == data => return cand,
            Some(_) => n += 1,
        }
    }
}

/// Append `src`'s body into `base`, copying media and remapping the
/// relationship ids so image/link references keep working.
fn merge_doc_into(base: &mut OfficeDoc, src: &OfficeDoc) -> AppResult<()> {
    let src_doc = src
        .part_text("word/document.xml")
        .ok_or_else(|| AppError::Operation("source docx has no word/document.xml".into()))?;
    let mut body = docx_body_inner(src_doc)?;

    let base_rels = base
        .part_text("word/_rels/document.xml.rels")
        .unwrap_or("")
        .to_string();
    let base_max = element_open_tags(&base_rels, "Relationship")
        .iter()
        .filter_map(|t| {
            attr(&tag_attrs(t), "Id")
                .and_then(|id| id.strip_prefix("rId").and_then(|n| n.parse::<u32>().ok()))
        })
        .max()
        .unwrap_or(0);
    let src_rels = src.part_text("word/_rels/document.xml.rels").unwrap_or("");
    let mut map: BTreeMap<String, String> = BTreeMap::new();
    let mut new_rel_tags: Vec<String> = Vec::new();
    let mut seq = 0u32;
    for tag in element_open_tags(src_rels, "Relationship") {
        let a = tag_attrs(&tag);
        let id = attr(&a, "Id").unwrap_or_default();
        if id.is_empty() {
            continue;
        }
        let target = attr(&a, "Target").unwrap_or_default();
        seq += 1;
        let new_id = format!("rId{}", base_max + seq);
        map.insert(id.clone(), new_id.clone());
        // Copy the media part when the target is an embedded file. On a
        // name collision with different content, copy under a fresh part
        // name so the source's image never silently resolves to the
        // base document's same-named file.
        let (final_target, copied) = match target.strip_prefix("media/") {
            Some(rel) => {
                let name = ensure_media_part(base, src, rel);
                if name == rel {
                    (target.clone(), false)
                } else {
                    (format!("media/{name}"), true)
                }
            }
            None => (target.clone(), false),
        };
        let mut new_tag = tag.replace(&format!(r#"Id="{id}""#), &format!(r#"Id="{new_id}""#));
        if copied {
            new_tag = new_tag
                .replace(&format!(r#"Target="{target}""#), &format!(r#"Target="{final_target}""#));
        }
        new_rel_tags.push(new_tag);
    }
    if !map.is_empty() {
        body = remap_rids(&body, &map);
        let mut rels = if base_rels.trim().is_empty() {
            r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"></Relationships>""#.to_string()
        } else {
            base_rels
        };
        let pos = rels.rfind("</Relationships>").unwrap_or(rels.len());
        rels.insert_str(pos, &new_rel_tags.join(""));
        base.parts
            .insert("word/_rels/document.xml.rels".into(), rels.into_bytes());
    }

    // Append the body content into base's document, before </w:body>.
    let bdoc = base
        .part_text("word/document.xml")
        .ok_or_else(|| AppError::Operation("base docx has no word/document.xml".into()))?
        .to_string();
    let pos = bdoc
        .rfind("</w:body>")
        .ok_or_else(|| AppError::Operation("base document.xml has no </w:body>".into()))?;
    let mut newdoc = bdoc[..pos].to_string();
    newdoc.push_str(&body);
    newdoc.push_str(&bdoc[pos..]);
    base.parts.insert("word/document.xml".into(), newdoc.into_bytes());

    // Make sure common image defaults exist in [Content_Types].xml.
    let ct = base.part_text("[Content_Types].xml").unwrap_or("").to_string();
    let mut rebuilt = ct;
    for (ext, ctype) in [
        ("png", "image/png"),
        ("jpeg", "image/jpeg"),
        ("jpg", "image/jpeg"),
        ("gif", "image/gif"),
    ] {
        let marker = format!(r#"Extension="{ext}""#);
        if !rebuilt.contains(&marker) {
            let pos = rebuilt.rfind("</Types>").unwrap_or(rebuilt.len());
            rebuilt.insert_str(
                pos,
                &format!(r#"<Default Extension="{ext}" ContentType="{ctype}"/>"#),
            );
        }
    }
    base.parts
        .insert("[Content_Types].xml".into(), rebuilt.into_bytes());
    Ok(())
}

/// Rewrite `r:embed` / `r:link` / `r:id` attribute values through `map`.
fn remap_rids(xml: &str, map: &BTreeMap<String, String>) -> String {
    const NEEDLES: [&str; 3] = [r#"r:embed=""#, r#"r:link=""#, r#"r:id=""#];
    let mut out = String::new();
    let mut rest = xml;
    loop {
        let mut best: Option<(usize, &str)> = None;
        for n in NEEDLES {
            if let Some(p) = rest.find(n) {
                if best.map_or(true, |(bp, _)| p < bp) {
                    best = Some((p, n));
                }
            }
        }
        let Some((pos, needle)) = best else {
            out.push_str(rest);
            break;
        };
        // `needle` ends with the opening quote, so the value starts right
        // after it: `pos + needle.len()`.
        let value_start = pos + needle.len();
        let end = match rest[value_start..].find('"') {
            Some(r) => value_start + r,
            None => {
                out.push_str(rest);
                break;
            }
        };
        let value = &rest[value_start..end];
        if let Some(new) = map.get(value) {
            out.push_str(&rest[..pos]);
            out.push_str(needle);
            out.push_str(new);
            out.push('"');
        } else {
            out.push_str(&rest[..end + 1]);
        }
        rest = &rest[end + 1..];
    }
    out
}

/// A tiny standalone HTML page: one `<pre>` per sheet (xlsx) or the whole
/// text (docx).
fn office_html(stem: &str, doc: &OfficeDoc, text: &str) -> String {
    let title = xml_escape(stem);
    let body = match doc.kind {
        OfficeKind::Docx => format!("<pre>{}</pre>", xml_escape(text)),
        OfficeKind::Xlsx => {
            let shared = shared_strings(doc);
            let refs = xlsx_sheet_refs(doc);
            let targets = xlsx_rel_targets(doc);
            refs.iter()
                .map(|s| {
                    let part = targets.get(&s.rid).cloned().unwrap_or_default();
                    let csv = xlsx_sheet_csv(doc, &part, &shared);
                    format!(
                        r#"<h2>{}</h2><pre>{}</pre>"#,
                        xml_escape(&s.name),
                        xml_escape(&csv)
                    )
                })
                .collect()
        }
    };
    format!(
        r#"<!DOCTYPE html>
<html><head><meta charset="utf-8"><title>{title}</title><style>body{{font-family:sans-serif;margin:2em;max-width:60em}}pre{{white-space:pre-wrap;background:#f6f8fa;padding:1em;border-radius:6px}}h2{{border-bottom:1px solid #ccc;padding-bottom:.2em}}</style></head><body><h1>{title}</h1>{body}</body></html>"#
    )
}

/// Largest char boundary <= n in `s` (never mid-character).
fn char_boundary_floor(s: &str, n: usize) -> usize {
    if n >= s.len() {
        return s.len();
    }
    let mut i = n;
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

/// Soft-wrap a line at `MAX` chars. Words stay whole when they fit;
/// over-long words are hard-cut. Output is newline-separated pieces.
fn wrap_line(line: &str) -> String {
    const MAX: usize = 95;
    if line.len() <= MAX {
        return line.to_string();
    }
    let mut tokens: Vec<String> = Vec::new();
    for w in line.split_whitespace() {
        if w.len() <= MAX {
            tokens.push(w.to_string());
        } else {
            let mut rest = w;
            while rest.len() > MAX {
                let cut = char_boundary_floor(rest, MAX);
                tokens.push(rest[..cut].to_string());
                rest = &rest[cut..];
            }
            if !rest.is_empty() {
                tokens.push(rest.to_string());
            }
        }
    }
    let mut out = String::new();
    let mut cur = String::new();
    for t in tokens {
        if cur.is_empty() {
            cur = t;
        } else if cur.len() + 1 + t.len() <= MAX {
            cur.push(' ');
            cur.push_str(&t);
        } else {
            out.push_str(&cur);
            out.push('\n');
            cur = t;
        }
    }
    if !cur.is_empty() {
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(&cur);
    }
    out
}

// ── tests ──────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    fn engine(name: &str) -> Engine {
        let root = std::env::temp_dir().join(format!(
            "localpdf-office-{name}-{}",
            std::process::id()
        ));
        let _ = std::fs::create_dir_all(&root);
        Engine::new(&root).unwrap()
    }

    #[test]
    fn detect_kind_routes_formats() {
        let e = engine("detect");
        let pdf = e.generate_sample("d.pdf", "Page").unwrap();
        let dx = e.generate_sample_docx("d.docx", "Doc").unwrap();
        let xx = e.generate_sample_xlsx("d.xlsx").unwrap();
        assert_eq!(e.detect_kind(&pdf).unwrap(), Format::Pdf);
        assert_eq!(e.detect_kind(&dx).unwrap(), Format::Docx);
        assert_eq!(e.detect_kind(&xx).unwrap(), Format::Xlsx);
    }

    #[test]
    fn docx_info_counts() {
        let e = engine("docxinfo");
        let p = e.generate_sample_docx("doc.docx", "Quarterly Report").unwrap();
        let r = e.office_info(&p).unwrap();
        assert_eq!(r.kind, "docx");
        assert_eq!(r.title.as_deref(), Some("Quarterly Report"));
        assert_eq!(r.paragraphs, Some(4));
        assert!(r.words.unwrap() > 20);
        assert!(r.characters.unwrap() > 50);
    }

    #[test]
    fn docx_metadata_and_scrub() {
        let e = engine("scrub");
        e.generate_sample_docx("doc.docx", "T").unwrap();
        let pairs = vec![("Author".to_string(), "Me".to_string())];
        e.office_set_metadata(Path::new("doc.docx"), &pairs, Path::new("meta.docx"))
            .unwrap();
        let m = e.office_info(Path::new("meta.docx")).unwrap();
        assert_eq!(m.author.as_deref(), Some("Me"));
        e.office_scrub(Path::new("meta.docx"), Path::new("clean.docx")).unwrap();
        let c = e.office_info(Path::new("clean.docx")).unwrap();
        assert_eq!(c.author, None);
    }

    #[test]
    fn docx_extract_text() {
        let e = engine("extract");
        e.generate_sample_docx("doc.docx", "T").unwrap();
        let r = e.office_extract_text(Path::new("doc.docx"), None).unwrap();
        let t = r.text.as_ref().unwrap();
        assert!(t.contains("Sample document generated by LocalPDF-TUI"));
        assert!(t.contains("Second paragraph\tafter a tab"));
        assert!(t.contains("Third paragraph."));
        assert_eq!(r.pages, 1);
        assert!(r.characters > 100);
    }

    #[test]
    fn xlsx_sheets_ops() {
        let e = engine("sheets");
        e.generate_sample_xlsx("wb.xlsx").unwrap();
        e.xlsx_sheets_op(Path::new("wb.xlsx"), "order", "2,1", Path::new("ordered.xlsx"))
            .unwrap();
        assert_eq!(
            e.office_info(Path::new("ordered.xlsx")).unwrap().sheets,
            vec!["Notes", "Data"]
        );
        e.xlsx_sheets_op(Path::new("wb.xlsx"), "keep", "1", Path::new("kept.xlsx")).unwrap();
        assert_eq!(e.office_info(Path::new("kept.xlsx")).unwrap().sheets, vec!["Data"]);
        e.xlsx_sheets_op(Path::new("wb.xlsx"), "drop", "1", Path::new("dropped.xlsx")).unwrap();
        assert_eq!(e.office_info(Path::new("dropped.xlsx")).unwrap().sheets, vec!["Notes"]);
        // Out-of-range and wrong-kind inputs error.
        assert!(e.xlsx_sheets_op(Path::new("wb.xlsx"), "keep", "9", Path::new("z.xlsx")).is_err());
        assert!(e.xlsx_sheets_op(Path::new("wb.xlsx"), "order", "1", Path::new("z.xlsx")).is_err());
        let dx = e.generate_sample_docx("d.docx", "x").unwrap();
        assert!(e.xlsx_sheets_op(&dx, "keep", "1", Path::new("o.xlsx")).is_err());
    }

    #[test]
    fn xlsx_extract_text_csv() {
        let e = engine("xlsxtext");
        e.generate_sample_xlsx("wb.xlsx").unwrap();
        let r = e.office_extract_text(Path::new("wb.xlsx"), None).unwrap();
        let t = r.text.as_ref().unwrap();
        assert!(t.contains("# Data"));
        assert!(t.contains("Item,Qty,Price"));
        assert!(t.contains("Widget,3,9.5"));
        assert!(t.contains("hello") && t.contains("world"));
        assert_eq!(r.pages, 2);
    }

    #[test]
    fn office_compress_roundtrip() {
        let e = engine("compress");
        e.generate_sample_xlsx("big.xlsx").unwrap();
        let r = e.office_compress(Path::new("big.xlsx"), Path::new("big_c.xlsx"), 9).unwrap();
        assert_eq!(r.operation, "compress");
        assert_eq!(
            e.office_info(Path::new("big_c.xlsx")).unwrap().sheets,
            vec!["Data", "Notes"]
        );
    }

    #[test]
    fn office_repair() {
        let e = engine("repair");
        e.generate_sample_docx("d.docx", "T").unwrap();
        let r = e.office_repair(Path::new("d.docx"), Path::new("d_repaired.docx")).unwrap();
        assert!(r.recovered);
        assert_eq!(Some("rezipped"), r.recovery_kind);
        assert_eq!(e.office_info(Path::new("d_repaired.docx")).unwrap().kind, "docx");
    }

    #[test]
    fn docx_merge_appends() {
        let e = engine("merge");
        e.generate_sample_docx("a.docx", "Alpha").unwrap();
        e.generate_sample_docx("b.docx", "Beta").unwrap();
        e.docx_merge(
            &[
                std::path::PathBuf::from("a.docx"),
                std::path::PathBuf::from("b.docx"),
            ],
            Path::new("merged.docx"),
        )
        .unwrap();
        let r = e.office_extract_text(Path::new("merged.docx"), None).unwrap();
        let t = r.text.as_ref().unwrap();
        assert!(t.contains("Alpha") && t.contains("Beta"));
        // Both bodies' paragraphs survived.
        let count = t.matches("Third paragraph.").count();
        assert_eq!(count, 2);
    }

    #[test]
    fn office_toc() {
        let e = engine("toc");
        e.generate_sample_xlsx("w.xlsx").unwrap();
        e.generate_sample_docx("d.docx", "The Heading").unwrap();
        let xt = e.office_toc(Path::new("w.xlsx")).unwrap();
        assert_eq!(
            xt.entries.iter().map(|e| e.title.as_str()).collect::<Vec<_>>(),
            vec!["Data", "Notes"]
        );
        let dt = e.office_toc(Path::new("d.docx")).unwrap();
        assert!(dt
            .entries
            .iter()
            .any(|e| e.title == "The Heading"));
    }

    #[test]
    fn office_convert_targets() {
        let e = engine("convert");
        e.generate_sample_docx("d.docx", "C").unwrap();
        e.office_convert(Path::new("d.docx"), "txt", Some(Path::new("d.txt"))).unwrap();
        let txt = fs::read_to_string(e.root().join("d.txt")).unwrap();
        assert!(txt.contains("Sample document"));
        e.office_convert(Path::new("d.docx"), "pdf", Some(Path::new("d.pdf"))).unwrap();
        let pdf_bytes = fs::read(e.root().join("d.pdf")).unwrap();
        assert!(pdf_bytes.starts_with(b"%PDF"));
        e.generate_sample_xlsx("w.xlsx").unwrap();
        e.office_convert(Path::new("w.xlsx"), "csv", Some(Path::new("w.csv"))).unwrap();
        let csv = fs::read_to_string(e.root().join("w.csv")).unwrap();
        assert!(csv.contains("Item,Qty,Price"));
        // csv on a docx source is refused.
        assert!(e.office_convert(Path::new("d.docx"), "csv", Some(Path::new("bad.csv"))).is_err());
    }

    #[test]
    fn xlsx_sheet_csv_handles_gaps() {
        let mut parts = BTreeMap::new();
        parts.insert(
            "xl/worksheets/sheet1.xml".to_string(),
            br#"<worksheet><sheetData><row r="1"><c r="A1"><v>1</v></c><c r="C1"><v>3</v></c></row></sheetData></worksheet>"#.to_vec(),
        );
        let doc = OfficeDoc {
            kind: OfficeKind::Xlsx,
            parts,
        };
        let csv = xlsx_sheet_csv(&doc, "xl/worksheets/sheet1.xml", &[]);
        assert_eq!(csv, "1,,3");
    }

    #[test]
    fn remap_rids_rewrites_values() {
        let mut map = BTreeMap::new();
        map.insert("rId5".to_string(), "rId42".to_string());
        let xml = r#"<a r:embed="rId5" x="1"/><b r:id="rId7"/>"#;
        let out = remap_rids(xml, &map);
        assert!(out.contains(r#"r:embed="rId42""#));
        assert!(out.contains(r#"r:id="rId7""#)); // unmapped stays
    }

    /// Real Excel files carry `xl/calcChain.xml`; dropping sheets must
    /// remove it (part + Override + Relationship) or Excel offers to
    /// "repair" the workbook on open.
    #[test]
    fn xlsx_drop_sheet_removes_calc_chain() {
        let e = engine("dropcc");
        let mut parts = BTreeMap::new();
        parts.insert(
            "[Content_Types].xml".to_string(),
            br#"<?xml version="1.0" encoding="UTF-8"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/><Override PartName="/xl/worksheets/sheet1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/><Override PartName="/xl/worksheets/sheet2.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/><Override PartName="/xl/calcChain.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.calcChain+xml"/></Types>"#.to_vec(),
        );
        parts.insert(
            "xl/workbook.xml".to_string(),
            br#"<?xml version="1.0" encoding="UTF-8"?><workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><sheets><sheet name="S1" sheetId="1" r:id="rId1"/><sheet name="S2" sheetId="2" r:id="rId2"/></sheets></workbook>"#.to_vec(),
        );
        parts.insert(
            "xl/_rels/workbook.xml.rels".to_string(),
            br#"<?xml version="1.0" encoding="UTF-8"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/><Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet2.xml"/><Relationship Id="rId3" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/calcChain" Target="calcChain.xml"/></Relationships>"#.to_vec(),
        );
        parts.insert(
            "xl/worksheets/sheet1.xml".to_string(),
            br#"<?xml version="1.0" encoding="UTF-8"?><worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheetData><row r="1"><c r="A1"><v>1</v></c></row></sheetData></worksheet>"#.to_vec(),
        );
        parts.insert(
            "xl/worksheets/sheet2.xml".to_string(),
            br#"<?xml version="1.0" encoding="UTF-8"?><worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheetData><row r="1"><c r="A1"><v>2</v></c></row></sheetData></worksheet>"#.to_vec(),
        );
        parts.insert(
            "xl/calcChain.xml".to_string(),
            br#"<?xml version="1.0" encoding="UTF-8"?><calcChain xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><c r="A1" i="1"/></calcChain>"#.to_vec(),
        );
        let entries: Vec<(String, Vec<u8>)> = parts.into_iter().collect();
        let src = e.resolve_destination(Path::new("in.xlsx")).unwrap();
        fs::write(&src, zip_store(&entries)).unwrap();
        let out = e.resolve_destination(Path::new("out.xlsx")).unwrap();
        e.xlsx_sheets_op(&src, "drop", "2", &out).unwrap();
        let (doc, _) = e.open_office(&out).unwrap();
        assert!(!doc.has("xl/calcChain.xml"), "calcChain part must go");
        assert!(doc.part_text("xl/_rels/workbook.xml.rels").unwrap().contains("worksheet"));
        assert!(!doc.part_text("xl/_rels/workbook.xml.rels").unwrap().contains("calcChain"));
        assert!(!doc.part_text("[Content_Types].xml").unwrap().contains("calcChain"));
        assert!(doc.part_text("xl/worksheets/sheet1.xml").is_some(), "kept sheet stays");
    }

    /// When base and src docx both embed `media/image1.png` with different
    /// bytes, the merge must copy the src image under a fresh part name and
    /// repoint the relationship — never silently reuse the base's file.
    #[test]
    fn docx_merge_media_collision_copies_renamed() {
        let e = engine("mergemedia");
        let mk = |name: &str, png_bytes: u8, rid: &str| {
            let mut parts = BTreeMap::new();
            parts.insert(
                "[Content_Types].xml".to_string(),
                br#"<?xml version="1.0" encoding="UTF-8"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Default Extension="png" ContentType="image/png"/><Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/></Types>"#.to_vec(),
            );
            let doc = format!(
                r#"<?xml version="1.0" encoding="UTF-8"?><w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><w:body><w:p><w:r><w:drawing><a:blip r:embed="{rid}"/></w:drawing></w:r></w:p></w:body></w:document>"#
            );
            parts.insert("word/document.xml".to_string(), doc.into_bytes());
            parts.insert(
                "word/_rels/document.xml.rels".to_string(),
                format!(
                    r#"<?xml version="1.0" encoding="UTF-8"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="{rid}" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/image" Target="media/image1.png"/></Relationships>"#
                )
                .into_bytes(),
            );
            parts.insert("word/media/image1.png".to_string(), vec![png_bytes; 4]);
            let entries: Vec<(String, Vec<u8>)> = parts.into_iter().collect();
            let p = e.resolve_destination(Path::new(name)).unwrap();
            fs::write(&p, zip_store(&entries)).unwrap();
            p
        };
        let a = mk("a.docx", 0xAA, "rId5");
        let b = mk("b.docx", 0xBB, "rId5");
        let out = e.resolve_destination(Path::new("merged.docx")).unwrap();
        e.docx_merge(&[a.clone(), b], &out).unwrap();
        let (doc, _) = e.open_office(&out).unwrap();
        // base's original image is untouched
        assert_eq!(doc.part("word/media/image1.png").unwrap(), &vec![0xAA; 4]);
        // src's image was copied under a fresh name
        assert_eq!(doc.part("word/media/image1_1.png").unwrap(), &vec![0xBB; 4]);
        // the appended document references the copy, not the base's file
        let rels = doc.part_text("word/_rels/document.xml.rels").unwrap();
        assert!(rels.contains(r#"Target="media/image1_1.png""#));
    }

    /// `scrub` must clear `docProps/app.xml` (Application / Company /
    /// last-printed / total-editing-time) — not just core.xml.
    #[test]
    fn office_scrub_clears_app_xml() {
        let e = engine("scrubapp");
        let mut parts = BTreeMap::new();
        parts.insert(
            "[Content_Types].xml".to_string(),
            br#"<?xml version="1.0" encoding="UTF-8"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/></Types>"#.to_vec(),
        );
        parts.insert(
            "word/document.xml".to_string(),
            br#"<?xml version="1.0" encoding="UTF-8"?><w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body><w:p><w:r><w:t>hi</w:t></w:r></w:p></w:body></w:document>"#.to_vec(),
        );
        parts.insert(
            "docProps/core.xml".to_string(),
            br#"<?xml version="1.0" encoding="UTF-8"?><cp:coreProperties xmlns:cp="http://schemas.openxmlformats.org/package/2006/metadata/core-properties"><dc:title xmlns:dc="http://purl.org/dc/elements/1.1/">T</dc:title><dc:creator xmlns:dc="http://purl.org/dc/elements/1.1/">Me</dc:creator></cp:coreProperties>"#.to_vec(),
        );
        parts.insert(
            "docProps/app.xml".to_string(),
            br#"<?xml version="1.0" encoding="UTF-8"?><Properties xmlns="http://schemas.openxmlformats.org/officeDocument/2006/extended-properties"><Application>Microsoft Office Word</Application><Company>ACME Corp</Company><TotalTime>99</TotalTime><LastPrinted>2024-01-01T00:00:00Z</LastPrinted></Properties>"#.to_vec(),
        );
        let entries: Vec<(String, Vec<u8>)> = parts.into_iter().collect();
        let src = e.resolve_destination(Path::new("a.docx")).unwrap();
        fs::write(&src, zip_store(&entries)).unwrap();
        let out = e.resolve_destination(Path::new("clean.docx")).unwrap();
        let report = e.office_scrub(&src, &out).unwrap();
        let (doc, _) = e.open_office(&out).unwrap();
        let app = doc.part_text("docProps/app.xml").unwrap();
        assert!(!app.contains("ACME"));
        assert!(!app.contains("LastPrinted"));
        assert!(app.contains("<Properties"));
        assert!(report.removed.iter().any(|r| r.contains("app")));
    }
}
