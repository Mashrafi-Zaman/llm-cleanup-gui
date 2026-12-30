//! LLM Cleanup by Olib AI (`aiclean-gui`) — native desktop app over
//! `cleanup-core`, `cleanup-formats`, `cleanup-rules`, and `cleanup-convert`.
//!
//! Features:
//! - Drag-and-drop (via Slint's winit backend) AND native Windows file/folder pickers (`rfd`)
//! - Single File Mode and Batch Folder Mode (`.docx`, `.md`, `.txt`, `.html`, `.pdf`, images)
//! - Cleanup Level selector (Light / Standard / Aggressive) with live core rule counts
//! - Optional custom YAML/JSON rule pack (`--pack`) loader
//! - Toggles for stripping `.docx` metadata/author properties, overwrite vs. `.cleaned.<ext>`,
//!   and opt-in 5-gram dewatermarking
//! - Interactive Scan / Preview Diff (non-destructive) with category badges and side-by-side
//!   Before / After diff viewer (with invisible Unicode visualized as `[ZWSP]`, `[NNBSP]`, …)
//! - Clean & Save with background progress bar and Open Output Folder button
//! - Live Active Rules & Provider Coverage viewer

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod docx_meta;
mod engine;

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::mpsc::{self, Sender};
use std::time::Duration;

use cleanup_core::CleanupLevel;
use engine::{
    CategoryCounts, CleanOptions, FileScanResult, LoadedPack, SUPPORTED_EXTENSIONS,
    clean_file_to_outcome, coverage_summary_text, discover_supported_files, format_label_for_path,
    is_supported_file, level_descriptions, load_custom_pack, open_folder_in_explorer,
    rules_summary_text, scan_file, target_from_idx, write_outcome,
};
use slint::{ComponentHandle, ModelRc, VecModel};

slint::include_modules!();

/// User-visible application name.
pub const APP_NAME: &str = "LLM Cleanup by Olib AI";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AppMode {
    SingleFile,
    BatchFolder,
}

enum WorkerMsg {
    Progress {
        fraction: f32,
        status: String,
    },
    ScanDone {
        results: Vec<FileScanResult>,
    },
    CleanDone {
        total_files: usize,
        saved: usize,
        skipped: usize,
        failed: Vec<String>,
        last_dir: Option<PathBuf>,
        last_saved_path: Option<PathBuf>,
    },
}

struct AppState {
    mode: AppMode,
    single_file: Option<PathBuf>,
    batch_folder: Option<PathBuf>,
    batch_files: Vec<PathBuf>,
    level: CleanupLevel,
    strip_metadata: bool,
    overwrite: bool,
    dewatermark: bool,
    target_idx: i32,
    custom_pack: Option<LoadedPack>,
    scan_results: Vec<FileScanResult>,
    selected_batch_idx: usize,
    last_output_dir: Option<PathBuf>,
    is_busy: bool,
    worker_tx: Sender<WorkerMsg>,
}

impl AppState {
    fn new(worker_tx: Sender<WorkerMsg>) -> Self {
        Self {
            mode: AppMode::SingleFile,
            single_file: None,
            batch_folder: None,
            batch_files: Vec::new(),
            level: CleanupLevel::Standard,
            strip_metadata: true,
            overwrite: false,
            dewatermark: false,
            target_idx: 0,
            custom_pack: None,
            scan_results: Vec::new(),
            selected_batch_idx: 0,
            last_output_dir: None,
            is_busy: false,
            worker_tx,
        }
    }
}

impl AppState {
    fn options(&self) -> CleanOptions {
        CleanOptions {
            level: self.level,
            dewatermark: self.dewatermark,
            strip_metadata: self.strip_metadata,
            overwrite: self.overwrite,
            custom_pack: self.custom_pack.clone(),
            target: if self.mode == AppMode::SingleFile {
                target_from_idx(self.target_idx)
            } else {
                None
            },
        }
    }

    fn active_paths(&self) -> Vec<PathBuf> {
        match self.mode {
            AppMode::SingleFile => self.single_file.iter().cloned().collect(),
            AppMode::BatchFolder => self.batch_files.clone(),
        }
    }

