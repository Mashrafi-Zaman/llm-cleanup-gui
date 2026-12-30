//! Core frontend engine for `aiclean-gui`.
//!
//! Pure Rust module (zero Slint dependency) that wires directly into `cleanup-core`,
//! `cleanup-formats`, `cleanup-rules`, `cleanup-convert`, and `docx_meta`. Supports
//! single-file and batch-folder scanning, category badges, exact side-by-side
//! before/after diff rows, custom rule packs, opt-in metadata stripping, overwrite vs.
//! `.cleaned.<ext>` saving, and rule/coverage reporting.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use cleanup_convert::Target;
use cleanup_core::{
    CleanupLevel, Ctx, Document, Edit, FormatId, clean, cleaned_sibling_path,
    ensure_output_extension,
};
use cleanup_formats::{format_for_path, formatter_for_path};
use cleanup_rules::{
    CATALOG_REVIEWED, OUT_OF_SCOPE, Pack, builtin_rules, coverage, load_pack_str,
    measure_disruption, rules_with_packs,
};

use crate::docx_meta::{inspect_docx_author_metadata, strip_docx_author_metadata};

/// Supported document/media extensions accepted by the GUI picker and drag-and-drop.
pub const SUPPORTED_EXTENSIONS: &[&str] = &[
    "docx", "md", "markdown", "mdown", "mkd", "txt", "text", "html", "htm", "xhtml", "pdf", "png",
    "jpg", "jpeg", "webp", "svg",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ScanCategory {
    XmlChatTags,
    InvisibleUnicode,
    AiTypography,
    Metadata,
    #[default]
    Other,
}

impl ScanCategory {
    pub fn label(self) -> &'static str {
        match self {
            ScanCategory::XmlChatTags => "XML / Chat Tags",
            ScanCategory::InvisibleUnicode => "Invisible Unicode",
            ScanCategory::AiTypography => "AI Typography",
            ScanCategory::Metadata => "Metadata",
            ScanCategory::Other => "Other",
        }
    }

    pub fn from_rule_id(rule_id: &str) -> Self {
        if rule_id.starts_with("container.") {
            ScanCategory::Metadata
        } else if rule_id == "typo.invisibles.strip"
            || rule_id == "markers.c2pa-text-manifest"
            || rule_id.starts_with("unicode.")
        {
            ScanCategory::InvisibleUnicode
        } else if rule_id.starts_with("typo.") || rule_id == "watermark.ngram-disrupt" {
            ScanCategory::AiTypography
        } else if rule_id.starts_with("markers.") {
            ScanCategory::XmlChatTags
        } else {
            ScanCategory::Other
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CategoryCounts {
    pub xml_chat_tags: usize,
    pub invisible_unicode: usize,
    pub ai_typography: usize,
    pub metadata: usize,
    pub other: usize,
    pub total_applied: usize,
    pub total_flagged: usize,
}

impl CategoryCounts {
    pub fn add_applied(&mut self, cat: ScanCategory, n: usize) {
        self.total_applied += n;
        match cat {
            ScanCategory::XmlChatTags => self.xml_chat_tags += n,
            ScanCategory::InvisibleUnicode => self.invisible_unicode += n,
            ScanCategory::AiTypography => self.ai_typography += n,
            ScanCategory::Metadata => self.metadata += n,
            ScanCategory::Other => self.other += n,
        }
    }

    pub fn add_metadata_flagged(&mut self, n: usize) {
        self.metadata += n;
        self.total_flagged += n;
    }

    pub fn merge(&mut self, other: &CategoryCounts) {
        self.xml_chat_tags += other.xml_chat_tags;
        self.invisible_unicode += other.invisible_unicode;
        self.ai_typography += other.ai_typography;
        self.metadata += other.metadata;
        self.other += other.other;
        self.total_applied += other.total_applied;
        self.total_flagged += other.total_flagged;
    }
}

#[derive(Debug, Clone)]
pub struct DiffRow {
    pub location: String,
    pub rule_label: String,
    pub category: ScanCategory,
    pub before: String,
    pub after: String,
    pub is_metadata: bool,
}

#[derive(Debug, Clone)]
pub struct LoadedPack {
    pub title: String,
    pub rule_count: usize,
    pub pack: Pack,
}

#[derive(Debug, Clone)]
pub struct CleanOptions {
    pub level: CleanupLevel,
    pub dewatermark: bool,
    pub strip_metadata: bool,
    pub overwrite: bool,
    pub custom_pack: Option<LoadedPack>,
    /// Output conversion target (only used in single-file mode when different from source).
    pub target: Option<Target>,
}

impl Default for CleanOptions {
    fn default() -> Self {
        Self {
            level: CleanupLevel::Standard,
            dewatermark: false,
            strip_metadata: true,
            overwrite: false,
            custom_pack: None,
            target: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct FileScanResult {
    pub display_name: String,
    pub counts: CategoryCounts,
    pub diffs: Vec<DiffRow>,
    pub summary_text: String,
    pub error: Option<String>,
}

#[derive(Debug, Clone)]
pub struct CleanFileOutcome {
    pub dest: PathBuf,
    pub out_ext: String,
    pub changed: bool,
    pub bytes: Vec<u8>,
    pub assets: Vec<(String, Vec<u8>)>,
}

/// Load and validate a custom `.yaml`/`.yml`/`.json` rule pack from disk.
pub fn load_custom_pack(path: &Path) -> anyhow::Result<LoadedPack> {
    let raw = std::fs::read_to_string(path)
        .map_err(|e| anyhow::anyhow!("Could not read rule pack {}: {e}", path.display()))?;
    let pack = load_pack_str(&raw)
        .map_err(|e| anyhow::anyhow!("Invalid rule pack {}: {e}", path.display()))?;
    let title = if pack.pack.title.trim().is_empty() {
        path.file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(&pack.pack.id)
            .to_string()
    } else {
        pack.pack.title.clone()
    };
    let rule_count = pack.rules.len();
    Ok(LoadedPack {
        title,
        rule_count,
        pack,
    })
}

/// Check if a file path has a supported extension.
pub fn is_supported_file(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| {
            let lower = e.to_ascii_lowercase();
            SUPPORTED_EXTENSIONS.contains(&lower.as_str())
        })
        .unwrap_or(false)
}

/// Recursively discover supported files inside a folder (sorted deterministically).
/// Skips already-cleaned `*.cleaned.*` sibling outputs and hidden dot-directories.
pub fn discover_supported_files(folder: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    collect_files_recursive(folder, &mut found);
    found.sort();
    found
}

fn collect_files_recursive(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') {
            continue;
        }
        if path.is_dir() {
            collect_files_recursive(&path, out);
        } else if path.is_file() && is_supported_file(&path) {
            if let Some(stem) = path.file_stem().and_then(|s| s.to_str())
                && stem.ends_with(".cleaned")
            {
                continue;
            }
            out.push(path);
        }
    }
}

/// Compute user-facing level descriptions with exact rule counts from `builtin_rules()`.
pub fn level_descriptions() -> [String; 3] {
    let rules = builtin_rules();
    let count_at = |lvl: CleanupLevel| -> usize {
        rules
            .iter()
            .filter(|r| r.id() != "watermark.ngram-disrupt" && lvl.includes(r.min_level()))
            .count()
    };
    [
        format!(
            "Invisible Unicode & hidden residue ({} rules)",
            count_at(CleanupLevel::Light)
        ),
        format!(
            "Light + safe typography & phrasing ({} rules)",
            count_at(CleanupLevel::Standard)
        ),
        format!(
            "Full strip + AI metadata scrub ({} rules)",
            count_at(CleanupLevel::Aggressive)
        ),
    ]
}

/// Plain-language display name for rule IDs.
pub fn friendly_rule_name(rule_id: &str) -> String {
    let known = match rule_id {
        "typo.mojibake.repair" => "Encoding damage",
        "typo.html-entities.decode" => "HTML entities",
        "typo.invisibles.strip" => "Invisible characters",
        "unicode.ansi.strip" => "Terminal escape sequences",
        "unicode.controls.strip" => "Control characters",
        "unicode.smuggled.strip" => "Smuggled Unicode characters",
        "unicode.fillers.strip" => "Invisible filler glyphs",
        "unicode.spaces.normalize" => "Unusual spaces",
        "unicode.bidi.strip-overrides" => "Text-direction overrides",
        "unicode.bidi.flag" => "Text-direction controls",
        "unicode.private-use.flag" | "unicode.private-use.strip" => "Private-use characters",
        "unicode.combining.flag" => "Stacked combining marks",
        "unicode.zero-width.flag" | "unicode.zero-width.strip" => "Zero-width joiners",
        "unicode.whitespace-stego.flag" | "unicode.whitespace-stego.strip" => {
            "Steganographic trailing whitespace"
        }
        "unicode.math-styled.flag" | "unicode.math-styled.normalize" => {
            "Mathematical styled letters"
        }
        "unicode.confusables.flag" => "Mixed-script lookalikes",
        "watermark.ngram-disrupt" => "Statistical watermark windows",
        "typo.quotes.straighten" => "Curly quotes & apostrophes",
        "typo.ligatures.expand" => "Typographic ligatures",
        "typo.ellipsis.expand" => "Ellipsis characters",
        "typo.hyphens.normalize" => "Special hyphens",
        "typo.en-dash.to-hyphen" => "En dashes",
        "typo.em-dash.to-comma" => "Em dashes",
        "typo.fullwidth.normalize" => "Full-width punctuation",
        "typo.cjk-punctuation.normalize" => "CJK punctuation",
        "typo.detokenizer.normalize" => "Tokenizer spacing artifacts",
        "markers.chat-tokens" | "markers.chat-tokens.strip" => "Chat-template tokens",
        "markers.chat-tokens.pattern" => "Unrecognized chat tokens",
        "markers.citation-artifacts" => "Citation artifacts",
        "markers.citation-brackets" | "markers.citation-brackets.strip" => "Citation markers",
        "markers.private-use-citations" | "markers.private-use-citations.strip" => {
            "Private-use citation markers"
        }
        "markers.turn-citations" | "markers.turn-citations.strip" => "Citation identifiers",
        "markers.gemini-citations" | "markers.gemini-citations.strip" => {
            "Gemini grounding citations"
        }
        "markers.c2pa-text-manifest" => "Invisible C2PA text manifests",
        "markers.c2pa-structured-manifest" | "markers.c2pa-structured-manifest.strip" => {
            "C2PA structured-text manifests"
        }
        "markers.ai-tracking-urls" | "markers.ai-tracking-urls.strip" => "AI tracking parameters",
        "markers.legacy-citations.strip" => "Legacy citation markers",
        "markers.claude-prompt-fingerprint" => "Claude Code prompt fingerprints",
        "markers.agent-trailers" | "markers.agent-trailer-lines" => "AI attribution trailers",
        "markers.tool-calls" => "Tool-call scaffolding",
        "markers.reasoning-block" | "markers.reasoning-block.strip" | "markers.reasoning-trace" => {
            "Reasoning / thinking tags"
        }
        "markers.model-identifiers" => "Model identifiers",
        "markers.chat-ui-disclaimer" | "markers.chat-ui-disclaimer.strip" => "Chat UI disclaimers",
        "markers.chat-ui-residue" => "Chat interface residue",
        "markers.html-tags" => "Raw HTML tags",
        "container.pdf-info-metadata" => "PDF document information",
        "container.pdf-xmp-metadata" => "PDF XMP metadata",
        "container.pdf-embedded-image" => "Embedded image provenance",
        "container.pdf-undecodable-text" => "Text without a Unicode map",
        "container.pdf-no-extractable-text" => "Scanned or image-only pages",
        "container.pdf-signature" => "Digital signature",
        "container.docx-generator-metadata" => "DOCX generator metadata",
        "container.docx-ai-custom-props" => "DOCX AI custom properties",
        "container.c2pa-manifest" => "C2PA Content Credentials",
        _ => {
            let mut parts: Vec<&str> = rule_id.split('.').skip(1).collect();
            if parts.last().is_some_and(|part| {
                matches!(
                    *part,
                    "strip" | "flag" | "normalize" | "repair" | "decode" | "expand"
                )
            }) {
                parts.pop();
            }
            if parts.is_empty() {
                return rule_id.replace(['-', '_', '.'], " ");
            }
            let mut label = parts.join(" ").replace(['-', '_'], " ");
            if let Some(first) = label.chars().next() {
                let uppercase = first.to_uppercase().to_string();
                label.replace_range(..first.len_utf8(), &uppercase);
            }
            return label;
        }
    };
    known.to_string()
}

/// Make invisible / control Unicode characters visibly annotated for diff previews.
pub fn visualize_invisibles(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\u{200B}' => out.push_str("[ZWSP]"),
            '\u{200C}' => out.push_str("[ZWNJ]"),
            '\u{200D}' => out.push_str("[ZWJ]"),
            '\u{200E}' => out.push_str("[LRM]"),
            '\u{200F}' => out.push_str("[RLM]"),
            '\u{202F}' => out.push_str("[NNBSP]"),
            '\u{00A0}' => out.push_str("[NBSP]"),
            '\u{FEFF}' => out.push_str("[BOM]"),
            '\u{2060}' => out.push_str("[WJ]"),
            '\u{00AD}' => out.push_str("[SHY]"),
            '\u{2061}'..='\u{2064}' => out.push_str(&format!("[U+{:04X}]", ch as u32)),
            '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}' => {
                out.push_str(&format!("[BIDI U+{:04X}]", ch as u32));
            }
            '\u{E0000}'..='\u{E007F}' => out.push_str(&format!("[TAG U+{:04X}]", ch as u32)),
            '\u{FE00}'..='\u{FE0F}' => out.push_str(&format!("[VS U+{:04X}]", ch as u32)),
            '\u{3164}' | '\u{FFA0}' | '\u{2800}' => {
                out.push_str(&format!("[FILL U+{:04X}]", ch as u32));
            }
            _ => out.push(ch),
        }
    }
    out
}

/// Truncate a string cleanly on char boundaries to keep diff cards readable.
fn clip_around(text: &str, focus_start: usize, focus_end: usize, max_chars: usize) -> String {
    let char_count = text.chars().count();
    if char_count <= max_chars {
        return text.to_string();
    }
    let prefix_chars = text[..focus_start.min(text.len())].chars().count();
    let focus_chars = text[focus_start.min(text.len())..focus_end.min(text.len())]
        .chars()
        .count();
    let context = max_chars.saturating_sub(focus_chars.min(max_chars / 2)) / 2;
    let start_char = prefix_chars.saturating_sub(context);
    let end_char = (start_char + max_chars).min(char_count);
    let mut out = String::new();
    if start_char > 0 {
        out.push('…');
    }
    for c in text.chars().skip(start_char).take(end_char - start_char) {
        out.push(c);
    }
    if end_char < char_count {
        out.push('…');
    }
    out
}

/// Resolve overlapping edits identically to `cleanup_core::pipeline::clean`.
fn resolve_edits(findings: &[cleanup_core::Finding]) -> Vec<Edit> {
    let mut edits: Vec<Edit> = findings
        .iter()
        .filter_map(|f| {
            f.replacement
                .as_ref()
                .filter(|rep| !rep.contains(['\n', '\r']))
                .map(|rep| Edit {
                    span_index: f.span_index,
                    range: f.range.clone(),
                    replacement: rep.clone(),
                    rule_id: f.rule_id.clone(),
                })
        })
        .collect();
    edits.sort_by(|a, b| {
        a.span_index
            .cmp(&b.span_index)
            .then(a.range.start.cmp(&b.range.start))
            .then(b.range.end.cmp(&a.range.end))
    });
    let mut resolved: Vec<Edit> = Vec::new();
    for e in edits {
        if let Some(last) = resolved.last()
            && last.span_index == e.span_index
            && e.range.start < last.range.end
        {
            continue;
        }
        resolved.push(e);
    }
    resolved
}

fn build_diff_rows(
    doc: &Document,
    resolved: &[Edit],
    format_id: FormatId,
    max_rows: usize,
) -> Vec<DiffRow> {
    let mut by_span: BTreeMap<usize, Vec<&Edit>> = BTreeMap::new();
    for e in resolved {
        by_span.entry(e.span_index).or_default().push(e);
    }

    let unit = match format_id {
        FormatId::Docx => "Paragraph",
        FormatId::Pdf => "Text run",
        FormatId::Html => "Node",
        _ => "Block",
    };

    let mut rows = Vec::new();
    for (span_idx, edits) in by_span {
        if rows.len() >= max_rows {
            break;
        }
        let Some(span) = doc.spans.get(span_idx) else {
            continue;
        };
        let splice_edits: Vec<(std::ops::Range<usize>, String)> = edits
            .iter()
            .map(|e| (e.range.clone(), e.replacement.clone()))
            .collect();
        let Ok(after_bytes) = cleanup_core::splice(span.text.as_bytes(), &splice_edits) else {
            continue;
        };
        let after_full = String::from_utf8_lossy(&after_bytes).into_owned();

        let first_start = edits.first().map(|e| e.range.start).unwrap_or(0);
        let last_end = edits
            .last()
            .map(|e| e.range.end)
            .unwrap_or(span.text.len());
        let len_delta = after_full.len() as isize - span.text.len() as isize;
        let after_end = (last_end as isize + len_delta).clamp(0, after_full.len() as isize) as usize;

        let before_clip = clip_around(&span.text, first_start, last_end, 180);
        let after_clip = clip_around(&after_full, first_start, after_end, 180);

        let before_vis = visualize_invisibles(&before_clip);
        let after_vis = if after_clip.trim().is_empty() {
            "(removed)".to_string()
        } else {
            visualize_invisibles(&after_clip)
        };

        let mut unique_rules: Vec<String> = Vec::new();
        for e in &edits {
            let label = friendly_rule_name(&e.rule_id);
            if !unique_rules.contains(&label) {
                unique_rules.push(label);
            }
        }
        let rule_label = if unique_rules.len() <= 2 {
            unique_rules.join(", ")
        } else {
            format!("{}, +{} more", unique_rules[0], unique_rules.len() - 1)
        };
        let category = edits
            .first()
            .map(|e| ScanCategory::from_rule_id(&e.rule_id))
            .unwrap_or(ScanCategory::Other);

        rows.push(DiffRow {
            location: format!("{unit} #{}", span_idx + 1),
            rule_label,
            category,
            before: before_vis,
            after: after_vis,
            is_metadata: false,
        });
    }
    rows
}

/// Wrapper around `cleanup_rules::markers::ReasoningBlockRule` that strips leaked
/// `<thinking>…</thinking>` / `<think>…</think>` blocks at `CleanupLevel::Aggressive`
/// while preserving upstream `cleanup-rules` flag-only behavior at Light/Standard.
struct AggressiveReasoningStripRule;

impl cleanup_core::Rule for AggressiveReasoningStripRule {
    fn id(&self) -> &str {
        "markers.reasoning-block.strip"
    }

    fn min_level(&self) -> CleanupLevel {
        CleanupLevel::Aggressive
    }

    fn detect(
        &self,
        span_index: usize,
        span: &cleanup_core::ProseSpan,
        cx: &Ctx,
    ) -> Vec<cleanup_core::Finding> {
        cleanup_rules::markers::ReasoningBlockRule
            .detect(span_index, span, cx)
            .into_iter()
            .map(|mut f| {
                f.rule_id = self.id().to_string();
                f.replacement = Some(String::new());
                f
            })
            .collect()
    }
}

fn build_rules(opts: &CleanOptions) -> Vec<Box<dyn cleanup_core::Rule>> {
    let mut rules = match &opts.custom_pack {
        Some(loaded) => rules_with_packs(std::slice::from_ref(&loaded.pack)),
        None => builtin_rules(),
    };
    if opts.level.includes(CleanupLevel::Aggressive) {
        rules.push(Box::new(AggressiveReasoningStripRule));
    }
    rules
}

/// Inspect a file WITHOUT modifying anything on disk. Returns category badge counts,
/// exact before/after diff rows, and an itemized text summary.
pub fn scan_file(path: &Path, opts: &CleanOptions) -> FileScanResult {
    let display_name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("unknown")
        .to_string();

    let run = (|| -> anyhow::Result<FileScanResult> {
        let fmt = formatter_for_path(path)?;
        let bytes = std::fs::read(path)?;
        let doc = fmt.parse(&bytes)?;
        let rules = build_rules(opts);
        let mut cx = Ctx::new(opts.level).with_dewatermark(opts.dewatermark);
        cx.dry_run = true;

        let (cleaned_bytes, report) = clean(fmt.as_ref(), &doc, &rules, &cx)?;
        let resolved = resolve_edits(&report.findings);

        let mut counts = CategoryCounts::default();
        for (rule, n) in &report.applied_by_rule {
            counts.add_applied(ScanCategory::from_rule_id(rule), *n);
        }
        for (rule, n) in &report.flagged_by_rule {
            let cat = ScanCategory::from_rule_id(rule);
            if cat == ScanCategory::XmlChatTags {
                counts.xml_chat_tags += n;
            }
        }
        counts.total_flagged += report.flags.len();

        let mut diffs = build_diff_rows(&doc, &resolved, fmt.id(), 200);

        // Container metadata findings from cleanup-core/formats.
        let mut summary = String::new();
        if report.applied_by_rule.is_empty()
            && report.flags.is_empty()
            && report.container.is_empty()
        {
            summary.push_str(
                "No AI fingerprints detected by the built-in/custom rules at this level.\n",
            );
        } else {
            if !report.applied_by_rule.is_empty() {
                summary.push_str("Will remove / normalize:\n\n");
                for (rule, n) in &report.applied_by_rule {
                    summary.push_str(&format!("  {n:>3} ×  {}\n", friendly_rule_name(rule)));
                }
            }
            if !report.flagged_by_rule.is_empty() {
                summary.push_str("\nFlagged for review (left unchanged):\n\n");
                for (rule, n) in &report.flagged_by_rule {
                    summary.push_str(&format!("  {n:>3} ×  {}\n", friendly_rule_name(rule)));
                }
            }
            if !report.container.is_empty() {
                summary.push_str("\nContainer metadata findings:\n\n");
                for c in &report.container {
                    let will_scrub = c.scrubbable
                        && (opts.level.includes(CleanupLevel::Aggressive) || opts.strip_metadata);
                    summary.push_str(&format!(
                        "  {} {}\n",
                        if will_scrub { "✓" } else { "•" },
                        c.message
                    ));
                }
            }
        }

        // Track container metadata in badge counts & diff rows (deduplicating against docx_meta).
        let mut seen_meta_keys: std::collections::BTreeSet<String> =
            std::collections::BTreeSet::new();
        for c in &report.container {
            let will_scrub = c.scrubbable
                && (opts.level.includes(CleanupLevel::Aggressive) || opts.strip_metadata);
            if will_scrub {
                counts.add_applied(ScanCategory::Metadata, 1);
            } else {
                counts.add_metadata_flagged(1);
            }
            if let Some((part, rest)) = c.message.split_once(" <")
                && let Some((field, _)) = rest.split_once('>')
            {
                seen_meta_keys.insert(format!("{part}::{field}"));
            }
            diffs.push(DiffRow {
                location: "Container".to_string(),
                rule_label: friendly_rule_name(&c.rule_id),
                category: ScanCategory::Metadata,
                before: c.message.clone(),
                after: if will_scrub {
                    "(scrubbed)".to_string()
                } else {
                    "(report only)".to_string()
                },
                is_metadata: true,
            });
        }

        // Additional DOCX author/property metadata inspection (only fields not already listed).
        if fmt.id() == FormatId::Docx {
            let author_fields = inspect_docx_author_metadata(&bytes);
            let extra_fields: Vec<_> = author_fields
                .into_iter()
                .filter(|mf| !seen_meta_keys.contains(&format!("{}::{}", mf.part, mf.field)))
                .collect();
            if !extra_fields.is_empty() {
                summary.push_str("\nDOCX author / document properties:\n\n");
                for mf in &extra_fields {
                    let status = if opts.strip_metadata {
                        counts.add_applied(ScanCategory::Metadata, 1);
                        "will clear"
                    } else {
                        counts.add_metadata_flagged(1);
                        "kept (toggle off)"
                    };
                    summary.push_str(&format!(
                        "  • {} <{}> = {:?} ({status})\n",
                        mf.part, mf.field, mf.value
                    ));
                    diffs.push(DiffRow {
                        location: mf.part.to_string(),
                        rule_label: format!("DOCX <{}>", mf.field),
                        category: ScanCategory::Metadata,
                        before: mf.value.clone(),
                        after: if opts.strip_metadata {
                            "(cleared)".to_string()
                        } else {
                            mf.value.clone()
                        },
                        is_metadata: true,
                    });
                }
            }
        }

        if opts.dewatermark && !doc.spans.is_empty() {
            let before_prose: String = doc
                .spans
                .iter()
                .map(|s| s.text.as_str())
                .collect::<Vec<_>>()
                .join("\n");
            if let Ok(after_doc) = fmt.parse(&cleaned_bytes) {
                let after_prose: String = after_doc
                    .spans
                    .iter()
                    .map(|s| s.text.as_str())
                    .collect::<Vec<_>>()
                    .join("\n");
                let m = measure_disruption(&before_prose, &after_prose);
                if m.windows_total > 0 {
                    summary.push_str(&format!(
                        "\nWatermark disruption: {}/{} 5-gram windows invalidated ({:.1}%), bigram divergence {:.1}%.\n",
                        m.windows_broken,
                        m.windows_total,
                        m.window_disruption_rate * 100.0,
                        m.bigram_divergence * 100.0
                    ));
                }
            }
        }

        Ok(FileScanResult {
            display_name: display_name.clone(),
            counts,
            diffs,
            summary_text: summary,
            error: None,
        })
    })();

    run.unwrap_or_else(|e| FileScanResult {
        display_name,
        counts: CategoryCounts::default(),
        diffs: Vec::new(),
        summary_text: format!("Error scanning file: {e}"),
        error: Some(e.to_string()),
    })
}

/// Clean a file in memory, applying optional metadata stripping and format conversion.
pub fn clean_file_to_outcome(path: &Path, opts: &CleanOptions) -> anyhow::Result<CleanFileOutcome> {
    let fmt = formatter_for_path(path)?;
    let bytes = std::fs::read(path)?;
    let doc = fmt.parse(&bytes)?;
    let rules = build_rules(opts);
    let cx = Ctx::new(opts.level).with_dewatermark(opts.dewatermark);
    let (mut output_bytes, report) = clean(fmt.as_ref(), &doc, &rules, &cx)?;

    let mut changed = report.changed;

    // If user enabled "Strip metadata" on a level below Aggressive, still run core container scrub.
    if opts.strip_metadata
        && !opts.level.includes(CleanupLevel::Aggressive)
        && report.container.iter().any(|c| c.scrubbable)
        && let Some(scrubbed) = fmt.scrub_container(&doc, &output_bytes)
    {
        output_bytes = scrubbed;
        changed = true;
    }

    // If user explicitly turned OFF metadata scrubbing at Aggressive, re-render prose without scrub.
    if !opts.strip_metadata
        && opts.level.includes(CleanupLevel::Aggressive)
        && report.container.iter().any(|c| c.applied)
    {
        let resolved = resolve_edits(&report.findings);
        output_bytes = fmt.render(&doc, &cleanup_core::EditSet { edits: resolved })?;
        changed = report.edits_applied > 0;
    }

    // If user enabled "Strip .docx metadata/author properties", clear standard author fields too.
    if opts.strip_metadata
        && fmt.id() == FormatId::Docx
        && let Some(stripped) = strip_docx_author_metadata(&output_bytes)
    {
        output_bytes = stripped;
        changed = true;
    }

    let src_ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("txt")
        .to_ascii_lowercase();
    let target = opts.target.filter(|t| !t.is_same_as(fmt.id()));

    let (final_bytes, assets, out_ext) = if let Some(t) = target {
        let converted = cleanup_convert::convert_document(
            fmt.id(),
            &output_bytes,
            t,
            &cleanup_convert::ConvertOptions {
                level: opts.level,
                ..cleanup_convert::ConvertOptions::default()
            },
        )?;
        changed = true;
        (converted.bytes, converted.assets, t.ext().to_string())
    } else {
        (output_bytes, Vec::new(), src_ext)
    };

    let dest = if opts.overwrite && target.is_none() {
        path.to_path_buf()
    } else {
        cleaned_sibling_path(path, &out_ext)
    };

    Ok(CleanFileOutcome {
        dest,
        out_ext,
        changed,
        bytes: final_bytes,
        assets,
    })
}

/// Write a cleaned outcome atomically to `dest` (reconciling its extension).
pub fn write_outcome(outcome: &CleanFileOutcome, custom_dest: Option<&Path>) -> anyhow::Result<PathBuf> {
    let dest = match custom_dest {
        Some(chosen) => ensure_output_extension(chosen, &outcome.out_ext),
        None => outcome.dest.clone(),
    };
    if let Some(parent) = dest.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    cleanup_convert::write_assets(&dest, &outcome.assets)?;
    let dir = dest
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let name = dest
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("output");
    let tmp = dir.join(format!(".{name}.aiclean.tmp"));
    std::fs::write(&tmp, &outcome.bytes)?;
    std::fs::rename(&tmp, &dest)?;
    Ok(dest)
}

/// Build the live active rules list text (mirrors `aiclean rules --level ...`).
pub fn rules_summary_text(level: CleanupLevel, custom_pack: Option<&LoadedPack>) -> String {
    let rules = match custom_pack {
        Some(loaded) => rules_with_packs(std::slice::from_ref(&loaded.pack)),
        None => builtin_rules(),
    };
    let mut out = format!(
        "Active rules at level: {} ([x] active, [ ] higher level, [*] opt-in dewatermark)\n\n",
        level
    );
    for r in &rules {
        let mark = if r.id() == "watermark.ngram-disrupt" {
            '*'
        } else if level.includes(r.min_level()) {
            'x'
        } else {
            ' '
        };
        let note = if r.id() == "watermark.ngram-disrupt" {
            " (opt-in)"
        } else {
            ""
        };
        out.push_str(&format!(
            "  [{mark}] {:38} min={}{note}\n",
            r.id(),
            r.min_level()
        ));
    }
    out
}

/// Build the live provider-coverage text (mirrors `aiclean coverage`).
pub fn coverage_summary_text() -> String {
    let mut out = format!(
        "AI fingerprint coverage (catalogue reviewed {})\n\n",
        CATALOG_REVIEWED
    );
    for family in coverage() {
        out.push_str(&format!("{} — {}\n", family.id, family.provider));
        out.push_str(&format!("  Models: {}\n", family.models));
        out.push_str(&format!("  Rules:  {}\n\n", family.rules));
    }
    out.push_str("Out of scope (cannot be certified offline):\n\n");
    for item in OUT_OF_SCOPE {
        out.push_str(&format!("  • {} [{}]\n    {}\n\n", item.technique, item.owner, item.why));
    }
    out
}

/// Return a human-readable format name for a path.
pub fn format_label_for_path(path: &Path) -> &'static str {
    match format_for_path(path) {
        Some(FormatId::Docx) => "DOCX",
        Some(FormatId::Markdown) => "Markdown",
        Some(FormatId::PlainText) => "Text",
        Some(FormatId::Html) => "HTML",
        Some(FormatId::Pdf) => "PDF",
        Some(FormatId::Image) => "Image",
        None => "Unsupported",
    }
}

