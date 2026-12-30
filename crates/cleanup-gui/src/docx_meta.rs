//! Opt-in DOCX author & document-property metadata inspector and scrubber.
//!
//! `cleanup-formats::Docx` flags and scrubs *AI/generator-signature* metadata (e.g.
//! `python-docx`, `ChatGPT`, C2PA stores) while intentionally leaving ordinary human
//! author names alone. This module adds an opt-in GUI toggle that inspects and clears
//! standard Word author/property fields (`docProps/core.xml` and `docProps/app.xml`)
//! without touching prose, styles, formatting, or embedded media.

use quick_xml::events::Event;
use quick_xml::reader::Reader;
use std::io::{Cursor, Read, Write};
use std::ops::Range;
use zip::{ZipArchive, ZipWriter};

const CORE_PART: &str = "docProps/core.xml";
const APP_PART: &str = "docProps/app.xml";

const CORE_FIELDS: &[&str] = &[
    "creator",
    "lastModifiedBy",
    "title",
    "subject",
    "description",
    "keywords",
];

const APP_FIELDS: &[&str] = &["Company", "Manager", "Application"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DocxMetaField {
    pub part: &'static str,
    pub field: String,
    pub value: String,
}

fn read_part(zip_bytes: &[u8], part: &str) -> Option<Vec<u8>> {
    let mut archive = ZipArchive::new(Cursor::new(zip_bytes)).ok()?;
    let mut file = archive.by_name(part).ok()?;
    let mut buf = Vec::new();
    file.read_to_end(&mut buf).ok()?;
    Some(buf)
}

fn element_text_ranges(xml: &[u8], wanted: &[&str]) -> Vec<(String, Range<usize>)> {
    let mut reader = Reader::from_reader(xml);
    let mut out = Vec::new();
    let mut open: Option<(String, usize)> = None;
    let mut buf = Vec::new();
    loop {
        let pre = reader.buffer_position() as usize;
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                let qname = e.name();
                let local_name = qname.local_name();
                let name: &str = local_name.as_ref();
                if wanted.contains(&name) {
                    open = Some((name.to_string(), reader.buffer_position() as usize));
                }
            }
            Ok(Event::End(e)) => {
                if let Some((name, start)) = open.take() {
                    if e.name().local_name().as_ref() == name.as_str() && pre >= start {
                        out.push((name, start..pre));
                    } else {
                        open = Some((name, start));
                    }
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    out
}

/// Inspect a `.docx` archive for non-empty author/property fields in
/// `docProps/core.xml` and `docProps/app.xml`.
pub fn inspect_docx_author_metadata(zip_bytes: &[u8]) -> Vec<DocxMetaField> {
    let mut out = Vec::new();
    for (part, fields) in [(CORE_PART, CORE_FIELDS), (APP_PART, APP_FIELDS)] {
        let Some(xml) = read_part(zip_bytes, part) else {
            continue;
        };
        for (field, range) in element_text_ranges(&xml, fields) {
            let Ok(raw) = std::str::from_utf8(&xml[range]) else {
                continue;
            };
            let value = raw.trim();
            if !value.is_empty() {
                out.push(DocxMetaField {
                    part,
                    field,
                    value: value.to_string(),
                });
            }
        }
    }
    out
}

/// Clear non-empty author/property fields from `docProps/core.xml` and
/// `docProps/app.xml`, preserving all other archive parts byte-for-byte.
/// Returns `None` if no matching non-empty fields exist or if the bytes are not a valid zip.
pub fn strip_docx_author_metadata(zip_bytes: &[u8]) -> Option<Vec<u8>> {
    let mut replacements: Vec<(&'static str, Vec<u8>)> = Vec::new();
    for (part, fields) in [(CORE_PART, CORE_FIELDS), (APP_PART, APP_FIELDS)] {
        let Some(xml) = read_part(zip_bytes, part) else {
            continue;
        };
        let edits: Vec<(Range<usize>, String)> = element_text_ranges(&xml, fields)
            .into_iter()
            .filter(|(_, range)| {
                std::str::from_utf8(&xml[range.clone()])
                    .map(|s| !s.trim().is_empty())
                    .unwrap_or(false)
            })
            .map(|(_, range)| (range, String::new()))
            .collect();
        if !edits.is_empty() {
            let scrubbed = cleanup_core::splice(&xml, &edits).ok()?;
            replacements.push((part, scrubbed));
        }
    }

    if replacements.is_empty() {
        return None;
    }

    let mut archive = ZipArchive::new(Cursor::new(zip_bytes)).ok()?;
    let mut out_buf = Vec::new();
    {
        let mut writer = ZipWriter::new(Cursor::new(&mut out_buf));
        for i in 0..archive.len() {
            let entry = archive.by_index(i).ok()?;
            let name = entry.name().ok()?.into_owned();
            let method = entry.compression();
            drop(entry);

            if let Some((_, new_bytes)) = replacements.iter().find(|(p, _)| *p == name) {
                let opts = zip::write::SimpleFileOptions::default().compression_method(method);
                writer.start_file(&name, opts).ok()?;
                writer.write_all(new_bytes).ok()?;
            } else {
                let raw_entry = archive.by_index_raw(i).ok()?;
                writer.raw_copy_file(raw_entry).ok()?;
            }
        }
        writer.finish().ok()?;
    }
    Some(out_buf)
}