    fn has_input(&self) -> bool {
        match self.mode {
            AppMode::SingleFile => self.single_file.is_some(),
            AppMode::BatchFolder => !self.batch_files.is_empty(),
        }
    }
}

fn level_from_i32(n: i32) -> CleanupLevel {
    match n {
        0 => CleanupLevel::Light,
        2 => CleanupLevel::Aggressive,
        _ => CleanupLevel::Standard,
    }
}

fn level_to_i32(l: CleanupLevel) -> i32 {
    match l {
        CleanupLevel::Light => 0,
        CleanupLevel::Standard => 1,
        CleanupLevel::Aggressive => 2,
    }
}

fn category_kind(cat: engine::ScanCategory) -> i32 {
    match cat {
        engine::ScanCategory::XmlChatTags => 0,
        engine::ScanCategory::InvisibleUnicode => 1,
        engine::ScanCategory::AiTypography => 2,
        engine::ScanCategory::Metadata => 3,
        engine::ScanCategory::Other => 4,
    }
}

fn to_slint_diffs(rows: &[engine::DiffRow]) -> ModelRc<DiffRowData> {
    let data: Vec<DiffRowData> = rows
        .iter()
        .map(|r| DiffRowData {
            location: r.location.clone().into(),
            rule_label: r.rule_label.clone().into(),
            category_label: r.category.label().into(),
            category_kind: category_kind(r.category),
            before_text: r.before.clone().into(),
            after_text: r.after.clone().into(),
            is_metadata: r.is_metadata,
        })
        .collect();
    ModelRc::new(VecModel::from(data))
}