/// Ensure a format-conversion `Target` is parsed from UI combo index.
pub fn target_from_idx(n: i32) -> Option<Target> {
    match n {
        1 => Some(Target::Markdown),
        2 => Some(Target::Text),
        3 => Some(Target::Docx),
        4 => Some(Target::Pdf),
        _ => None,
    }
}

/// Open a folder in the OS native file explorer (safe, no shell interpolation).
pub fn open_folder_in_explorer(path: &Path) -> anyhow::Result<()> {
    let dir = if path.is_dir() {
        path.to_path_buf()
    } else {
        path.parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."))
    };
    #[cfg(target_os = "windows")]
    {
        std::process::Command::new("explorer.exe")
            .arg(&dir)
            .spawn()?;
    }
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open").arg(&dir).spawn()?;
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        std::process::Command::new("xdg-open").arg(&dir).spawn()?;
    }
    Ok(())
}

/// Helper to create a minimal valid test `.docx` byte buffer for unit/integration tests.
#[cfg(test)]
pub fn make_test_docx(body_xml_inner: &str, core_xml: &str, app_xml: &str) -> Vec<u8> {
    use std::io::{Cursor, Write};
    use zip::ZipWriter;
    use zip::write::SimpleFileOptions;

    let doc_xml = format!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
  <w:body>{body_xml_inner}</w:body>
</w:document>"#
    );
    let content_types = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
  <Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>
  <Default Extension="xml" ContentType="application/xml"/>
  <Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/>
  <Override PartName="/docProps/core.xml" ContentType="application/vnd.openxmlformats-package.core-properties+xml"/>
  <Override PartName="/docProps/app.xml" ContentType="application/vnd.openxmlformats-officedocument.extended-properties+xml"/>