fn main() -> Result<(), slint::PlatformError> {
    // Keep window opaque on macOS (Slint 1.16 defaults to transparent attributes).
    #[cfg(target_os = "macos")]
    slint::BackendSelector::new()
        .with_winit_window_attributes_hook(|attributes| attributes.with_transparent(false))
        .select()?;

    let ui = AppWindow::new()?;
    ui.set_app_version(env!("CARGO_PKG_VERSION").into());
    let _ = APP_NAME;
    register_fonts();

    let descs = level_descriptions();
    ui.set_light_desc(descs[0].clone().into());
    ui.set_standard_desc(descs[1].clone().into());
    ui.set_aggressive_desc(descs[2].clone().into());

    let (worker_tx, worker_rx) = mpsc::channel::<WorkerMsg>();
    let state = Rc::new(RefCell::new(AppState::new(worker_tx)));
    refresh_rules_coverage(&ui, &state.borrow());

    // Poll background worker messages safely on the UI thread.
    let worker_timer = slint::Timer::default();
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        worker_timer.start(
            slint::TimerMode::Repeated,
            Duration::from_millis(35),
            move || {
                while let Ok(msg) = worker_rx.try_recv() {
                    match msg {
                        WorkerMsg::Progress { fraction, status } => {
                            if let Some(ui) = ui_weak.upgrade() {
                                ui.set_progress(fraction);
                                ui.set_status(status.into());
                            }
                        }
                        WorkerMsg::ScanDone { results } => {
                            {
                                let mut s = state.borrow_mut();
                                s.is_busy = false;
                                s.scan_results = results;
                                s.selected_batch_idx = 0;
                            }
                            if let Some(ui) = ui_weak.upgrade() {
                                ui.set_is_busy(false);
                                ui.set_progress(1.0);
                                ui.set_did_scan(true);
                            }
                            display_scan_results(&ui_weak, &state);
                        }
                        WorkerMsg::CleanDone {
                            total_files,
                            saved,
                            skipped,
                            failed,
                            last_dir,
                            last_saved_path,
                        } => {
                            {
                                let mut s = state.borrow_mut();
                                s.is_busy = false;
                                if let Some(ref d) = last_dir {
                                    s.last_output_dir = Some(d.clone());
                                }
                            }
                            if let Some(ui) = ui_weak.upgrade() {
                                ui.set_is_busy(false);
                                ui.set_progress(1.0);
                                ui.set_has_output(last_dir.is_some());
                                if !failed.is_empty() && saved == 0 {
                                    ui.set_has_error(true);
                                    ui.set_status(format!("Failed: {}", failed.join(" | ")).into());
                                } else if total_files == 1 {
                                    if let Some(dest) = last_saved_path {
                                        ui.set_status(
                                            format!("Saved cleaned file to {}", dest.display())
                                                .into(),
                                        );
                                    } else {
                                        ui.set_status("File was already clean.".into());
                                    }
                                } else {
                                    let mut msg = format!("Done · Saved {saved} file(s)");
                                    if skipped > 0 {
                                        msg.push_str(&format!(", {skipped} already clean"));
                                    }
                                    if !failed.is_empty() {
                                        msg.push_str(&format!(", {} failed", failed.len()));
                                    }
                                    ui.set_status(msg.into());
                                }
                            }
                        }
                    }
                }
            },
        );
    }

    // Hook native OS drag-and-drop through Slint's winit backend.
    {
        use slint::winit_030::{EventResult, WinitWindowAccessor, winit};
        let ui_weak = ui.as_weak();
        let state = state.clone();
        ui.window().on_winit_window_event(move |_win, event| {
            match event {
                winit::event::WindowEvent::HoveredFile(_) => {
                    if let Some(ui) = ui_weak.upgrade() {
                        ui.set_is_dragging(true);
                    }
                    EventResult::Propagate
                }
                winit::event::WindowEvent::HoveredFileCancelled => {
                    if let Some(ui) = ui_weak.upgrade() {
                        ui.set_is_dragging(false);
                    }
                    EventResult::Propagate
                }
                winit::event::WindowEvent::DroppedFile(path) => {
                    if let Some(ui) = ui_weak.upgrade() {
                        ui.set_is_dragging(false);
                    }
                    handle_dropped_path(&ui_weak, &state, path.clone());
                    EventResult::PreventDefault
                }
                _ => EventResult::Propagate,
            }
        });
    }

    // Mode toggle (Single File / Batch Folder)
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        ui.on_set_mode(move |m| {
            {
                let mut s = state.borrow_mut();
                if s.is_busy {
                    return;
                }
                s.mode = if m == 1 {
                    AppMode::BatchFolder
                } else {
                    AppMode::SingleFile
                };
                s.scan_results.clear();
                s.selected_batch_idx = 0;
            }
            sync_input_ui(&ui_weak, &state);
            clear_scan_ui(&ui_weak);
        });
    }

    // Browse button / drop card click
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        ui.on_browse(move || {
            let mode = {
                let s = state.borrow();
                if s.is_busy {
                    return;
                }
                s.mode
            };
            match mode {
                AppMode::SingleFile => {
                    if let Some(path) = rfd::FileDialog::new()
                        .add_filter("Documents (.docx, .md, .txt)", &["docx", "md", "txt"])
                        .add_filter("All supported files", SUPPORTED_EXTENSIONS)
                        .pick_file()
                    {
                        {
                            let mut s = state.borrow_mut();
                            s.single_file = Some(path);
                            s.scan_results.clear();
                        }
                        sync_input_ui(&ui_weak, &state);
                        clear_scan_ui(&ui_weak);
                        start_scan(&ui_weak, &state);
                    }
                }
                AppMode::BatchFolder => {
                    if let Some(folder) = rfd::FileDialog::new().pick_folder() {
                        load_batch_folder(&ui_weak, &state, folder);
                    }
                }
            }
        });
    }

    // Cleanup level change
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        ui.on_set_level(move |n| {
            {
                let mut s = state.borrow_mut();
                s.level = level_from_i32(n);
                if let Some(ui) = ui_weak.upgrade() {
                    ui.set_level(level_to_i32(s.level));
                    refresh_rules_coverage(&ui, &s);
                }
            }
            if state.borrow().has_input() && !state.borrow().is_busy {
                start_scan(&ui_weak, &state);
            }
        });
    }

    // Custom YAML/JSON rule pack picker (--pack)
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        ui.on_load_pack(move || {
            if state.borrow().is_busy {
                return;
            }
            let Some(path) = rfd::FileDialog::new()
                .add_filter("Rule packs (.yaml, .yml, .json)", &["yaml", "yml", "json"])
                .pick_file()
            else {
                return;
            };
            apply_pack_path(&ui_weak, &state, path);
        });
    }

    // Clear custom pack
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        ui.on_clear_pack(move || {
            {
                let mut s = state.borrow_mut();
                s.custom_pack = None;
                if let Some(ui) = ui_weak.upgrade() {
                    ui.set_has_pack(false);
                    ui.set_pack_label("None (built-in rules only)".into());
                    ui.set_status("Custom rule pack removed.".into());
                    refresh_rules_coverage(&ui, &s);
                }
            }
            if state.borrow().has_input() && !state.borrow().is_busy {
                start_scan(&ui_weak, &state);
            }
        });
    }

    // Toggles
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        ui.on_set_strip_metadata(move |v| {
            state.borrow_mut().strip_metadata = v;
            if state.borrow().has_input() && !state.borrow().is_busy {
                start_scan(&ui_weak, &state);
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        ui.on_set_overwrite(move |v| {
            state.borrow_mut().overwrite = v;
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_status(if v {
                    "Overwrite enabled · Cleaning will replace original files in place.".into()
                } else {
                    "Safe mode · Cleaned copies will be saved as <filename>.cleaned.<ext>.".into()
                });
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        ui.on_set_dewatermark(move |v| {
            state.borrow_mut().dewatermark = v;
            if let Some(ui) = ui_weak.upgrade() {
                refresh_rules_coverage(&ui, &state.borrow());
            }
            if state.borrow().has_input() && !state.borrow().is_busy {
                start_scan(&ui_weak, &state);
            }
        });
    }

    // Output format conversion selector
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        ui.on_set_target(move |idx| {
            state.borrow_mut().target_idx = idx;
            if state.borrow().has_input() && !state.borrow().is_busy {
                start_scan(&ui_weak, &state);
            }
        });
    }

    // Batch file selector
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        ui.on_select_batch_file(move |idx| {
            let mut s = state.borrow_mut();
            if idx >= 0 && (idx as usize) < s.scan_results.len() {
                s.selected_batch_idx = idx as usize;
                drop(s);
                display_scan_results(&ui_weak, &state);
            }
        });
    }

    // Active tab switcher
    {
        let ui_weak = ui.as_weak();
        ui.on_set_active_tab(move |tab| {
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_active_tab(tab);
            }
        });
    }

    // Scan / Preview Diff button
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        ui.on_scan_preview(move || {
            start_scan(&ui_weak, &state);
        });
    }

    // Clean & Save (single-click export: sibling .cleaned.<ext> or overwrite)
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        ui.on_clean_and_save(move || {
            start_clean(&ui_weak, &state, None);
        });
    }

    // Save As… (single-file custom destination dialog)
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        ui.on_save_as(move || {
            let (file, opts) = {
                let s = state.borrow();
                if s.is_busy || s.mode != AppMode::SingleFile {
                    return;
                }
                let Some(f) = s.single_file.clone() else {
                    return;
                };
                (f, s.options())
            };
            let out_ext = match opts.target {
                Some(t) => t.ext().to_string(),
                None => file
                    .extension()
                    .and_then(|e| e.to_str())
                    .unwrap_or("txt")
                    .to_ascii_lowercase(),
            };
            let suggested = cleanup_core::cleaned_sibling_path(&file, &out_ext)
                .file_name()
                .and_then(|n| n.to_str())
                .map(str::to_string)
                .unwrap_or_else(|| format!("cleaned.{out_ext}"));
            let Some(chosen) = rfd::FileDialog::new()
                .add_filter("Cleaned document", &[out_ext.as_str()])
                .set_file_name(suggested)
                .save_file()
            else {
                return;
            };
            start_clean(&ui_weak, &state, Some(chosen));
        });
    }

    // Open Output Folder
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        ui.on_open_output_folder(move || {
            let dir = state.borrow().last_output_dir.clone();
            if let Some(d) = dir {
                if let Err(e) = open_folder_in_explorer(&d)
                    && let Some(ui) = ui_weak.upgrade()
                {
                    ui.set_status(format!("Could not open folder: {e}").into());
                }
            }
        });
    }

    ui.run()
}

fn handle_dropped_path(
    ui_weak: &slint::Weak<AppWindow>,
    state: &Rc<RefCell<AppState>>,
    path: PathBuf,
) {
    if state.borrow().is_busy {
        return;
    }
    if path.is_dir() {
        load_batch_folder(ui_weak, state, path);
        return;
    }
    // Check if user dropped a YAML rule pack.
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        let lower = ext.to_ascii_lowercase();
        if lower == "yaml" || lower == "yml" {
            apply_pack_path(ui_weak, state, path);
            return;
        }
    }
    if !is_supported_file(&path) {
        if let Some(ui) = ui_weak.upgrade() {
            ui.set_has_error(true);
            ui.set_status(
                format!(
                    "Unsupported file dropped: {} (use .docx, .md, .txt, .html, .pdf, or image)",
                    path.file_name().and_then(|s| s.to_str()).unwrap_or("")
                )
                .into(),
            );
        }
        return;
    }
    {
        let mut s = state.borrow_mut();
        s.mode = AppMode::SingleFile;
        s.single_file = Some(path);
        s.scan_results.clear();
    }
    sync_input_ui(ui_weak, state);
    clear_scan_ui(ui_weak);
    start_scan(ui_weak, state);
}

fn load_batch_folder(
    ui_weak: &slint::Weak<AppWindow>,
    state: &Rc<RefCell<AppState>>,
    folder: PathBuf,
) {
    let files = discover_supported_files(&folder);
    let count = files.len();
    {
        let mut s = state.borrow_mut();
        s.mode = AppMode::BatchFolder;
        s.batch_folder = Some(folder);
        s.batch_files = files;
        s.scan_results.clear();
        s.selected_batch_idx = 0;
    }
    sync_input_ui(ui_weak, state);
    clear_scan_ui(ui_weak);
    if count == 0 {
        if let Some(ui) = ui_weak.upgrade() {
            ui.set_status(
                "No supported files (.docx, .md, .txt, .html, .pdf, images) found in that folder."
                    .into(),
            );
        }
    } else {
        start_scan(ui_weak, state);
    }
}