</Types>"#;
    let rels = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="word/document.xml"/>
  <Relationship Id="rId2" Type="http://schemas.openxmlformats.org/package/2006/relationships/metadata/core-properties" Target="docProps/core.xml"/>
  <Relationship Id="rId3" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/extended-properties" Target="docProps/app.xml"/>
</Relationships>"#;

    let mut buf = Vec::new();
    {
        let mut w = ZipWriter::new(Cursor::new(&mut buf));
        let opts = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
        for (name, content) in [
            ("[Content_Types].xml", content_types),
            ("_rels/.rels", rels),
            ("word/document.xml", doc_xml.as_str()),
            ("docProps/core.xml", core_xml),
            ("docProps/app.xml", app_xml),
        ] {
            w.start_file(name, opts).unwrap();
            w.write_all(content.as_bytes()).unwrap();
        }
        w.finish().unwrap();
    }
    buf
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Cursor, Read};
    use zip::ZipArchive;

    fn read_zip_part(bytes: &[u8], name: &str) -> String {
        let mut archive = ZipArchive::new(Cursor::new(bytes)).unwrap();
        let mut file = archive.by_name(name).unwrap();
        let mut s = String::new();
        file.read_to_string(&mut s).unwrap();
        s
    }

    #[test]
    fn visualize_invisibles_annotates_zero_width_space() {
        let vis = visualize_invisibles("Hello\u{200B}world\u{202F}!");
        assert_eq!(vis, "Hello[ZWSP]world[NNBSP]!");
    }

    #[test]
    fn scan_and_clean_docx_strips_tags_zwsp_emdash_and_metadata_preserving_formatting() {
        let body = r#"<w:p><w:r><w:rPr><w:b/></w:rPr><w:t>&lt;thinking&gt;internal chain of thought&lt;/thinking&gt;</w:t></w:r></w:p>
<w:p><w:r><w:rPr><w:i/></w:rPr><w:t xml:space="preserve">Hello&#x200B;world — tested cleanly.</w:t></w:r></w:p>"#;
        let core = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<cp:coreProperties xmlns:cp="http://schemas.openxmlformats.org/package/2006/metadata/core-properties" xmlns:dc="http://purl.org/dc/elements/1.1/">
  <dc:title>Sample AI Draft</dc:title>
  <dc:creator>python-docx</dc:creator>
  <cp:lastModifiedBy>Jane Doe</cp:lastModifiedBy>
  <dc:description>Generated by ChatGPT</dc:description>
</cp:coreProperties>"#;
        let app = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Properties xmlns="http://schemas.openxmlformats.org/officeDocument/2006/extended-properties">
  <Application>ChatGPT</Application>
  <Company>Acme Corp</Company>
</Properties>"#;

        let docx_bytes = make_test_docx(body, core, app);
        let dir = std::env::temp_dir().join(format!(
            "aiclean-gui-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let input_path = dir.join("sample_ai.docx");
        std::fs::write(&input_path, &docx_bytes).unwrap();

        let opts = CleanOptions {
            level: CleanupLevel::Aggressive,
            strip_metadata: true,
            ..CleanOptions::default()
        };

        // 1. Scan without modifying.
        let scan = scan_file(&input_path, &opts);
        assert!(scan.error.is_none(), "{:?}", scan.error);
        assert!(scan.counts.invisible_unicode >= 1, "{:?}", scan.counts);
        assert!(scan.counts.ai_typography >= 1, "{:?}", scan.counts);
        assert!(scan.counts.metadata >= 1, "{:?}", scan.counts);
        assert!(
            scan.diffs.iter().any(|d| d.before.contains("[ZWSP]")),
            "expected [ZWSP] in diff preview: {:?}",
            scan.diffs
        );
        assert!(
            scan.counts.xml_chat_tags >= 1 || scan.diffs.iter().any(|d| d.before.contains("<thinking>")),
            "expected reasoning/thinking tag to be detected: counts={:?} diffs={:?} summary={}",
            scan.counts,
            scan.diffs,
            scan.summary_text
        );

        // 2. Clean and write sibling file.
        let outcome = clean_file_to_outcome(&input_path, &opts).unwrap();
        assert!(outcome.changed);
        let out_path = write_outcome(&outcome, None).unwrap();
        assert_eq!(out_path, dir.join("sample_ai.cleaned.docx"));

        let cleaned_bytes = std::fs::read(&out_path).unwrap();
        let doc_xml = read_zip_part(&cleaned_bytes, "word/document.xml");
        let core_xml = read_zip_part(&cleaned_bytes, "docProps/core.xml");
        let app_xml = read_zip_part(&cleaned_bytes, "docProps/app.xml");

        // Formatting runs preserved.
        assert!(doc_xml.contains("<w:b/>"), "{doc_xml}");
        assert!(doc_xml.contains("<w:i/>"), "{doc_xml}");
        // <thinking> tag block stripped at Aggressive.
        assert!(
            !doc_xml.contains("thinking") && !doc_xml.contains("internal chain of thought"),
            "{doc_xml}"
        );
        // ZWSP & em-dash removed/normalized.
        assert!(!doc_xml.contains('\u{200B}') && !doc_xml.contains("&#x200B;"), "{doc_xml}");
        assert!(!doc_xml.contains('—'), "{doc_xml}");
        // Metadata stripped.
        assert!(core_xml.contains("<dc:creator></dc:creator>"), "{core_xml}");
        assert!(core_xml.contains("<dc:title></dc:title>"), "{core_xml}");
        assert!(core_xml.contains("<cp:lastModifiedBy></cp:lastModifiedBy>"), "{core_xml}");
        assert!(core_xml.contains("<dc:description></dc:description>"), "{core_xml}");
        assert!(app_xml.contains("<Application></Application>"), "{app_xml}");
        assert!(app_xml.contains("<Company></Company>"), "{app_xml}");

        // Original untouched.
        assert_eq!(std::fs::read(&input_path).unwrap(), docx_bytes);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn custom_yaml_pack_loads_and_applies() {
        let dir = std::env::temp_dir().join(format!(
            "aiclean-pack-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let pack_path = dir.join("custom.yaml");
        std::fs::write(
            &pack_path,
            r#"schema_version: 1
pack:
  id: custom.test
  version: 0.1.0
  title: Custom Test Pack
rules:
  - id: custom.replace-demo
    description: Replace secret marker
    category: lexical
    level: light
    action: replace
    terms: ["__AI_DRAFT__"]
    replacement: ""
"#,
        )
        .unwrap();
        let doc_path = dir.join("draft.txt");
        std::fs::write(&doc_path, "Hello __AI_DRAFT__ world").unwrap();

        let pack = load_custom_pack(&pack_path).unwrap();
        assert_eq!(pack.rule_count, 1);
        let opts = CleanOptions {
            level: CleanupLevel::Standard,
            custom_pack: Some(pack),
            ..CleanOptions::default()
        };
        let outcome = clean_file_to_outcome(&doc_path, &opts).unwrap();
        let text = String::from_utf8(outcome.bytes).unwrap();
        assert!(!text.contains("__AI_DRAFT__"), "{text}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn discover_supported_files_skips_cleaned_outputs() {
        let dir = std::env::temp_dir().join(format!(
            "aiclean-discover-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("a.md"), "hello").unwrap();
        std::fs::write(dir.join("a.cleaned.md"), "hello").unwrap();
        std::fs::write(dir.join("sub/b.txt"), "world").unwrap();
        std::fs::write(dir.join("ignore.exe"), "bin").unwrap();

        let files = discover_supported_files(&dir);
        assert_eq!(files.len(), 2, "{files:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