fn apply_pack_path(
    ui_weak: &slint::Weak<AppWindow>,
    state: &Rc<RefCell<AppState>>,
    path: PathBuf,
) {
    match load_custom_pack(&path) {
        Ok(loaded) => {
            let label = format!("{} ({} rules)", loaded.title, loaded.rule_count);
            {
                let mut s = state.borrow_mut();
                s.custom_pack = Some(loaded);
                if let Some(ui) = ui_weak.upgrade() {
                    ui.set_has_pack(true);
                    ui.set_pack_label(label.into());
                    ui.set_has_error(false);
                    ui.set_status("Custom rule pack loaded.".into());
                    refresh_rules_coverage(&ui, &s);
                }
            }
            if state.borrow().has_input() {
                start_scan(ui_weak, state);
            }
        }
        Err(e) => {
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_has_error(true);
                ui.set_status(format!("Rule pack error: {e}").into());
            }
        }
    }
}

fn sync_input_ui(ui_weak: &slint::Weak<AppWindow>, state: &Rc<RefCell<AppState>>) {
    let Some(ui) = ui_weak.upgrade() else {
        return;
    };
    let s = state.borrow();
    ui.set_mode(match s.mode {
        AppMode::SingleFile => 0,
        AppMode::BatchFolder => 1,
    });
    ui.set_has_input(s.has_input());
    ui.set_can_save(s.has_input());

    match s.mode {
        AppMode::SingleFile => {
            if let Some(path) = &s.single_file {
                let name = path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("Unknown");
                ui.set_input_title(name.into());
                ui.set_input_subtitle(
                    format!("{} · Click or drop to replace", format_label_for_path(path)).into(),
                );
            } else {
                ui.set_input_title("Drop a file or click Browse".into());
                ui.set_input_subtitle(".docx, .md, .txt, .html, .pdf, or image".into());
            }
            ui.set_batch_file_names(ModelRc::default());
        }
        AppMode::BatchFolder => {
            if let Some(folder) = &s.batch_folder {
                let name = folder
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or_else(|| folder.to_str().unwrap_or("Folder"));
                ui.set_input_title(name.into());
                ui.set_input_subtitle(
                    format!("{} supported file(s) found", s.batch_files.len()).into(),
                );
                let names: Vec<slint::SharedString> = s
                    .batch_files
                    .iter()
                    .map(|p| {
                        p.file_name()
                            .and_then(|n| n.to_str())
                            .unwrap_or("file")
                            .into()
                    })
                    .collect();
                ui.set_batch_file_names(ModelRc::new(VecModel::from(names)));
            } else {
                ui.set_input_title("Drop a folder or click Browse".into());
                ui.set_input_subtitle("Scans .docx, .md, .txt & more recursively".into());
                ui.set_batch_file_names(ModelRc::default());
            }
        }
    }
}

fn clear_scan_ui(ui_weak: &slint::Weak<AppWindow>) {
    let Some(ui) = ui_weak.upgrade() else {
        return;
    };
    ui.set_did_scan(false);
    ui.set_has_error(false);
    ui.set_count_xml_tags(0);
    ui.set_count_invisible(0);
    ui.set_count_typography(0);
    ui.set_count_metadata(0);
    ui.set_count_flagged(0);
    ui.set_diff_rows(ModelRc::default());
    ui.set_summary_text("".into());
    ui.set_progress(0.0);
    ui.set_report_subtitle(
        "Drop a .docx, .md, or .txt file (or choose a folder) and click Scan / Preview Diff."
            .into(),
    );
}

fn refresh_rules_coverage(ui: &AppWindow, state: &AppState) {
    let mut text = rules_summary_text(state.level, state.custom_pack.as_ref());
    text.push_str("\n────────────────────────────────────────────\n\n");
    text.push_str(&coverage_summary_text());
    ui.set_rules_coverage_text(text.into());
}

fn start_scan(ui_weak: &slint::Weak<AppWindow>, state: &Rc<RefCell<AppState>>) {
    let (paths, opts, tx) = {
        let mut s = state.borrow_mut();
        if s.is_busy || !s.has_input() {
            return;
        }
        s.is_busy = true;
        (s.active_paths(), s.options(), s.worker_tx.clone())
    };
    if let Some(ui) = ui_weak.upgrade() {
        ui.set_is_busy(true);
        ui.set_has_error(false);
        ui.set_progress(0.0);
        ui.set_status(format!("Scanning {} file(s)…", paths.len()).into());
    }

    let total = paths.len().max(1);
    std::thread::spawn(move || {
        let mut results = Vec::with_capacity(paths.len());
        for (idx, p) in paths.iter().enumerate() {
            let name = p
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("file")
                .to_string();
            let _ = tx.send(WorkerMsg::Progress {
                fraction: idx as f32 / total as f32,
                status: format!("Scanning {}/{}: {name}", idx + 1, total),
            });
            results.push(scan_file(p, &opts));
        }
        let _ = tx.send(WorkerMsg::ScanDone { results });
    });
}

fn display_scan_results(ui_weak: &slint::Weak<AppWindow>, state: &Rc<RefCell<AppState>>) {
    let Some(ui) = ui_weak.upgrade() else {
        return;
    };
    let s = state.borrow();
    if s.scan_results.is_empty() {
        return;
    }

    // Aggregate badge counts across all scanned files in batch mode (or the single file).
    let mut totals = CategoryCounts::default();
    let mut err_count = 0usize;
    for res in &s.scan_results {
        if res.error.is_some() {
            err_count += 1;
        } else {
            totals.merge(&res.counts);
        }
    }

    ui.set_count_xml_tags(totals.xml_chat_tags as i32);
    ui.set_count_invisible(totals.invisible_unicode as i32);
    ui.set_count_typography(totals.ai_typography as i32);
    ui.set_count_metadata(totals.metadata as i32);
    ui.set_count_flagged(totals.total_flagged as i32);

    let sel = s
        .selected_batch_idx
        .min(s.scan_results.len().saturating_sub(1));
    let current = &s.scan_results[sel];
    ui.set_selected_batch_idx(sel as i32);
    ui.set_has_error(current.error.is_some() && s.scan_results.len() == 1);
    ui.set_diff_rows(to_slint_diffs(&current.diffs));
    ui.set_summary_text(current.summary_text.clone().into());

    if s.scan_results.len() == 1 {
        ui.set_report_subtitle(
            format!(
                "{} · {} editable diff row(s) previewed (original untouched)",
                current.display_name,
                current.diffs.len()
            )
            .into(),
        );
        ui.set_status(
            if current.error.is_some() {
                format!("Scan failed for {}.", current.display_name)
            } else {
                format!(
                    "Scan complete · {} change(s) ready, {} flagged for review.",
                    totals.total_applied, totals.total_flagged
                )
            }
            .into(),
        );
    } else {
        ui.set_report_subtitle(
            format!(
                "{} file(s) scanned ({} error(s)) · Showing diff for {}",
                s.scan_results.len(),
                err_count,
                current.display_name
            )
            .into(),
        );
        ui.set_status(
            format!(
                "Batch scan complete · {} file(s), {} total change(s) ready, {} flagged.",
                s.scan_results.len(),
                totals.total_applied,
                totals.total_flagged
            )
            .into(),
        );
    }
    ui.set_progress(0.0);
}

fn start_clean(
    ui_weak: &slint::Weak<AppWindow>,
    state: &Rc<RefCell<AppState>>,
    custom_dest: Option<PathBuf>,
) {
    let (paths, opts, tx) = {
        let mut s = state.borrow_mut();
        if s.is_busy || !s.has_input() {
            return;
        }
        s.is_busy = true;
        (s.active_paths(), s.options(), s.worker_tx.clone())
    };
    if let Some(ui) = ui_weak.upgrade() {
        ui.set_is_busy(true);
        ui.set_has_error(false);
        ui.set_progress(0.0);
        ui.set_status(format!("Cleaning {} file(s)…", paths.len()).into());
    }

    let total_files = paths.len();
    let total = total_files.max(1);
    std::thread::spawn(move || {
        let mut saved = 0usize;
        let mut skipped = 0usize;
        let mut failed: Vec<String> = Vec::new();
        let mut last_dir: Option<PathBuf> = None;
        let mut last_saved_path: Option<PathBuf> = None;

        for (idx, p) in paths.iter().enumerate() {
            let name = p
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("file")
                .to_string();
            let _ = tx.send(WorkerMsg::Progress {
                fraction: idx as f32 / total as f32,
                status: format!("Cleaning {}/{}: {name}", idx + 1, total),
            });

            match clean_file_to_outcome(p, &opts) {
                Ok(outcome) => {
                    let force_write = custom_dest.is_some() || total_files == 1;
                    if !force_write && !outcome.changed {
                        skipped += 1;
                        continue;
                    }
                    let target_dest = if total_files == 1 {
                        custom_dest.as_deref()
                    } else {
                        None
                    };
                    match write_outcome(&outcome, target_dest) {
                        Ok(written) => {
                            saved += 1;
                            last_dir = written
                                .parent()
                                .filter(|par| !par.as_os_str().is_empty())
                                .map(PathBuf::from)
                                .or_else(|| Some(PathBuf::from(".")));
                            last_saved_path = Some(written);
                        }
                        Err(e) => failed.push(format!("{name}: {e}")),
                    }
                }
                Err(e) => failed.push(format!("{name}: {e}")),
            }
        }

        let _ = tx.send(WorkerMsg::CleanDone {
            total_files,
            saved,
            skipped,
            failed,
            last_dir,
            last_saved_path,
        });
    });
}

/// Embed Inter fonts so the app renders crisply on every Windows 11 display.
fn register_fonts() {
    use slint::fontique_08::fontique;
    let mut collection = slint::fontique_08::shared_collection();
    for bytes in [
        include_bytes!("../fonts/Inter-Regular.ttf").as_slice(),
        include_bytes!("../fonts/Inter-SemiBold.ttf").as_slice(),
        include_bytes!("../fonts/Inter-Bold.ttf").as_slice(),
        include_bytes!("../fonts/Inter-ExtraBold.ttf").as_slice(),
    ] {
        let blob = fontique::Blob::new(std::sync::Arc::new(bytes.to_vec()));
        let _ = collection.register_fonts(blob, None);
    }
}

#[cfg(test)]
mod tests {
    use super::APP_NAME;

    #[test]
    fn app_name_matches_brand() {
        assert_eq!(APP_NAME, "LLM Cleanup by Olib AI");
    }
}
