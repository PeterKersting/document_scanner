//! The egui user interface. All controls live in the left panel, in workflow order:
//! 1 scanner → 2 scan settings & scan → 3 preview → 4 output format & save.
//! The central area only shows the zoomable / pannable page preview.

use crate::cli::{self, StartOptions};
use crate::config::{ColorMode, Config, OutputFormat, PageSize, Source};
use crate::naming;
use crate::output::{self, BuiltOutput, ScannedDocument, Tone};
use crate::processing;
use crate::scanner::{self, Capabilities, ScannerInfo};
use egui::{Color32, Rect, RichText, Sense, TextureHandle, TextureOptions, Vec2};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

enum JobMsg {
    Progress(String),
    Scanned(Result<ScannedDocument, String>),
    /// Further pages to add to the current document.
    ScannedMore(Result<ScannedDocument, String>),
    Built(Result<BuiltOutput, String>),
}

#[derive(Clone, Copy, PartialEq)]
enum MsgKind {
    Info,
    Error,
}

struct View {
    zoom: f32,
    /// Offset of the image centre from the viewport centre, in screen points.
    pan: Vec2,
    fit: bool,
}

impl Default for View {
    fn default() -> Self {
        Self { zoom: 1.0, pan: Vec2::ZERO, fit: true }
    }
}

struct PageTexture {
    handle: TextureHandle,
    /// Tone and quarter turns the texture was made with; it is rebuilt when they change.
    tone: Tone,
    turns: u8,
    /// Size of the full-resolution page in pixels.
    size: Vec2,
}

/// The collapsible groups of the left panel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Section {
    Scanner = 1,
    Scan = 2,
    Preview = 3,
    Save = 4,
}

impl Section {
    fn title(self) -> &'static str {
        match self {
            Section::Scanner => "Scanner",
            Section::Scan => "Scan",
            Section::Preview => "Preview",
            Section::Save => "Save",
        }
    }
}

const SECTION_GAP: f32 = 14.0;
/// Badge of a finished step.
const STEP_DONE: Color32 = Color32::from_rgb(60, 160, 90);
/// Title bars of the subpanels in the preview section.
/// Dark theme: lighter than any button, so the bars stand out most.
const SUBPANEL_BAR_DARK: Color32 = Color32::from_gray(96);
/// Light theme: a dark bar against the light buttons and background.
const SUBPANEL_BAR_LIGHT: Color32 = Color32::from_gray(70);
const SUBPANEL_TITLE: Color32 = Color32::WHITE;
const SUBPANEL_ACCENT: Color32 = Color32::from_rgb(90, 160, 230);
/// Background of a step section (card) in the sidebar, collapsed and open.
/// Dark theme: between the panel background and the buttons.
const CARD_DARK: Color32 = Color32::from_gray(38);
const CARD_DARK_OPEN: Color32 = Color32::from_gray(42);
/// Light theme: darker than the panel, buttons stay lighter than the card.
const CARD_LIGHT: Color32 = Color32::from_gray(232);
const CARD_LIGHT_OPEN: Color32 = Color32::from_gray(236);
/// Space between two cards.
const CARD_GAP: f32 = 6.0;
/// How often to look for scanners again while none is found.
const DISCOVERY_RETRY: Duration = Duration::from_secs(5);
const MAX_ROTATION: f32 = 5.0;
const GRID_SPACING: f32 = 40.0;
const WARN: Color32 = Color32::from_rgb(214, 134, 20);

pub struct ScanApp {
    config: Config,
    saved_config: Config,

    scanners: Vec<ScannerInfo>,
    discovery: Option<Receiver<Vec<ScannerInfo>>>,
    /// When to search again while no scanner is found (e.g. switched off).
    next_discovery: Option<Instant>,
    caps: Capabilities,
    caps_loaded_for: Option<String>,
    caps_rx: Option<Receiver<(String, Result<Capabilities, String>)>>,
    ocr_available: bool,

    job: Option<Receiver<JobMsg>>,
    status: String,

    doc: Option<Arc<ScannedDocument>>,
    /// Preview textures keyed by (page, cropped).
    textures: HashMap<(usize, bool), PageTexture>,
    page: usize,
    view: View,
    zoom_request: Option<f32>,
    /// Manual crop per (page, uses auto-cropped image), normalised 0…1.
    manual_crops: HashMap<(usize, bool), Rect>,
    crop_mode: bool,
    /// The expanded group in the left panel (at most one).
    open_section: Option<Section>,
    /// Black & white threshold set by hand, per page. Other pages use the
    /// automatic level (Auto contrast) or [`processing::DEFAULT_THRESHOLD`].
    thresholds: HashMap<usize, u8>,
    /// All page indices in the order they are shown and saved.
    order: Vec<usize>,
    /// Automatic threshold per (page, uses auto-cropped image).
    auto_thresholds: HashMap<(usize, bool), u8>,
    /// Automatic contrast per page (computed once).
    auto_levels: HashMap<(usize, bool), processing::Levels>,
    /// Rotation in degrees (clockwise) per (page, uses auto-cropped image).
    rotations: HashMap<(usize, bool), f32>,
    /// Quarter turns clockwise (1…3) per (page, uses auto-cropped image).
    quarter_turns: HashMap<(usize, bool), u8>,
    /// Pages the user deleted from the scan, in deletion order (for undo).
    deleted: Vec<usize>,
    name: String,
    /// Name for the first scan, taken from a new file named on the command line.
    start_name: Option<String>,

    message: Option<(String, MsgKind)>,
    last_saved: Option<PathBuf>,
    /// Files saved from the scan currently shown. The scan stays open after
    /// saving so it can be adjusted and saved again, e.g. in another format.
    saved_from_scan: Vec<PathBuf>,
    manual_url: String,
    /// Command-line options (file argument, how to return results to a caller).
    options: StartOptions,
    /// Every file saved in this session; shared with `main` for the exit code.
    saved_files: Arc<Mutex<Vec<PathBuf>>>,
    /// Write config changes to disk (off in tests).
    persist: bool,
}

impl ScanApp {
    /// A file named in `options` sets the save folder and the next document
    /// name. Saved files are reported to a calling program as `options` says
    /// and collected in `saved_files`.
    pub fn new(cc: &eframe::CreationContext<'_>, options: StartOptions, saved_files: Arc<Mutex<Vec<PathBuf>>>) -> Self {
        apply_style(&cc.egui_ctx);
        let mut app = Self::with_config(Config::load());
        app.saved_files = saved_files;
        if let Some(path) = options.file.clone() {
            app.apply_start_file(&path);
        }
        if options.called_by_program() {
            let note = if options.quit_after_save {
                "ScanDesk was started by another program: after saving, it closes and hands the document over."
            } else {
                "ScanDesk was started by another program: saved documents are handed over to it."
            };
            let text = match app.message.take() {
                Some((m, _)) => format!("{note}\n{m}"),
                None => note.to_string(),
            };
            app.message = Some((text, MsgKind::Info));
        }
        app.options = options;
        app.start_discovery(&cc.egui_ctx);
        app
    }

    /// Takes the save folder and document name from `path`.
    ///
    /// For an existing file the next name in its sequence is proposed
    /// (`invoice3.pdf` → `invoice4`); for a new file its own name is used.
    /// A folder only sets the save folder.
    fn apply_start_file(&mut self, path: &Path) {
        let path = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
        if path.is_dir() {
            self.config.target_dir = Some(path.clone());
            self.message = Some((format!("Save folder: {}", path.display()), MsgKind::Info));
            return;
        }
        let Some(dir) = path.parent().filter(|d| d.is_dir()) else {
            self.message = Some((format!("Folder not found: {}", path.display()), MsgKind::Error));
            return;
        };
        let stem = path.file_stem().map(|s| naming::sanitize(&s.to_string_lossy())).unwrap_or_default();
        self.config.target_dir = Some(dir.to_path_buf());
        if stem.is_empty() {
            return;
        }
        let name = if path.exists() {
            self.config.last_name = stem;
            self.start_name = None;
            naming::next_name(&self.config.last_name)
        } else {
            self.start_name = Some(stem.clone());
            stem
        };
        self.name = name.clone();
        self.message = Some((format!("Next scan will be saved as “{name}” in {}.", dir.display()), MsgKind::Info));
    }

    fn with_config(config: Config) -> Self {
        let open_section = Some(if config.scanner_id.is_some() { Section::Scan } else { Section::Scanner });
        Self {
            saved_config: config.clone(),
            config,
            scanners: Vec::new(),
            discovery: None,
            next_discovery: None,
            caps: Capabilities::default(),
            caps_loaded_for: None,
            caps_rx: None,
            ocr_available: output::tesseract_bin().is_some(),
            job: None,
            status: String::new(),
            doc: None,
            textures: HashMap::new(),
            page: 0,
            view: View::default(),
            zoom_request: None,
            manual_crops: HashMap::new(),
            rotations: HashMap::new(),
            quarter_turns: HashMap::new(),
            thresholds: HashMap::new(),
            order: Vec::new(),
            auto_thresholds: HashMap::new(),
            auto_levels: HashMap::new(),
            open_section,
            deleted: Vec::new(),
            crop_mode: false,
            name: String::new(),
            start_name: None,
            message: None,
            last_saved: None,
            saved_from_scan: Vec::new(),
            manual_url: String::new(),
            options: StartOptions::default(),
            saved_files: Arc::default(),
            persist: true,
        }
    }

    // ---- background work ------------------------------------------------------

    fn start_discovery(&mut self, ctx: &egui::Context) {
        self.next_discovery = None;
        let (tx, rx) = channel();
        let ctx = ctx.clone();
        let manual = self.config.manual_scanners.clone();
        let known = self.config.known_scanners.clone();
        std::thread::spawn(move || {
            let found = scanner::discover(Duration::from_secs(3), &manual, &known);
            let _ = tx.send(found);
            ctx.request_repaint();
        });
        self.discovery = Some(rx);
    }

    fn selected_scanner(&self) -> Option<&ScannerInfo> {
        let id = self.config.scanner_id.as_ref()?;
        self.scanners.iter().find(|s| &s.id == id)
    }

    fn load_capabilities(&mut self, ctx: &egui::Context) {
        let Some(scanner) = self.selected_scanner().cloned() else { return };
        if self.caps_loaded_for.as_ref() == Some(&scanner.id) {
            return;
        }
        self.caps_loaded_for = Some(scanner.id.clone());
        let (tx, rx) = channel();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let caps = scanner::capabilities(&scanner).map_err(|e| format!("{e:#}"));
            let _ = tx.send((scanner.id, caps));
            ctx.request_repaint();
        });
        self.caps_rx = Some(rx);
    }

    /// Makes the stored settings valid for the current scanner.
    fn fit_settings_to_caps(&mut self) {
        let s = &mut self.config.settings;
        if !self.caps.sources.contains(&s.source) {
            s.source = self.caps.sources[0];
        }
        if !self.caps.resolutions.contains(&s.resolution) {
            let want = s.resolution as i64;
            if let Some(r) = self.caps.resolutions.iter().min_by_key(|r| (**r as i64 - want).abs()) {
                s.resolution = *r;
            }
        }
        if !self.caps.colors.contains(&s.color) {
            s.color = self.caps.colors[0];
        }
    }

    /// Takes the result of a scanner search. The saved scanner stays selected
    /// while it is missing, so it is picked again as soon as it reappears.
    fn scanners_found(&mut self, found: Vec<ScannerInfo>, ctx: &egui::Context) {
        self.scanners = found;
        if self.scanners.is_empty() {
            self.next_discovery = Some(Instant::now() + DISCOVERY_RETRY);
            ctx.request_repaint_after(DISCOVERY_RETRY);
            return;
        }
        self.next_discovery = None;
        self.remember_scanners();
        if self.selected_scanner().is_none() {
            self.config.scanner_id = self.scanners.first().map(|s| s.id.clone());
        }
        self.caps_loaded_for = None;
        self.load_capabilities(ctx);
    }

    /// Remembers where network scanners answered, so they can be asked
    /// directly the next time Bonjour misses them.
    fn remember_scanners(&mut self) {
        for s in &self.scanners {
            let scanner::Backend::Escl { base } = &s.backend else { continue };
            if !s.id.starts_with("escl:") {
                continue; // added by address: already kept in manual_scanners
            }
            let entry = crate::config::KnownScanner { id: s.id.clone(), name: s.name.clone(), base: base.clone() };
            match self.config.known_scanners.iter_mut().find(|k| k.id == s.id) {
                Some(k) => *k = entry,
                None => self.config.known_scanners.push(entry),
            }
        }
    }

    fn poll_background(&mut self, ctx: &egui::Context) {
        if let Some(rx) = &self.discovery {
            if let Ok(found) = rx.try_recv() {
                self.discovery = None;
                self.scanners_found(found, ctx);
            }
        }
        // While no scanner is around, keep looking so one that is switched on
        // or wakes up appears by itself.
        if let Some(at) = self.next_discovery {
            let now = Instant::now();
            if now >= at {
                self.start_discovery(ctx);
            } else {
                ctx.request_repaint_after(at - now);
            }
        }
        if let Some(rx) = &self.caps_rx {
            if let Ok((id, caps)) = rx.try_recv() {
                self.caps_rx = None;
                if Some(&id) == self.config.scanner_id.as_ref() {
                    match caps {
                        Ok(c) => {
                            self.caps = c;
                            self.fit_settings_to_caps();
                        }
                        Err(e) => {
                            self.caps = Capabilities::default();
                            self.message = Some((format!("Could not read scanner options: {e}"), MsgKind::Error));
                        }
                    }
                }
            }
        }
        let mut finished = None;
        if let Some(rx) = &self.job {
            while let Ok(msg) = rx.try_recv() {
                match msg {
                    JobMsg::Progress(p) => self.status = p,
                    other => finished = Some(other),
                }
            }
        }
        match finished {
            Some(JobMsg::Scanned(r)) => {
                self.job = None;
                self.status.clear();
                match r {
                    Ok(doc) => self.show_document(doc),
                    Err(e) => self.message = Some((e, MsgKind::Error)),
                }
            }
            Some(JobMsg::ScannedMore(r)) => {
                self.job = None;
                self.status.clear();
                match r {
                    Ok(more) => self.append_pages(more),
                    Err(e) => self.message = Some((e, MsgKind::Error)),
                }
            }
            Some(JobMsg::Built(r)) => {
                self.job = None;
                self.status.clear();
                match r {
                    Ok(built) => self.finish_save(built, ctx),
                    Err(e) => self.message = Some((format!("Saving failed: {e}"), MsgKind::Error)),
                }
            }
            _ => {}
        }
    }

    /// True if further pages can be scanned on the flatbed and added to the
    /// current document.
    fn can_add_pages(&self) -> bool {
        self.doc.is_some() && self.config.settings.source == Source::Flatbed
    }

    /// Scans a new document, or with `add` the next page(s) of the current one.
    fn start_scan(&mut self, ctx: &egui::Context, add: bool) {
        let Some(scanner) = self.selected_scanner().cloned() else {
            self.message = Some(("No scanner selected.".into(), MsgKind::Error));
            return;
        };
        let add = add && self.can_add_pages();
        // Always scan in colour: the selected colour mode is applied to the
        // preview and when saving, so it can still be changed after scanning.
        let mut settings = self.config.settings.clone();
        settings.color = ColorMode::Color;
        if add {
            // All pages of one document share the resolution of the first scan.
            settings.resolution = self.doc.as_ref().map_or(settings.resolution, |d| d.resolution);
            self.crop_mode = false;
        } else {
            self.discard_document();
        }
        self.message = None;
        let caps = self.caps.clone();
        let (tx, rx) = channel();
        let ctx = ctx.clone();
        self.status = if add { "Scanning next page…".into() } else { "Starting scan…".into() };
        std::thread::spawn(move || {
            let progress = |s: String| {
                let _ = tx.send(JobMsg::Progress(s));
                ctx.request_repaint();
            };
            let run = || -> anyhow::Result<ScannedDocument> {
                let raw = scanner::scan(&scanner, &settings, &caps, &progress)?;
                let total = raw.len();
                let mut pages = Vec::with_capacity(total);
                for (i, img) in raw.into_iter().enumerate() {
                    progress(if settings.detect_edges {
                        format!("Detecting page edges ({} of {total})…", i + 1)
                    } else {
                        format!("Processing page {} of {total}…", i + 1)
                    });
                    pages.push(processing::process_page(img, settings.detect_edges));
                }
                let pages_per_doc = if settings.source == Source::FeederDuplex { 2 } else { 1 };
                let mut doc = ScannedDocument::new(pages, settings.resolution, pages_per_doc)?;
                doc.edges_detected = settings.detect_edges;
                if settings.auto_rotate {
                    doc.detect_skew(MAX_ROTATION, &progress);
                }
                Ok(doc)
            };
            let result = run().map_err(|e| format!("{e:#}"));
            let _ = tx.send(if add { JobMsg::ScannedMore(result) } else { JobMsg::Scanned(result) });
            ctx.request_repaint();
        });
        self.job = Some(rx);
    }

    fn show_document(&mut self, doc: ScannedDocument) {
        self.saved_from_scan.clear();
        self.textures.clear();
        self.manual_crops.clear();
        self.rotations.clear();
        self.quarter_turns.clear();
        self.thresholds.clear();
        self.order = (0..doc.pages.len()).collect();
        self.auto_thresholds.clear();
        self.auto_levels.clear();
        self.deleted.clear();
        self.crop_mode = false;
        self.open_section = Some(Section::Preview);
        self.page = 0;
        self.view = View::default();
        self.name = if let Some(name) = self.start_name.take() {
            name
        } else if self.config.last_name.trim().is_empty() {
            "scan".to_string()
        } else {
            naming::next_name(&self.config.last_name)
        };
        let n = doc.pages.len();
        let docs = doc.doc_count();
        let edges = doc.edges_found();
        let blank = doc.blank_count();
        let plural = |k: usize, word: &str| format!("{k} {word}{}", if k == 1 { "" } else { "s" });
        let mut text = if docs > 1 {
            format!("Scanned {} ({}).", plural(docs, "document"), plural(n, "page"))
        } else {
            format!("Scanned {}.", plural(n, "page"))
        };
        if blank > 0 {
            text.push_str(&format!(" {} look blank.", plural(blank, "page")));
        }
        if doc.edges_detected {
            text.push_str(&format!(" Page edges detected on {edges} of {n}."));
        }
        let straightened = doc.skewed_count();
        if straightened > 0 {
            text.push_str(&format!(" Straightened {}.", plural(straightened, "page")));
        }
        for (&key, &deg) in &doc.skew {
            self.rotations.insert(key, ((deg.clamp(-MAX_ROTATION, MAX_ROTATION)) * 100.0).round() / 100.0);
        }
        self.message = Some((text, MsgKind::Info));
        self.doc = Some(Arc::new(doc));
    }

    /// Adds freshly scanned pages to the end of the current document and
    /// shows the first of them.
    fn append_pages(&mut self, more: ScannedDocument) {
        let Some(doc) = self.doc.as_mut().and_then(Arc::get_mut) else {
            self.message = Some(("Could not add the page – please try again.".into(), MsgKind::Error));
            return;
        };
        let added = match doc.append(more) {
            Ok(r) => r,
            Err(e) => {
                self.message = Some((format!("Could not add the page: {e:#}"), MsgKind::Error));
                return;
            }
        };
        for (&key, &deg) in &doc.skew {
            if added.contains(&key.0) {
                self.rotations.insert(key, ((deg.clamp(-MAX_ROTATION, MAX_ROTATION)) * 100.0).round() / 100.0);
            }
        }
        let blank = added.clone().filter(|&i| doc.pages[i].blank).count();
        self.order.extend(added.clone());
        let total = self.visible_pages().len();
        let n = added.len();
        let mut text = if n == 1 {
            format!("Added page {total}.")
        } else {
            format!("Added {n} pages.")
        };
        text.push_str(&format!(" The document now has {total} page{}.", if total == 1 { "" } else { "s" }));
        if blank > 0 {
            text.push_str(" The new page looks blank.");
        }
        self.message = Some((text, MsgKind::Info));
        self.open_section = Some(Section::Preview);
        if let Some(first) = added.clone().next() {
            self.go_to_page(first);
        }
    }

    fn discard_document(&mut self) {
        self.doc = None; // drops the temporary folder
        self.saved_from_scan.clear();
        if matches!(self.open_section, Some(Section::Preview | Section::Save)) {
            self.open_section = Some(if self.config.scanner_id.is_some() { Section::Scan } else { Section::Scanner });
        }
        self.textures.clear();
        self.manual_crops.clear();
        self.rotations.clear();
        self.quarter_turns.clear();
        self.deleted.clear();
        self.order.clear();
        self.crop_mode = false;
    }

    /// Key of the image shown for page `i`: (page, uses the auto-cropped variant).
    fn page_key(&self, i: usize) -> (usize, bool) {
        let auto = self.config.settings.auto_crop
            && self.doc.as_ref().is_some_and(|d| d.pages[i].cropped.is_some());
        (i, auto)
    }

    fn manual_crop(&self, i: usize) -> Rect {
        self.manual_crops
            .get(&self.page_key(i))
            .copied()
            .unwrap_or(Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)))
    }

    fn turns(&self, i: usize) -> u8 {
        self.quarter_turns.get(&self.page_key(i)).copied().unwrap_or(0)
    }

    /// Turns the current page by 90° (clockwise if `clockwise`). A manual crop
    /// turns along with the page.
    fn turn_page(&mut self, clockwise: bool) {
        let key = self.page_key(self.page);
        let turns = (self.turns(self.page) + if clockwise { 1 } else { 3 }) % 4;
        if turns == 0 {
            self.quarter_turns.remove(&key);
        } else {
            self.quarter_turns.insert(key, turns);
        }
        if let Some(r) = self.manual_crops.get_mut(&key) {
            let (x0, y0, x1, y1) = (r.min.x, r.min.y, r.max.x, r.max.y);
            *r = if clockwise {
                Rect::from_min_max(egui::pos2(1.0 - y1, x0), egui::pos2(1.0 - y0, x1))
            } else {
                Rect::from_min_max(egui::pos2(y0, 1.0 - x1), egui::pos2(y1, 1.0 - x0))
            };
        }
        self.view.fit = true;
    }

    fn rotation(&self, i: usize) -> f32 {
        self.rotations.get(&self.page_key(i)).copied().unwrap_or(0.0)
    }

    /// Automatic black & white threshold of page `i` (computed once).
    fn auto_threshold(&mut self, i: usize) -> u8 {
        let key = self.page_key(i);
        if let Some(t) = self.auto_thresholds.get(&key) {
            return *t;
        }
        let Some(doc) = self.doc.clone() else { return 128 };
        let t = processing::auto_threshold(doc.page(i, key.1));
        self.auto_thresholds.insert(key, t);
        t
    }

    /// Automatic contrast of page `i` (computed once).
    fn auto_levels(&mut self, i: usize) -> processing::Levels {
        let key = self.page_key(i);
        if let Some(l) = self.auto_levels.get(&key) {
            return *l;
        }
        let Some(doc) = self.doc.clone() else { return processing::Levels::NONE };
        let l = processing::auto_levels(doc.page(i, key.1));
        self.auto_levels.insert(key, l);
        l
    }

    /// Black & white threshold of page `i` unless set by hand: automatic per
    /// page with Auto contrast, else a fixed default.
    fn default_threshold(&mut self, i: usize) -> u8 {
        if self.config.settings.auto_contrast {
            self.auto_threshold(i)
        } else {
            processing::DEFAULT_THRESHOLD
        }
    }

    /// How page `i` is shown and saved, depending on the selected colour mode
    /// (the scan itself is always in colour) and automatic contrast, which is
    /// worked out for each page on its own.
    fn page_tone(&mut self, i: usize) -> Tone {
        let auto = self.config.settings.auto_contrast;
        match self.config.settings.color {
            ColorMode::Gray => {
                let levels = if auto { self.auto_levels(i) } else { processing::Levels::NONE };
                let s = &self.config.settings;
                Tone::Adjust { brightness: s.brightness, contrast: s.contrast, levels }
            }
            ColorMode::BlackWhite => Tone::Threshold(match self.thresholds.get(&i) {
                Some(&t) => t,
                None => self.default_threshold(i),
            }),
            ColorMode::Color if auto => Tone::Levels(self.auto_levels(i)),
            ColorMode::Color => Tone::None,
        }
    }

    fn set_rotation(&mut self, degrees: f32) {
        let key = self.page_key(self.page);
        let degrees = ((degrees.clamp(-MAX_ROTATION, MAX_ROTATION)) * 100.0).round() / 100.0;
        if degrees == 0.0 {
            self.rotations.remove(&key);
        } else {
            self.rotations.insert(key, degrees);
        }
    }

    fn deleted_set(&self) -> HashSet<usize> {
        self.deleted.iter().copied().collect()
    }

    /// Documents (sheets) with the pages that are still there.
    #[cfg(test)]
    fn visible_docs(&self) -> Vec<Vec<usize>> {
        match &self.doc {
            Some(doc) => doc.documents(false, &self.deleted_set()),
            None => Vec::new(),
        }
    }

    /// All pages not deleted, in the order they will be saved (scan order
    /// unless rearranged; fronts and backs of duplex sheets one after the other).
    fn visible_pages(&self) -> Vec<usize> {
        let deleted = self.deleted_set();
        self.order.iter().copied().filter(|p| !deleted.contains(p)).collect()
    }

    /// Moves the current page `delta` places earlier (negative) or later
    /// among the visible pages.
    fn move_page(&mut self, delta: i64) {
        let pages = self.visible_pages();
        let Some(pos) = pages.iter().position(|&p| p == self.page) else { return };
        let target = (pos as i64 + delta).clamp(0, pages.len() as i64 - 1) as usize;
        if target == pos {
            return;
        }
        let other = pages[target];
        let a = self.order.iter().position(|&p| p == self.page).unwrap();
        let b = self.order.iter().position(|&p| p == other).unwrap();
        self.order.swap(a, b);
    }

    /// Reverses the order of all pages, e.g. for a stack fed in back to front.
    fn reverse_pages(&mut self) {
        self.order.reverse();
    }

    /// Shows another page and fits it into the window.
    fn go_to_page(&mut self, page: usize) {
        if page != self.page {
            self.page = page;
            self.view.fit = true;
        }
    }

    /// Moves `delta` pages back or forward in the sequence of visible pages.
    fn step_page(&mut self, delta: i64) {
        let pages = self.visible_pages();
        let Some(pos) = pages.iter().position(|&p| p == self.page) else { return };
        let target = (pos as i64 + delta).clamp(0, pages.len() as i64 - 1) as usize;
        self.go_to_page(pages[target]);
    }

    /// Deletes the page currently shown and moves on to a neighbouring page.
    fn delete_current_page(&mut self) {
        let order = self.visible_pages();
        let Some(pos) = order.iter().position(|&p| p == self.page) else { return };
        self.deleted.push(self.page);
        self.crop_mode = false;
        // Prefer the next page, otherwise the previous one.
        if let Some(&next) = order.get(pos + 1).or_else(|| pos.checked_sub(1).and_then(|i| order.get(i))) {
            self.go_to_page(next);
        }
    }

    fn undo_delete(&mut self) {
        if let Some(page) = self.deleted.pop() {
            self.go_to_page(page);
        }
    }

    /// Final file paths for `files` output files, following the naming rules:
    /// separate PDFs continue the numbering scheme (doc, doc2, doc3 …),
    /// several images of one scan get page suffixes (doc-p1, doc-p2 …).
    /// Also returns the name to remember for the next proposal.
    fn plan_targets(&self, dir: &Path, files: usize) -> (Vec<PathBuf>, String) {
        let name = naming::sanitize(&self.name);
        let ext = self.config.settings.format.extension();
        if self.config.settings.format == OutputFormat::Pdf && files > 1 {
            let names = naming::sequence_names(dir, &name, ext, files);
            let last = names.last().cloned().unwrap_or(name);
            (names.iter().map(|n| dir.join(format!("{n}.{ext}"))).collect(), last)
        } else {
            let unique = naming::unique_name(dir, &name, ext, files);
            (naming::target_paths(dir, &unique, ext, files), unique)
        }
    }

    fn choose_folder(&mut self) -> bool {
        let mut dialog = rfd::FileDialog::new().set_title("Choose target folder");
        if let Some(dir) = &self.config.target_dir {
            dialog = dialog.set_directory(dir);
        }
        match dialog.pick_folder() {
            Some(dir) => {
                self.config.target_dir = Some(dir);
                true
            }
            None => false,
        }
    }

    /// Starts writing the document in the chosen format (OCR may take a while).
    fn start_save(&mut self, ctx: &egui::Context) {
        if self.config.target_dir.as_ref().is_none_or(|d| !d.is_dir()) && !self.choose_folder() {
            return;
        }
        if naming::sanitize(&self.name).is_empty() {
            self.message = Some(("Please enter a document name.".into(), MsgKind::Error));
            return;
        }
        let Some(doc) = self.doc.clone() else { return };
        self.crop_mode = false;
        let settings = self.config.settings.clone();
        let edits: Vec<output::PageEdit> = (0..doc.pages.len())
            .map(|i| output::PageEdit {
                tone: self.page_tone(i),
                quarter_turns: self.turns(i),
                rotation: self.rotation(i),
                crop: self.manual_crops.get(&self.page_key(i)).map(|r| [r.min.x, r.min.y, r.max.x, r.max.y]),
            })
            .collect();
        let groups = output::output_groups_in(&doc, &settings, &self.deleted_set(), &self.order);
        if groups.is_empty() {
            self.message = Some(("Nothing to save – all pages are deleted or blank.".into(), MsgKind::Error));
            return;
        }
        let (tx, rx) = channel();
        let ctx = ctx.clone();
        self.status = "Preparing document…".into();
        self.message = None;
        std::thread::spawn(move || {
            let progress = |s: String| {
                let _ = tx.send(JobMsg::Progress(s));
                ctx.request_repaint();
            };
            let result = output::build(&doc, &settings, &edits, &groups, &progress).map_err(|e| format!("{e:#}"));
            let _ = tx.send(JobMsg::Built(result));
            ctx.request_repaint();
        });
        self.job = Some(rx);
    }

    /// Moves the written files from the temporary folder to the target folder.
    fn finish_save(&mut self, built: BuiltOutput, ctx: &egui::Context) {
        let Some(dir) = self.config.target_dir.clone() else { return };
        let (targets, final_name) = self.plan_targets(&dir, built.files.len());
        for (from, to) in built.files.iter().zip(&targets) {
            if let Err(e) = output::move_file(from, to) {
                self.message = Some((format!("Saving failed: {e:#}"), MsgKind::Error));
                return;
            }
        }
        self.config.last_name = final_name;
        self.last_saved = targets.first().cloned();
        let shown = if targets.len() == 1 {
            targets[0].display().to_string()
        } else {
            format!("{} files in {}", targets.len(), dir.display())
        };
        let mut text = format!("Saved {shown}");
        for n in &built.notes {
            text.push_str("\n");
            text.push_str(n);
        }
        self.report_saved(&targets, ctx, &mut text);
        self.saved_from_scan.extend(targets.iter().cloned());
        text.push_str("\nThe scan stays open – adjust it and save again, or start a new scan.");
        self.message = Some((text, MsgKind::Info));
    }

    /// Hands the saved files over to a calling program and closes the app if
    /// it was asked to.
    fn report_saved(&mut self, targets: &[PathBuf], ctx: &egui::Context, text: &mut String) {
        let all = {
            let mut saved = self.saved_files.lock().unwrap_or_else(|e| e.into_inner());
            saved.extend(targets.iter().cloned());
            saved.clone()
        };
        if let Err(e) = cli::report_saved(&self.options, &all, targets) {
            text.push_str(&format!("\nCould not write the result file: {e}"));
            return;
        }
        if self.options.quit_after_save {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
    }

    // ---- left panel -----------------------------------------------------------------

    /// One-line summary shown next to a section title.
    /// A step can be opened once the steps before it are done: a scanner is
    /// chosen for scanning, a scan exists for preview and saving.
    fn step_available(&self, section: Section) -> bool {
        match section {
            Section::Scanner => true,
            Section::Scan => self.config.scanner_id.is_some(),
            Section::Preview | Section::Save => self.doc.is_some(),
        }
    }

    /// Steps that are finished and get a check mark.
    fn step_done(&self, section: Section) -> bool {
        match section {
            Section::Scanner => self.selected_scanner().is_some(),
            Section::Scan => self.doc.is_some(),
            Section::Preview => self.doc.is_some() && self.open_section == Some(Section::Save),
            Section::Save => self.doc.is_some() && !self.saved_from_scan.is_empty(),
        }
    }

    fn section_summary(&self, section: Section) -> String {
        match section {
            Section::Scanner => self
                .selected_scanner()
                .map(|s| s.name.clone())
                .unwrap_or_else(|| {
                    if self.scanners.is_empty() { "searching…".into() } else { "none selected".into() }
                }),
            Section::Scan => {
                let s = &self.config.settings;
                format!("{} · {} dpi · {}", s.source.label(), s.resolution, s.color.label())
            }
            Section::Preview => match &self.doc {
                Some(doc) => {
                    let n = doc.pages.len() - self.deleted.len();
                    format!("{n} page{}", if n == 1 { "" } else { "s" })
                }
                None => "after scanning".into(),
            },
            Section::Save => match &self.doc {
                Some(_) => {
                    let name = naming::sanitize(&self.name);
                    format!("{} · {name}", self.config.settings.format.extension().to_uppercase())
                }
                None => "after scanning".into(),
            },
        }
    }

    /// A collapsible section, drawn as a card with its own background so the
    /// steps stand apart from each other; only `self.open_section` is expanded.
    fn section(&mut self, ui: &mut egui::Ui, section: Section, add_body: impl FnOnce(&mut Self, &mut egui::Ui)) {
        let open = self.step_available(section) && self.open_section == Some(section);
        let dark = ui.visuals().dark_mode;
        let fill = match (dark, open) {
            (true, false) => CARD_DARK,
            (true, true) => CARD_DARK_OPEN,
            (false, false) => CARD_LIGHT,
            (false, true) => CARD_LIGHT_OPEN,
        };
        // The open card gets an accent outline: it is where the work happens.
        let stroke = if open {
            egui::Stroke::new(1.0, SUBPANEL_ACCENT.gamma_multiply(0.6))
        } else {
            egui::Stroke::new(1.0, Color32::TRANSPARENT)
        };
        egui::Frame::new()
            .fill(fill)
            .stroke(stroke)
            .corner_radius(8)
            .inner_margin(egui::Margin { left: 4, right: 6, top: 4, bottom: 4 })
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                self.section_content(ui, section, add_body);
            });
        ui.add_space(CARD_GAP);
    }

    fn section_content(&mut self, ui: &mut egui::Ui, section: Section, add_body: impl FnOnce(&mut Self, &mut egui::Ui)) {
        let available = self.step_available(section);
        let done = self.step_done(section);
        let open = available && self.open_section == Some(section);
        let (rect, resp) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 36.0), Sense::click());
        if available && resp.clicked() {
            self.open_section = if open { None } else { Some(section) };
        }
        let visuals = ui.style().interact_selectable(&resp, open);
        let bg = if available && (resp.hovered() || open) { visuals.weak_bg_fill } else { Color32::TRANSPARENT };
        ui.painter().rect_filled(rect, 6.0, bg);

        // Step badge: blue number = can be done now, green check = done,
        // gray outline = locked until the steps before it are done.
        let painter = ui.painter();
        let center = egui::pos2(rect.left() + 18.0, rect.center().y);
        let radius = 11.0;
        let muted = ui.visuals().weak_text_color().gamma_multiply(0.6);
        let (mark, mark_color) = if done && !open {
            painter.circle_filled(center, radius, STEP_DONE);
            ("✔".to_string(), Color32::WHITE)
        } else if available {
            painter.circle_filled(center, radius, SUBPANEL_ACCENT);
            ((section as u8).to_string(), Color32::WHITE)
        } else {
            painter.circle_stroke(center, radius - 0.5, egui::Stroke::new(1.5, muted));
            ((section as u8).to_string(), muted)
        };
        painter.text(center, egui::Align2::CENTER_CENTER, mark, egui::FontId::proportional(13.0), mark_color);

        let title_color = if available { ui.visuals().strong_text_color() } else { muted };
        let title = egui::WidgetText::from(RichText::new(section.title()).heading().strong())
            .into_galley(ui, Some(egui::TextWrapMode::Extend), f32::INFINITY, egui::TextStyle::Heading);
        let title_pos = egui::pos2(rect.left() + 38.0, rect.center().y - title.size().y / 2.0);
        let title_right = title_pos.x + title.size().x;
        ui.painter().galley(title_pos, title, title_color);
        if !open {
            let max = (rect.right() - 8.0 - (title_right + 14.0)).max(0.0);
            let text = if available { self.section_summary(section) } else { String::new() };
            let summary = egui::WidgetText::from(RichText::new(text).weak())
                .into_galley(ui, Some(egui::TextWrapMode::Truncate), max, egui::TextStyle::Body);
            let pos = egui::pos2(rect.right() - 8.0 - summary.size().x, rect.center().y - summary.size().y / 2.0);
            ui.painter().galley(pos, summary, if available { ui.visuals().weak_text_color() } else { muted });
        }
        let resp = if available { resp.on_hover_cursor(egui::CursorIcon::PointingHand) } else { resp };
        let mut state = egui::collapsing_header::CollapsingState::load_with_default_open(ui.ctx(), resp.id.with("body"), open);
        state.set_open(open);
        state.show_body_unindented(ui, |ui| {
            ui.add_space(4.0);
            egui::Frame::new().inner_margin(egui::Margin { left: 8, right: 0, top: 0, bottom: 6 }).show(ui, |ui| {
                add_body(self, ui);
            });
        });
    }

    fn scanner_section(&mut self, ui: &mut egui::Ui, busy: bool) {
        let polling = self.scanners.is_empty() && (self.discovery.is_some() || self.next_discovery.is_some());
        let selected = self.selected_scanner().map(|s| s.name.clone()).unwrap_or_else(|| {
            if polling || self.discovery.is_some() { "Searching for scanners…".into() } else { "No scanner selected".into() }
        });
        let mut new_id = self.config.scanner_id.clone();
        let mut refresh = false;
        // Right-to-left: the refresh button is placed first, the combo box gets
        // exactly the remaining width (never more than the panel has).
        ui.horizontal(|ui| {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if self.discovery.is_some() {
                    ui.spinner();
                } else if ui
                    .add_enabled(!busy, egui::Button::new("⟳"))
                    .on_hover_text("Search for scanners again")
                    .clicked()
                {
                    refresh = true;
                }
                ui.add_enabled_ui(!busy, |ui| {
                    egui::ComboBox::from_id_salt("scanner")
                        .width(ui.available_width())
                        .truncate()
                        .selected_text(selected)
                        .show_ui(ui, |ui| {
                            for s in &self.scanners {
                                ui.selectable_value(&mut new_id, Some(s.id.clone()), format!("{} ({})", s.name, s.kind()));
                            }
                        });
                });
            });
        });
        if new_id != self.config.scanner_id {
            self.config.scanner_id = new_id;
            self.load_capabilities(ui.ctx());
        }
        if refresh {
            self.start_discovery(ui.ctx());
        }
        if self.caps_rx.is_some() {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Reading scanner options…");
            });
        }
        if polling {
            ui.small("No scanner found yet. Switch your scanner on – it is picked up automatically.");
        }
        egui::CollapsingHeader::new("Add network scanner by address")
            .default_open(false)
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.add(egui::TextEdit::singleline(&mut self.manual_url).hint_text("192.168.1.20:8080").desired_width(170.0));
                    if ui.button("Add").clicked() && !self.manual_url.trim().is_empty() {
                        let url = scanner::escl::normalize_base(&self.manual_url);
                        if !self.config.manual_scanners.contains(&url) {
                            self.config.manual_scanners.push(url);
                        }
                        self.manual_url.clear();
                        self.start_discovery(ui.ctx());
                    }
                });
                ui.small("For network (eSCL / AirScan) scanners that are not found automatically.");
            });
    }

    fn scan_section(&mut self, ui: &mut egui::Ui, busy: bool) {
        ui.add_enabled_ui(!busy, |ui| {
            let s = &mut self.config.settings;
            egui::Grid::new("scan_settings").num_columns(2).spacing([12.0, 12.0]).show(ui, |ui| {
                ui.label("Source");
                egui::ComboBox::from_id_salt("source").selected_text(s.source.label()).show_ui(ui, |ui| {
                    for src in &self.caps.sources {
                        ui.selectable_value(&mut s.source, *src, src.label());
                    }
                });
                ui.end_row();

                ui.label("Resolution");
                egui::ComboBox::from_id_salt("resolution")
                    .selected_text(format!("{} dpi", s.resolution))
                    .show_ui(ui, |ui| {
                        for r in &self.caps.resolutions {
                            ui.selectable_value(&mut s.resolution, *r, format!("{r} dpi"));
                        }
                    });
                ui.end_row();

                ui.label("Color");
                egui::ComboBox::from_id_salt("color").selected_text(s.color.label()).show_ui(ui, |ui| {
                    for c in &self.caps.colors {
                        ui.selectable_value(&mut s.color, *c, c.label());
                    }
                });
                ui.end_row();

                ui.label("Page size");
                egui::ComboBox::from_id_salt("page").selected_text(s.page_size.label()).show_ui(ui, |ui| {
                    for p in PageSize::ALL {
                        ui.selectable_value(&mut s.page_size, p, p.label());
                    }
                });
                ui.end_row();
            });
            ui.horizontal_wrapped(|ui| {
                let s = &mut self.config.settings;
                ui.checkbox(&mut s.detect_edges, "Detect page edges").on_hover_text(
                    "Find the page on the scanner glass so it can be cropped and straightened. \
                     Turn off to always keep the full scan area.",
                );
                ui.checkbox(&mut s.auto_rotate, "Auto rotate").on_hover_text(
                    "Straighten every page along its lines of text (up to ±5°). \
                     The angle can still be adjusted per page in the preview.",
                );
                ui.checkbox(&mut s.auto_contrast, "Auto contrast").on_hover_text(
                    "Adjust each page on its own: white paper and black text in colour and \
                     grayscale, the black & white threshold chosen per page.",
                );
            });
        });
        if self.config.settings.source.is_feeder() {
            ui.small("All pages in the feeder are scanned into one document.");
        }
        ui.add_space(8.0);
        let can_scan = !busy && self.selected_scanner().is_some() && self.caps_rx.is_none();
        if self.can_add_pages() {
            let button = egui::Button::new(RichText::new("📄  Scan next page").size(17.0))
                .min_size(Vec2::new(ui.available_width(), 38.0));
            if ui
                .add_enabled(can_scan, button)
                .on_hover_text("Put the next page on the glass. It is added to the end of the current document.")
                .clicked()
            {
                self.start_scan(ui.ctx(), true);
            }
            let pages = self.visible_pages().len();
            let label = format!("Start over (discard {pages} page{})", if pages == 1 { "" } else { "s" });
            if ui
                .add_enabled(can_scan, egui::Button::new(label).min_size(cell(ui, 1)))
                .on_hover_text("Throw away the current scan and scan a new document")
                .clicked()
            {
                self.start_scan(ui.ctx(), false);
            }
        } else {
            let label = if self.doc.is_some() { "Scan again" } else { "Scan now" };
            let button = egui::Button::new(RichText::new(format!("📄  {label}")).size(17.0))
                .min_size(Vec2::new(ui.available_width(), 38.0));
            if ui.add_enabled(can_scan, button).clicked() {
                self.start_scan(ui.ctx(), false);
            }
        }
    }

    fn preview_section(&mut self, ui: &mut egui::Ui, busy: bool) {
        let Some(doc) = self.doc.clone() else {
            ui.weak("Available after scanning.");
            return;
        };
        let visible = self.visible_pages();
        let total = visible.len();
        let Some(pos) = visible.iter().position(|&p| p == self.page) else {
            ui.colored_label(WARN, "All pages are deleted.");
            if ui.add_enabled(!busy, egui::Button::new("↶  Undo delete").min_size(cell(ui, 1))).clicked() {
                self.undo_delete();
            }
            return;
        };

        subpanel(ui, "Page", |ui| {
            if total > 1 {
                ui.label(RichText::new(format!("Page {} of {total}", pos + 1)).strong());
                ui.add_enabled_ui(!busy, |ui| {
                    ui.horizontal(|ui| {
                        let c = cell(ui, 2);
                        if ui
                            .add_enabled(pos > 0, egui::Button::new("⏴ Move earlier").min_size(c))
                            .on_hover_text("Move this page one place earlier (Shift + ←)")
                            .clicked()
                        {
                            self.move_page(-1);
                        }
                        if ui
                            .add_enabled(pos + 1 < total, egui::Button::new("Move later ⏵").min_size(c))
                            .on_hover_text("Move this page one place later (Shift + →)")
                            .clicked()
                        {
                            self.move_page(1);
                        }
                    });
                    if ui
                        .add(egui::Button::new("⇅  Reverse page order").min_size(cell(ui, 1)))
                        .on_hover_text("Put the last page first, e.g. for a stack scanned back to front")
                        .clicked()
                    {
                        self.reverse_pages();
                    }
                });
            }
            if doc.pages[self.page].blank {
                let note = if self.config.settings.skip_blank {
                    "This page looks blank – it will be left out when saving."
                } else {
                    "This page looks blank."
                };
                ui.colored_label(WARN, note);
            }
            ui.add_enabled_ui(!busy, |ui| {
                ui.horizontal(|ui| {
                    let c = cell(ui, 2);
                    if ui.add(egui::Button::new("🗑  Delete page").min_size(c)).on_hover_text("Remove this page from the scan (Delete key)").clicked() {
                        self.delete_current_page();
                    }
                    if ui
                        .add_enabled(!self.deleted.is_empty(), egui::Button::new("↶  Undo delete").min_size(c))
                        .on_hover_text("Bring back the last deleted page")
                        .clicked()
                    {
                        self.undo_delete();
                    }
                });
            });
            if !self.deleted.is_empty() {
                let n = self.deleted.len();
                ui.small(format!("{n} page{} deleted – not saved.", if n == 1 { "" } else { "s" }));
            }
            if self.can_add_pages() {
                let can_scan = !busy && self.selected_scanner().is_some() && self.caps_rx.is_none();
                if ui
                    .add_enabled(can_scan, egui::Button::new("📄  Scan next page").min_size(cell(ui, 1)))
                    .on_hover_text("Put the next page on the glass. It is added to the end of this document.")
                    .clicked()
                {
                    self.start_scan(ui.ctx(), true);
                }
            }
        });

        subpanel(ui, "Crop", |ui| {
            let found = doc.edges_found();
            let pages = doc.pages.len();
            ui.add_enabled_ui(!busy && found > 0, |ui| {
                let changed = ui
                    .checkbox(&mut self.config.settings.auto_crop, "Crop to detected page edges")
                    .on_hover_text("Straightens the page and removes the scanner background.")
                    .changed();
                if changed {
                    self.view.fit = true;
                }
            });
            if !doc.edges_detected {
                ui.small("Edge detection was off for this scan – the full scan area is used.");
            } else if found == 0 {
                ui.small("No page edges detected – the full scan area is used.");
            } else if found < pages {
                ui.small(format!("Edges detected on {found} of {pages} pages."));
            }
            let key = self.page_key(self.page);
            ui.add_enabled_ui(!busy, |ui| {
                ui.horizontal(|ui| {
                    let c = cell(ui, 2);
                    if self.crop_mode {
                        if ui.add(egui::Button::new("✔  Done").min_size(c)).on_hover_text("Finish cropping").clicked() {
                            self.crop_mode = false;
                            self.view.fit = true;
                        }
                    } else if ui.add(egui::Button::new("✂  Crop…").min_size(c)).on_hover_text("Cut away parts of this page").clicked() {
                        self.crop_mode = true;
                        self.view.fit = true;
                    }
                    let has_crop = self.manual_crops.contains_key(&key);
                    if ui.add_enabled(has_crop, egui::Button::new("Reset crop").min_size(c)).clicked() {
                        self.manual_crops.remove(&key);
                        self.view.fit = true;
                    }
                });
            });
            if self.crop_mode {
                ui.small("Drag the corners or edges of the frame to set the crop area. Drag inside the frame to move it.");
            }
        });

        subpanel(ui, "Color & contrast", |ui| {
            ui.add_enabled_ui(!busy, |ui| {
                ui.horizontal(|ui| {
                    ui.label("Color");
                    let s = &mut self.config.settings;
                    egui::ComboBox::from_id_salt("preview-color").selected_text(s.color.label()).show_ui(ui, |ui| {
                        for c in &self.caps.colors {
                            ui.selectable_value(&mut s.color, *c, c.label());
                        }
                    });
                });
            });
            let color = self.config.settings.color;
            self.tone_controls(ui, busy, color);
        });

        subpanel(ui, "Rotation", |ui| {
            ui.add_enabled_ui(!busy, |ui| {
                ui.horizontal(|ui| {
                    let c = cell(ui, 2);
                    if ui.add(egui::Button::new("⟲ 90°").min_size(c)).on_hover_text("Turn this page counter-clockwise (Shift+R)").clicked() {
                        self.turn_page(false);
                    }
                    if ui.add(egui::Button::new("⟳ 90°").min_size(c)).on_hover_text("Turn this page clockwise (R)").clicked() {
                        self.turn_page(true);
                    }
                });
                let mut rot = self.rotation(self.page);
                ui.horizontal(|ui| {
                    ui.label("Rotate");
                    ui.spacing_mut().slider_width = 150.0;
                    let slider = egui::Slider::new(&mut rot, -MAX_ROTATION..=MAX_ROTATION)
                        .step_by(0.05)
                        .fixed_decimals(2)
                        .suffix("°")
                        .clamping(egui::SliderClamping::Always);
                    if ui.add(slider).on_hover_text("Straighten the page; [ and ] turn by 0.1°").changed() {
                        self.set_rotation(rot);
                    }
                });
                ui.horizontal(|ui| {
                    let c = cell(ui, 3);
                    if ui.add(egui::Button::new("⟲ 0.1°").min_size(c)).on_hover_text("Turn counter-clockwise ([)").clicked() {
                        self.set_rotation(rot - 0.1);
                    }
                    if ui.add(egui::Button::new("⟳ 0.1°").min_size(c)).on_hover_text("Turn clockwise (])").clicked() {
                        self.set_rotation(rot + 0.1);
                    }
                    if ui.add_enabled(rot != 0.0, egui::Button::new("Reset").min_size(c)).clicked() {
                        self.set_rotation(0.0);
                    }
                });
                if ui
                    .checkbox(&mut self.config.show_grid, "Show grid")
                    .on_hover_text("Overlay a grid to check that lines of text run straight (G)")
                    .changed()
                {
                    ui.ctx().request_repaint();
                }
            });
        });
    }

    fn tone_slider(value: &mut f32, range: std::ops::RangeInclusive<f32>) -> egui::Slider<'_> {
        egui::Slider::new(value, range).step_by(1.0).fixed_decimals(0).clamping(egui::SliderClamping::Always)
    }

    /// Brightness / contrast for grayscale scans, threshold for black & white.
    fn tone_controls(&mut self, ui: &mut egui::Ui, busy: bool, color: ColorMode) {
        ui.add_enabled_ui(!busy, |ui| match color {
            ColorMode::Gray => {
                egui::Grid::new("tone").num_columns(2).spacing([10.0, 10.0]).show(ui, |ui| {
                    ui.spacing_mut().slider_width = 150.0;
                    let s = &mut self.config.settings;
                    ui.label("Brightness");
                    ui.add(Self::tone_slider(&mut s.brightness, -100.0..=100.0));
                    ui.end_row();
                    ui.label("Contrast");
                    ui.add(Self::tone_slider(&mut s.contrast, -100.0..=100.0));
                    ui.end_row();
                });
                let s = &mut self.config.settings;
                let changed = s.brightness != 0.0 || s.contrast != 0.0;
                let full = cell(ui, 1);
                if ui.add_enabled(changed, egui::Button::new("Reset brightness & contrast").min_size(full)).clicked() {
                    s.brightness = 0.0;
                    s.contrast = 0.0;
                }
                if s.auto_contrast {
                    ui.small("Added on top of the per-page Auto contrast.");
                }
            }
            ColorMode::BlackWhite => {
                let page = self.page;
                let default = self.default_threshold(page);
                let manual = self.thresholds.get(&page).copied();
                let mut level = f32::from(manual.unwrap_or(default));
                ui.horizontal(|ui| {
                    ui.label("Threshold");
                    ui.spacing_mut().slider_width = 150.0;
                    if ui
                        .add(Self::tone_slider(&mut level, 1.0..=254.0))
                        .on_hover_text("Pixels darker than this become black on this page. Lower = thinner, lighter text.")
                        .changed()
                    {
                        self.thresholds.insert(page, level.round() as u8);
                    }
                });
                ui.horizontal(|ui| {
                    let c = cell(ui, 2);
                    let reset = if self.config.settings.auto_contrast { "Automatic" } else { "Default" };
                    if ui
                        .add_enabled(manual.is_some(), egui::Button::new(reset).min_size(c))
                        .on_hover_text(format!("Back to the {} level for this page ({default})", reset.to_lowercase()))
                        .clicked()
                    {
                        self.thresholds.remove(&page);
                    }
                    let others = self.visible_pages();
                    if ui
                        .add_enabled(others.len() > 1, egui::Button::new("Apply to all").min_size(c))
                        .on_hover_text("Set this level on every page")
                        .clicked()
                    {
                        let t = level.round() as u8;
                        self.thresholds.extend(others.into_iter().map(|p| (p, t)));
                    }
                });
                ui.small(match (manual, self.config.settings.auto_contrast) {
                    (Some(_), _) => "Set by hand for this page.".to_string(),
                    (None, true) => "Chosen for this page by Auto contrast.".to_string(),
                    (None, false) => "Default level.".to_string(),
                });
            }
            ColorMode::Color if self.config.settings.auto_contrast => {
                ui.small("Contrast adjusted per page by Auto contrast.");
            }
            ColorMode::Color => {}
        });
    }

    fn save_section(&mut self, ui: &mut egui::Ui, busy: bool) {
        let Some(doc) = self.doc.clone() else {
            ui.weak("Choose file format, folder and name after scanning.");
            return;
        };
        let mut do_save = false;
        let mut do_discard = false;
        ui.add_enabled_ui(!busy, |ui| {
            let s = &mut self.config.settings;
            egui::Grid::new("output_settings").num_columns(2).spacing([12.0, 12.0]).show(ui, |ui| {
                ui.label("Format");
                ui.horizontal(|ui| {
                    for f in OutputFormat::ALL {
                        ui.selectable_value(&mut s.format, f, f.label());
                    }
                });
                ui.end_row();

                if s.format != OutputFormat::Png {
                    ui.label("Quality");
                    ui.add(egui::Slider::new(&mut s.jpeg_quality, 40..=100).text("JPEG"));
                    ui.end_row();
                }
            });
            if s.format == OutputFormat::Jpeg && s.color == ColorMode::BlackWhite {
                ui.colored_label(
                    WARN,
                    "JPEG has no black & white mode, so these files get large. PNG or PDF stores \
                     black & white pages at 1 bit per pixel – about ten times smaller.",
                );
            }
            let docs = doc.doc_count();
            if s.format == OutputFormat::Pdf && docs > 1 {
                ui.add_space(4.0);
                ui.checkbox(&mut s.combine_pdf, format!("Combine all {docs} documents into one PDF"))
                    .on_hover_text("Off: every document (sheet) is saved as its own PDF.");
            }
            let blank = doc.blank_count();
            if blank > 0 {
                ui.checkbox(
                    &mut s.skip_blank,
                    format!("Leave out {blank} blank page{}", if blank == 1 { "" } else { "s" }),
                );
            }
            if s.format == OutputFormat::Pdf {
                ui.add_space(4.0);
                ui.checkbox(&mut s.ocr, "Text recognition (searchable PDF)");
                if s.ocr {
                    ui.horizontal(|ui| {
                        ui.label("Languages");
                        ui.add(egui::TextEdit::singleline(&mut s.ocr_lang).desired_width(110.0))
                            .on_hover_text("Tesseract language codes, e.g. deu+eng");
                    });
                    if !self.ocr_available {
                        ui.colored_label(WARN, "tesseract not found – the PDF will have no text layer");
                    }
                }
            }

            ui.add_space(10.0);
            ui.label("Folder");
            ui.horizontal(|ui| {
                let folder = self
                    .config
                    .target_dir
                    .as_ref()
                    .map(|d| d.display().to_string())
                    .unwrap_or_else(|| "(not chosen)".into());
                if ui.button("Choose…").clicked() {
                    self.choose_folder();
                }
                ui.add(egui::Label::new(RichText::new(folder).monospace()).truncate());
            });

            ui.add_space(4.0);
            ui.label("Name");
            let ext = self.config.settings.format.extension();
            let count = output::output_groups_in(&doc, &self.config.settings, &self.deleted_set(), &self.order).len();
            ui.horizontal(|ui| {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(format!(".{ext}"));
                    let edit = ui.add(egui::TextEdit::singleline(&mut self.name).desired_width(f32::INFINITY));
                    if edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                        do_save = true;
                    }
                });
            });
            let clean = naming::sanitize(&self.name);
            if count == 0 {
                ui.colored_label(WARN, "All pages are deleted or blank – nothing to save.");
            } else if let (Some(dir), false) = (self.config.target_dir.clone(), clean.is_empty()) {
                let (targets, _) = self.plan_targets(&dir, count);
                let file = |p: &PathBuf| p.file_name().map(|f| f.to_string_lossy().to_string()).unwrap_or_default();
                let first_stem = targets[0].file_stem().map(|f| f.to_string_lossy().to_string()).unwrap_or_default();
                let summary = if count == 1 {
                    format!("Saves {}", file(&targets[0]))
                } else {
                    format!("Saves {count} files: {} … {}", file(&targets[0]), file(&targets[count - 1]))
                };
                // Without a collision the first file is "name" (or "name-p1" for page images).
                let expected = if count > 1 && self.config.settings.format != OutputFormat::Pdf {
                    format!("{clean}-p1")
                } else {
                    clean.clone()
                };
                let taken = first_stem != expected;
                if taken {
                    ui.colored_label(WARN, format!("“{clean}” exists – {}", summary.to_lowercase()));
                } else {
                    ui.small(summary);
                }
            }

            ui.add_space(8.0);
            let label = if self.saved_from_scan.is_empty() { "💾  Save now" } else { "💾  Save again" };
            let save = egui::Button::new(RichText::new(label).size(17.0)).min_size(Vec2::new(ui.available_width(), 38.0));
            if ui.add(save).clicked() {
                do_save = true;
            }
            if !self.saved_from_scan.is_empty() {
                let names: Vec<String> = self
                    .saved_from_scan
                    .iter()
                    .filter_map(|p| p.file_name().map(|f| f.to_string_lossy().to_string()))
                    .collect();
                let shown = if names.len() > 3 {
                    format!("{}, … ({} files)", names[..2].join(", "), names.len())
                } else {
                    names.join(", ")
                };
                ui.add(egui::Label::new(RichText::new(format!("✔ Saved: {shown}")).small()).wrap());
            }
            let (close, hint) = if self.saved_from_scan.is_empty() {
                ("Discard scan", "Throw away this scan without saving it")
            } else {
                ("Close scan", "Done with this scan – the saved files are kept")
            };
            if ui
                .add(egui::Button::new(close).min_size(Vec2::new(ui.available_width(), 28.0)))
                .on_hover_text(hint)
                .clicked()
            {
                do_discard = true;
            }
        });
        if do_save {
            self.start_save(ui.ctx());
        }
        if do_discard {
            let saved = !self.saved_from_scan.is_empty();
            self.discard_document();
            self.message = Some((if saved { "Scan closed." } else { "Scan discarded." }.into(), MsgKind::Info));
        }
    }

    fn status_section(&mut self, ui: &mut egui::Ui) {
        if self.job.is_some() {
            ui.add_space(SECTION_GAP);
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(&self.status);
            });
        }
        let Some((text, kind)) = self.message.clone() else { return };
        ui.add_space(SECTION_GAP);
        egui::Frame::group(ui.style()).show(ui, |ui| {
            let color = match kind {
                MsgKind::Info => ui.visuals().text_color(),
                MsgKind::Error => Color32::from_rgb(220, 60, 60),
            };
            let is_saved = text.starts_with("Saved");
            ui.add(egui::Label::new(RichText::new(text).color(color)).wrap());
            ui.horizontal(|ui| {
                if kind == MsgKind::Info && is_saved {
                    if let Some(path) = self.last_saved.clone() {
                        if ui.small_button("Show in folder").clicked() {
                            reveal(&path);
                        }
                    }
                }
                if ui.small_button("Dismiss").clicked() {
                    self.message = None;
                }
            });
        });
    }

    fn left_panel(&mut self, ui: &mut egui::Ui) {
        let busy = self.job.is_some();
        {
            let sp = ui.spacing_mut();
            sp.item_spacing = Vec2::new(10.0, 10.0);
            sp.button_padding = Vec2::new(10.0, 5.0);
            sp.interact_size.y = 26.0;
            sp.combo_width = 190.0;
        }
        ui.add_space(6.0);
        ui.spacing_mut().item_spacing.y = 4.0;
        self.section(ui, Section::Scanner, |app, ui| {
            ui.spacing_mut().item_spacing.y = 10.0;
            app.scanner_section(ui, busy)
        });
        self.section(ui, Section::Scan, |app, ui| {
            ui.spacing_mut().item_spacing.y = 10.0;
            app.scan_section(ui, busy)
        });
        self.section(ui, Section::Preview, |app, ui| {
            ui.spacing_mut().item_spacing.y = 10.0;
            app.preview_section(ui, busy)
        });
        self.section(ui, Section::Save, |app, ui| {
            ui.spacing_mut().item_spacing.y = 10.0;
            app.save_section(ui, busy)
        });
        ui.spacing_mut().item_spacing.y = 10.0;
        self.status_section(ui);
        ui.add_space(10.0);
    }

    // ---- preview ----------------------------------------------------------------

    /// Bar below the viewer: flipping through the pages and zooming. Neither
    /// changes the document, so they sit with the viewer rather than among
    /// the editing controls.
    fn viewer_bar(&mut self, ui: &mut egui::Ui) {
        let visible = self.visible_pages();
        let total = visible.len();
        let pos = visible.iter().position(|&p| p == self.page);
        let size = Vec2::new(36.0, ui.spacing().interact_size.y);
        ui.horizontal(|ui| {
            let has_page = pos.is_some();
            let pos = pos.unwrap_or(0);
            if ui
                .add_enabled(has_page && pos > 0, egui::Button::new("‹").min_size(size))
                .on_hover_text("Previous page (←)")
                .clicked()
            {
                self.step_page(-1);
            }
            let label = if has_page { format!("Page {} of {total}", pos + 1) } else { "No pages".into() };
            ui.add_sized(Vec2::new(110.0, size.y), egui::Label::new(RichText::new(label).strong()));
            if ui
                .add_enabled(has_page && pos + 1 < total, egui::Button::new("›").min_size(size))
                .on_hover_text("Next page (→)")
                .clicked()
            {
                self.step_page(1);
            }

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.add(egui::Button::new("100 %").min_size(Vec2::new(60.0, size.y))).on_hover_text("Actual pixels (1)").clicked() {
                    self.zoom_request = Some(1.0 / self.view.zoom);
                }
                if ui.add(egui::Button::new("Fit").min_size(Vec2::new(50.0, size.y))).on_hover_text("Fit page in window (0)").clicked() {
                    self.view.fit = true;
                }
                ui.add_space(8.0);
                if ui.add(egui::Button::new("+").min_size(size)).on_hover_text("Zoom in (+)").clicked() {
                    self.zoom_request = Some(1.25);
                }
                ui.add_sized(
                    Vec2::new(56.0, size.y),
                    egui::Label::new(RichText::new(format!("{:.0} %", self.view.zoom * 100.0)).strong()),
                )
                .on_hover_text("Drag to pan · pinch or ⌘/Ctrl + scroll to zoom · double-click toggles fit");
                if ui.add(egui::Button::new("−").min_size(size)).on_hover_text("Zoom out (−)").clicked() {
                    self.zoom_request = Some(1.0 / 1.25);
                }
            });
        });
    }

    fn texture(&mut self, ctx: &egui::Context, i: usize, crop: bool) -> Option<(egui::TextureId, Vec2)> {
        let doc = self.doc.clone()?;
        let key = (i, crop && doc.pages[i].cropped.is_some());
        let tone = self.page_tone(i);
        let turns = self.turns(i);
        if self.textures.get(&key).is_none_or(|t| t.tone != tone || t.turns != turns) {
            let img = tone.apply(doc.page(i, key.1));
            let img = match turns {
                0 => img,
                n => std::borrow::Cow::Owned(output::turn_quarters(&img, n)),
            };
            let size = Vec2::new(img.width() as f32, img.height() as f32);
            let max_side = ctx.input(|inp| inp.max_texture_side) as u32;
            let rgba = if img.width().max(img.height()) > max_side {
                img.resize(max_side, max_side, image::imageops::FilterType::Triangle).to_rgba8()
            } else {
                img.to_rgba8()
            };
            let color = egui::ColorImage::from_rgba_unmultiplied([rgba.width() as usize, rgba.height() as usize], rgba.as_raw());
            let options = TextureOptions::LINEAR.with_mipmap_mode(Some(egui::TextureFilter::Linear));
            let handle = ctx.load_texture(format!("page-{i}-{}", key.1), color, options);
            self.textures.insert(key, PageTexture { handle, tone, turns, size });
        }
        self.textures.get(&key).map(|t| (t.handle.id(), t.size))
    }

    fn zoom_at(&mut self, viewport: Rect, anchor: egui::Pos2, factor: f32) {
        let new_zoom = (self.view.zoom * factor).clamp(0.02, 16.0);
        let factor = new_zoom / self.view.zoom;
        let center = viewport.center() + self.view.pan;
        let new_center = anchor + (center - anchor) * factor;
        self.view.pan = new_center - viewport.center();
        self.view.zoom = new_zoom;
        self.view.fit = false;
    }

    fn preview(&mut self, ui: &mut egui::Ui) {
        if self.deleted.contains(&self.page) {
            ui.centered_and_justified(|ui| {
                ui.label(RichText::new("All pages are deleted. Use “Undo delete” to bring them back.").size(16.0).weak());
            });
            return;
        }
        let ctx = ui.ctx().clone();
        let crop = self.config.settings.auto_crop;
        let Some((tex, full_size)) = self.texture(&ctx, self.page, crop) else { return };
        let key = self.page_key(self.page);
        let mut crop_rect = self.manual_crop(self.page);
        // Outside crop mode only the cropped part is shown (via texture coordinates).
        let (uv, img_size) = if self.crop_mode {
            (Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)), full_size)
        } else {
            (crop_rect, full_size * crop_rect.size())
        };
        let (rect, resp) = ui.allocate_exact_size(ui.available_size(), Sense::click_and_drag());
        ui.painter().rect_filled(rect, 0.0, ui.visuals().extreme_bg_color);

        if self.view.fit {
            self.view.zoom = ((rect.width() - 32.0) / img_size.x).min((rect.height() - 32.0) / img_size.y).max(0.01);
            self.view.pan = Vec2::ZERO;
        }

        if resp.hovered() {
            let (zoom_delta, scroll, pointer) = ui.input(|i| (i.zoom_delta(), i.smooth_scroll_delta, i.pointer.hover_pos()));
            let anchor = pointer.unwrap_or(rect.center());
            if (zoom_delta - 1.0).abs() > 1e-4 {
                self.zoom_at(rect, anchor, zoom_delta);
            } else if scroll != Vec2::ZERO {
                self.view.pan += scroll;
                self.view.fit = false;
            }
            let (plus, minus, zero, one) = ui.input(|i| {
                (
                    i.key_pressed(egui::Key::Plus) || i.key_pressed(egui::Key::Equals),
                    i.key_pressed(egui::Key::Minus),
                    i.key_pressed(egui::Key::Num0),
                    i.key_pressed(egui::Key::Num1),
                )
            });
            if plus {
                self.zoom_request = Some(1.25);
            }
            if minus {
                self.zoom_request = Some(1.0 / 1.25);
            }
            if zero {
                self.view.fit = true;
            }
            if one {
                self.zoom_request = Some(1.0 / self.view.zoom);
            }
            let typing = ctx.memory(|m| m.focused().is_some());
            if !typing {
                let (left, right, shift) = ui.input(|i| {
                    (i.key_pressed(egui::Key::ArrowLeft), i.key_pressed(egui::Key::ArrowRight), i.modifiers.shift)
                });
                let delta = i64::from(right) - i64::from(left);
                if delta != 0 {
                    if shift {
                        self.move_page(delta);
                    } else {
                        self.step_page(delta);
                    }
                }
                if ui.input(|i| i.key_pressed(egui::Key::Delete) || i.key_pressed(egui::Key::Backspace)) {
                    self.delete_current_page();
                }
                let (ccw, cw, grid, turn, shift) = ui.input(|i| {
                    (
                        i.key_pressed(egui::Key::OpenBracket),
                        i.key_pressed(egui::Key::CloseBracket),
                        i.key_pressed(egui::Key::G),
                        i.key_pressed(egui::Key::R),
                        i.modifiers.shift,
                    )
                });
                if turn {
                    self.turn_page(!shift);
                }
                if ccw || cw {
                    let rot = self.rotation(self.page);
                    self.set_rotation(rot + if cw { 0.1 } else { -0.1 });
                }
                if grid {
                    self.config.show_grid = !self.config.show_grid;
                }
            }
        }
        if resp.dragged() {
            self.view.pan += resp.drag_delta();
            self.view.fit = false;
        }
        if resp.double_clicked() {
            if self.view.fit {
                let anchor = resp.interact_pointer_pos().unwrap_or(rect.center());
                self.zoom_at(rect, anchor, 1.0 / self.view.zoom);
            } else {
                self.view.fit = true;
            }
        }
        if let Some(f) = self.zoom_request.take() {
            self.zoom_at(rect, rect.center(), f);
        }
        if resp.dragged() {
            ctx.set_cursor_icon(egui::CursorIcon::Grabbing);
        } else if resp.hovered() {
            ctx.set_cursor_icon(egui::CursorIcon::Grab);
        }

        let img_rect = Rect::from_center_size(rect.center() + self.view.pan, img_size * self.view.zoom);
        let painter = ui.painter_at(rect);
        painter.rect_filled(img_rect.translate(Vec2::new(3.0, 3.0)), 0.0, Color32::from_black_alpha(60));
        let rotation = self.rotation(self.page);
        if rotation == 0.0 {
            painter.image(tex, img_rect, uv, Color32::WHITE);
        } else {
            // Draw the whole page turned around its centre, clipped to the shown
            // area; uncovered corners are white, as in the saved file.
            let full = full_size * self.view.zoom;
            let full_min = img_rect.min - Vec2::new(uv.min.x * full.x, uv.min.y * full.y);
            let full_rect = Rect::from_min_size(full_min, full);
            let clipped = painter.with_clip_rect(img_rect.intersect(rect));
            clipped.rect_filled(img_rect, 0.0, Color32::WHITE);
            clipped.add(rotated_mesh(tex, full_rect, rotation));
        }
        if self.config.show_grid {
            draw_grid(&painter, img_rect.intersect(rect), img_rect.center());
        }

        if self.crop_mode {
            if crop_frame(ui, rect, img_rect, &mut crop_rect) {
                if crop_rect.width() > 0.999 && crop_rect.height() > 0.999 {
                    self.manual_crops.remove(&key);
                } else {
                    self.manual_crops.insert(key, crop_rect);
                }
            }
        }
    }
}

/// The page texture drawn into `rect`, turned clockwise by `degrees` around its centre.
/// A titled, framed group of related controls inside a sidebar section.
/// Gives buttons a visible outline in both themes and, in the dark theme, a
/// fill that stays darker than the subpanel bars.
fn apply_style(ctx: &egui::Context) {
    ctx.all_styles_mut(|style| {
        let dark = style.visuals.dark_mode;
        let w = &mut style.visuals.widgets;
        let (fill, hover, active, stroke, hover_stroke) = if dark {
            (50, 62, 74, 82, 120)
        } else {
            (246, 234, 222, 165, 120)
        };
        w.inactive.weak_bg_fill = Color32::from_gray(fill);
        w.inactive.bg_stroke = egui::Stroke::new(1.0, Color32::from_gray(stroke));
        w.hovered.weak_bg_fill = Color32::from_gray(hover);
        w.hovered.bg_stroke = egui::Stroke::new(1.0, Color32::from_gray(hover_stroke));
        w.active.weak_bg_fill = Color32::from_gray(active);
        for v in [&mut w.inactive, &mut w.hovered, &mut w.active] {
            v.corner_radius = egui::CornerRadius::same(6);
        }
    });
}

/// Size of one of `n` equal cells spanning the full width of `ui`. Rows of
/// buttons use it so they line up across the panel: two buttons take half
/// the width each, three a third, a single button all of it.
fn cell(ui: &egui::Ui, n: usize) -> Vec2 {
    let gap = ui.spacing().item_spacing.x;
    let w = ((ui.available_width() - gap * (n as f32 - 1.0)) / n as f32).floor();
    Vec2::new(w.max(0.0), ui.spacing().interact_size.y)
}

/// A group of related controls inside a sidebar section, headed by a dark
/// grey bar carrying its title.
fn subpanel(ui: &mut egui::Ui, title: &str, add: impl FnOnce(&mut egui::Ui)) {
    ui.add_space(4.0);
    ui.vertical(|ui| {
        ui.spacing_mut().item_spacing.y = 8.0;
        // Flat, full width and more prominent than any button, with an accent
        // stripe on the left, so a bar never reads as something to click.
        let fill = if ui.visuals().dark_mode { SUBPANEL_BAR_DARK } else { SUBPANEL_BAR_LIGHT };
        let bar = egui::Frame::new()
            .fill(fill)
            .inner_margin(egui::Margin { left: 14, right: 8, top: 7, bottom: 7 })
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(RichText::new(title).size(16.0).strong().color(SUBPANEL_TITLE));
            });
        let r = bar.response.rect;
        ui.painter().rect_filled(Rect::from_min_size(r.min, Vec2::new(5.0, r.height())), 0.0, SUBPANEL_ACCENT);
        egui::Frame::new().inner_margin(egui::Margin::symmetric(4, 0)).show(ui, |ui| {
            ui.set_width(ui.available_width());
            add(ui);
        });
    });
}

fn rotated_mesh(tex: egui::TextureId, rect: Rect, degrees: f32) -> egui::Shape {
    let (s, c) = degrees.to_radians().sin_cos();
    let center = rect.center();
    let turn = |p: egui::Pos2| {
        let d = p - center;
        center + Vec2::new(d.x * c - d.y * s, d.x * s + d.y * c)
    };
    let mut mesh = egui::Mesh::with_texture(tex);
    let corners = [rect.left_top(), rect.right_top(), rect.right_bottom(), rect.left_bottom()];
    let uvs = [egui::pos2(0.0, 0.0), egui::pos2(1.0, 0.0), egui::pos2(1.0, 1.0), egui::pos2(0.0, 1.0)];
    for (p, uv) in corners.into_iter().zip(uvs) {
        mesh.vertices.push(egui::epaint::Vertex { pos: turn(p), uv, color: Color32::WHITE });
    }
    mesh.add_triangle(0, 1, 2);
    mesh.add_triangle(0, 2, 3);
    egui::Shape::mesh(mesh)
}

/// Overlays a square grid on `area`, aligned to `origin`, with every fifth
/// line drawn stronger.
fn draw_grid(painter: &egui::Painter, area: Rect, origin: egui::Pos2) {
    if !area.is_positive() {
        return;
    }
    let thin = egui::Stroke::new(1.0, Color32::from_rgba_unmultiplied(0, 140, 255, 70));
    let thick = egui::Stroke::new(1.0, Color32::from_rgba_unmultiplied(0, 140, 255, 150));
    let first = |min: f32, o: f32| ((min - o) / GRID_SPACING).ceil() as i64;
    let mut k = first(area.min.x, origin.x);
    loop {
        let x = origin.x + k as f32 * GRID_SPACING;
        if x > area.max.x {
            break;
        }
        let x = x.round() + 0.5;
        painter.line_segment([egui::pos2(x, area.min.y), egui::pos2(x, area.max.y)], if k % 5 == 0 { thick } else { thin });
        k += 1;
    }
    let mut k = first(area.min.y, origin.y);
    loop {
        let y = origin.y + k as f32 * GRID_SPACING;
        if y > area.max.y {
            break;
        }
        let y = y.round() + 0.5;
        painter.line_segment([egui::pos2(area.min.x, y), egui::pos2(area.max.x, y)], if k % 5 == 0 { thick } else { thin });
        k += 1;
    }
}

/// Draws the interactive crop frame over the page shown in `img_rect`.
/// `crop` is normalised (0…1) to the page; returns true if it was changed.
fn crop_frame(ui: &mut egui::Ui, clip: Rect, img_rect: Rect, crop: &mut Rect) -> bool {
    const MIN: f32 = 0.03;
    const HANDLE: f32 = 18.0;
    let to_screen = |p: egui::Pos2| img_rect.min + p.to_vec2() * img_rect.size();
    let frame = Rect::from_min_max(to_screen(crop.min), to_screen(crop.max));
    let id = ui.id().with("crop_frame");
    let mut changed = false;
    let mut c = *crop;

    // (position, affects left, top, right, bottom, cursor)
    use egui::CursorIcon as C;
    let handles = [
        (frame.left_top(), true, true, false, false, C::ResizeNwSe),
        (frame.right_top(), false, true, true, false, C::ResizeNeSw),
        (frame.right_bottom(), false, false, true, true, C::ResizeNwSe),
        (frame.left_bottom(), true, false, false, true, C::ResizeNeSw),
        (frame.center_top(), false, true, false, false, C::ResizeVertical),
        (frame.center_bottom(), false, false, false, true, C::ResizeVertical),
        (frame.left_center(), true, false, false, false, C::ResizeHorizontal),
        (frame.right_center(), false, false, true, false, C::ResizeHorizontal),
    ];

    // Moving the whole frame (registered first so the handles stay on top).
    let body = ui.interact(frame.shrink(HANDLE / 2.0), id.with("body"), Sense::drag());
    if body.hovered() || body.dragged() {
        ui.ctx().set_cursor_icon(C::Move);
    }
    if body.dragged() {
        let d = body.drag_delta() / img_rect.size();
        let size = c.size();
        let min = (c.min + d).clamp(egui::pos2(0.0, 0.0), egui::pos2(1.0 - size.x, 1.0 - size.y));
        c = Rect::from_min_size(min, size);
        changed = true;
    }

    for (i, (pos, l, t, r, b, cursor)) in handles.iter().enumerate() {
        let resp = ui.interact(Rect::from_center_size(*pos, Vec2::splat(HANDLE)), id.with(i), Sense::drag());
        if resp.hovered() || resp.dragged() {
            ui.ctx().set_cursor_icon(*cursor);
        }
        if resp.dragged() {
            let d = resp.drag_delta() / img_rect.size();
            if *l {
                c.min.x = (c.min.x + d.x).clamp(0.0, c.max.x - MIN);
            }
            if *t {
                c.min.y = (c.min.y + d.y).clamp(0.0, c.max.y - MIN);
            }
            if *r {
                c.max.x = (c.max.x + d.x).clamp(c.min.x + MIN, 1.0);
            }
            if *b {
                c.max.y = (c.max.y + d.y).clamp(c.min.y + MIN, 1.0);
            }
            changed = true;
        }
    }
    if changed {
        *crop = c;
    }

    // Draw: darken everything outside the frame, then the frame and its handles.
    let frame = Rect::from_min_max(to_screen(c.min), to_screen(c.max));
    let painter = ui.painter_at(clip);
    let shade = Color32::from_black_alpha(150);
    painter.rect_filled(Rect::from_min_max(img_rect.min, egui::pos2(img_rect.max.x, frame.min.y)), 0.0, shade);
    painter.rect_filled(Rect::from_min_max(egui::pos2(img_rect.min.x, frame.max.y), img_rect.max), 0.0, shade);
    painter.rect_filled(Rect::from_min_max(egui::pos2(img_rect.min.x, frame.min.y), egui::pos2(frame.min.x, frame.max.y)), 0.0, shade);
    painter.rect_filled(Rect::from_min_max(egui::pos2(frame.max.x, frame.min.y), egui::pos2(img_rect.max.x, frame.max.y)), 0.0, shade);
    painter.rect_stroke(frame, 0.0, egui::Stroke::new(2.0, Color32::WHITE), egui::StrokeKind::Middle);
    // rule-of-thirds guides
    let guide = egui::Stroke::new(1.0, Color32::from_white_alpha(70));
    for k in 1..3 {
        let x = frame.min.x + frame.width() * k as f32 / 3.0;
        let y = frame.min.y + frame.height() * k as f32 / 3.0;
        painter.line_segment([egui::pos2(x, frame.min.y), egui::pos2(x, frame.max.y)], guide);
        painter.line_segment([egui::pos2(frame.min.x, y), egui::pos2(frame.max.x, y)], guide);
    }
    for pos in [
        frame.left_top(),
        frame.right_top(),
        frame.right_bottom(),
        frame.left_bottom(),
        frame.center_top(),
        frame.center_bottom(),
        frame.left_center(),
        frame.right_center(),
    ] {
        let r = Rect::from_center_size(pos, Vec2::splat(10.0));
        painter.rect_filled(r, 2.0, Color32::WHITE);
        painter.rect_stroke(r, 2.0, egui::Stroke::new(1.0, Color32::from_gray(60)), egui::StrokeKind::Outside);
    }
    changed
}

fn reveal(path: &Path) {
    #[cfg(target_os = "macos")]
    let _ = std::process::Command::new("open").arg("-R").arg(path).spawn();
    #[cfg(target_os = "windows")]
    let _ = std::process::Command::new("explorer").arg(format!("/select,{}", path.display())).spawn();
    #[cfg(all(unix, not(target_os = "macos")))]
    if let Some(dir) = path.parent() {
        let _ = std::process::Command::new("xdg-open").arg(dir).spawn();
    }
}

impl eframe::App for ScanApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.draw(ui);
    }
}

impl ScanApp {
    /// Draws one frame; returns the width of the control panel.
    fn draw(&mut self, ui: &mut egui::Ui) -> f32 {
        let ctx = ui.ctx().clone();
        self.poll_background(&ctx);

        let panel = egui::Panel::left("controls")
            .resizable(true)
            .default_size(340.0)
            .size_range(300.0..=560.0)
            .show(ui, |ui| {
                egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                    egui::Frame::new().inner_margin(egui::Margin::symmetric(8, 0)).show(ui, |ui| self.left_panel(ui));
                });
            });

        if self.doc.is_some() {
            egui::Panel::bottom("viewer_bar")
                .frame(egui::Frame::side_top_panel(ui.style()).inner_margin(egui::Margin::symmetric(10, 6)))
                .show(ui, |ui| self.viewer_bar(ui));
        }

        egui::CentralPanel::default().show(ui, |ui| {
            if self.doc.is_some() {
                self.preview(ui);
            } else {
                ui.centered_and_justified(|ui| {
                    if self.job.is_some() {
                        ui.label(RichText::new(format!("⏳  {}", self.status)).size(18.0));
                    } else {
                        ui.label(RichText::new("Choose a scanner and settings on the left, then click “Scan now”.").size(16.0).weak());
                    }
                });
            }
        });

        if self.config != self.saved_config {
            if self.persist {
                self.config.save();
            }
            self.saved_config = self.config.clone();
        }
        panel.response.rect.width()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::output::ScannedPage;

    fn run_frames(app: &mut ScanApp, ctx: &egui::Context, frames: usize) -> Vec<f32> {
        (0..frames)
            .map(|_| {
                let input = egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1200.0, 820.0))),
                    ..Default::default()
                };
                let mut width = 0.0;
                let _ = ctx.run_ui(input, |ui| width = app.draw(ui));
                width
            })
            .collect()
    }

    #[test]
    fn delete_and_undo_pages() {
        let mut app = ScanApp::with_config(Config::default());
        app.persist = false;
        let page = || ScannedPage {
            full: image::DynamicImage::ImageRgb8(image::RgbImage::new(20, 30)),
            cropped: None,
            blank: false,
        };
        // 2 sheets, duplex: pages 0/1 and 2/3.
        app.show_document(ScannedDocument::new((0..4).map(|_| page()).collect(), 75, 2).unwrap());
        assert_eq!(app.visible_docs(), vec![vec![0, 1], vec![2, 3]]);

        app.delete_current_page(); // deletes the front of sheet 1
        assert_eq!(app.page, 1);
        assert_eq!(app.visible_docs(), vec![vec![1], vec![2, 3]]);
        // Fronts and backs form one sequence: 1, 2, 3.
        assert_eq!(app.visible_pages(), vec![1, 2, 3]);
        app.step_page(1);
        assert_eq!(app.page, 2);
        app.step_page(5);
        assert_eq!(app.page, 3, "stops at the last page");
        app.step_page(-1);
        assert_eq!(app.page, 2);

        app.delete_current_page();
        app.delete_current_page();
        assert_eq!(app.page, 1, "falls back to the previous page");
        app.delete_current_page();
        assert!(app.visible_docs().is_empty());

        app.undo_delete();
        assert_eq!(app.page, 1);
        assert_eq!(app.visible_docs(), vec![vec![1]]);
    }

    #[test]
    fn rearrange_and_reverse_pages() {
        let mut app = ScanApp::with_config(Config::default());
        app.persist = false;
        let page = || ScannedPage {
            full: image::DynamicImage::ImageRgb8(image::RgbImage::new(20, 30)),
            cropped: None,
            blank: false,
        };
        app.show_document(ScannedDocument::new((0..4).map(|_| page()).collect(), 75, 1).unwrap());
        assert_eq!(app.visible_pages(), vec![0, 1, 2, 3]);
        app.move_page(1);
        assert_eq!(app.visible_pages(), vec![1, 0, 2, 3], "page 0 moved one place later");
        assert_eq!(app.page, 0, "the moved page stays selected");
        app.move_page(-5);
        assert_eq!(app.visible_pages(), vec![0, 1, 2, 3], "stops at the start");
        app.reverse_pages();
        assert_eq!(app.visible_pages(), vec![3, 2, 1, 0]);
        // Moving skips deleted pages; they come back where they were.
        app.go_to_page(3);
        app.deleted.push(2);
        app.move_page(1);
        assert_eq!(app.visible_pages(), vec![1, 3, 0]);
        app.undo_delete();
        assert_eq!(app.visible_pages(), vec![1, 2, 3, 0]);
        // A new scan starts in scan order again.
        app.show_document(ScannedDocument::new((0..2).map(|_| page()).collect(), 75, 1).unwrap());
        assert_eq!(app.visible_pages(), vec![0, 1]);
    }

    #[test]
    fn panel_width_is_stable() {
        let mut app = ScanApp::with_config(Config::default());
        app.persist = false;
        app.scanners = vec![ScannerInfo {
            id: "x".into(),
            name: "A scanner with a really very extremely long model name for testing".into(),
            backend: scanner::Backend::Escl { base: "http://localhost/eSCL".into() },
        }];
        app.config.scanner_id = Some("x".into());
        app.config.target_dir = Some(std::env::temp_dir().join("a/very/long/folder/path/that/does/not/fit/into/the/panel"));
        let ctx = egui::Context::default();

        // Before scanning.
        let w = run_frames(&mut app, &ctx, 30);
        assert!(w.windows(2).all(|p| (p[0] - p[1]).abs() < 0.5), "width changed: {w:?}");

        // After scanning, with a long message and a multi-page document.
        let page = || ScannedPage {
            full: image::DynamicImage::ImageRgb8(image::RgbImage::new(200, 300)),
            cropped: None,
            blank: false,
        };
        let doc = ScannedDocument::new(vec![page(), page()], 150, 1).unwrap();
        app.show_document(doc);
        app.config.settings.format = OutputFormat::Jpeg;
        app.name = "a_long_document_name_that_goes_on_and_on_and_on".into();
        app.message = Some(("x".repeat(400), MsgKind::Error));
        let w2 = run_frames(&mut app, &ctx, 60);
        assert!(w2.windows(2).all(|p| (p[0] - p[1]).abs() < 0.5), "width changed: {w2:?}");
        assert!(w2[59] <= 560.0, "{}", w2[59]);

        // With a rotated page and the grid shown.
        app.set_rotation(-3.3);
        app.config.show_grid = true;
        let w3 = run_frames(&mut app, &ctx, 30);
        assert!(w3.iter().all(|w| (w - w2[59]).abs() < 0.5), "width changed: {w3:?}");
    }

    #[test]
    fn quarter_turns_turn_page_and_crop() {
        let mut app = ScanApp::with_config(Config::default());
        app.persist = false;
        let page = || ScannedPage {
            full: image::DynamicImage::ImageRgb8(image::RgbImage::new(20, 30)),
            cropped: None,
            blank: false,
        };
        app.show_document(ScannedDocument::new(vec![page(), page()], 75, 1).unwrap());
        let key = app.page_key(0);
        let crop = Rect::from_min_max(egui::pos2(0.1, 0.2), egui::pos2(0.5, 0.9));
        app.manual_crops.insert(key, crop);

        app.turn_page(true);
        assert_eq!(app.turns(0), 1);
        let r = app.manual_crops[&key];
        assert!((r.min.x - 0.1).abs() < 1e-6 && (r.min.y - 0.1).abs() < 1e-6, "{r:?}");
        assert!((r.max.x - 0.8).abs() < 1e-6 && (r.max.y - 0.5).abs() < 1e-6, "{r:?}");

        // The preview texture is turned: 30 × 20.
        let ctx = egui::Context::default();
        let _ = ctx.run_ui(egui::RawInput::default(), |_| {});
        let (_, size) = app.texture(&ctx, 0, false).unwrap();
        assert_eq!(size, Vec2::new(30.0, 20.0));

        app.turn_page(false);
        assert_eq!(app.turns(0), 0);
        assert!(app.quarter_turns.is_empty());
        let r = app.manual_crops[&key];
        assert!((r.min - crop.min).length() < 1e-6 && (r.max - crop.max).length() < 1e-6, "back to the original crop");

        app.turn_page(false);
        assert_eq!(app.turns(0), 3);
        assert_eq!(app.turns(1), 0, "other pages are not affected");
    }

    #[test]
    fn rotation_per_page_is_clamped() {
        let mut app = ScanApp::with_config(Config::default());
        app.persist = false;
        let page = || ScannedPage {
            full: image::DynamicImage::ImageRgb8(image::RgbImage::new(20, 30)),
            cropped: None,
            blank: false,
        };
        app.show_document(ScannedDocument::new(vec![page(), page()], 75, 1).unwrap());
        app.set_rotation(1.234);
        assert_eq!(app.rotation(0), 1.23);
        app.set_rotation(9.0);
        assert_eq!(app.rotation(0), MAX_ROTATION);
        app.set_rotation(-9.0);
        assert_eq!(app.rotation(0), -MAX_ROTATION);
        assert_eq!(app.rotation(1), 0.0, "other pages are not affected");
        app.set_rotation(0.0);
        assert!(app.rotations.is_empty());
    }

    #[test]
    fn start_file_sets_folder_and_name() {
        let dir = tempfile::tempdir().unwrap();
        let page = || ScannedPage {
            full: image::DynamicImage::ImageRgb8(image::RgbImage::new(20, 30)),
            cropped: None,
            blank: false,
        };

        // A file that does not exist yet: its name is used as is.
        let mut app = ScanApp::with_config(Config::default());
        app.persist = false;
        app.apply_start_file(&dir.path().join("Rechnung Mai.pdf"));
        assert_eq!(app.config.target_dir.as_deref(), Some(dir.path()));
        app.show_document(ScannedDocument::new(vec![page()], 75, 1).unwrap());
        assert_eq!(app.name, naming::sanitize("Rechnung Mai"));
        app.discard_document();
        app.config.last_name = app.name.clone(); // as after saving
        app.show_document(ScannedDocument::new(vec![page()], 75, 1).unwrap());
        assert_ne!(app.name, naming::sanitize("Rechnung Mai"), "only the first scan uses it");

        // An existing file: the next name in its sequence.
        std::fs::write(dir.path().join("invoice3.pdf"), b"x").unwrap();
        let mut app = ScanApp::with_config(Config::default());
        app.persist = false;
        app.apply_start_file(&dir.path().join("invoice3.pdf"));
        assert_eq!(app.config.last_name, "invoice3");
        app.show_document(ScannedDocument::new(vec![page()], 75, 1).unwrap());
        assert_eq!(app.name, "invoice4");

        // A folder only sets the save folder.
        let mut app = ScanApp::with_config(Config::default());
        app.persist = false;
        app.config.last_name = "doc".into();
        app.apply_start_file(dir.path());
        assert_eq!(app.config.target_dir.as_deref(), Some(dir.path()));
        assert_eq!(app.config.last_name, "doc");
    }

    #[test]
    fn tone_follows_colour_mode() {
        let mut app = ScanApp::with_config(Config::default());
        app.persist = false;
        let text_page = |paper: u8, ink: u8| {
            let mut img = image::RgbImage::from_pixel(200, 280, image::Rgb([paper; 3]));
            for y in (40..240).step_by(20) {
                for x in 30..170 {
                    for dy in 0..4 {
                        img.put_pixel(x, y + dy, image::Rgb([ink; 3]));
                    }
                }
            }
            processing::process_page(img, true)
        };
        // A crisp page and a dull one (gray paper, faded text).
        let doc = ScannedDocument::new(vec![text_page(240, 40), text_page(190, 110)], 75, 1).unwrap();
        app.config.settings.color = ColorMode::BlackWhite;
        assert!(app.config.settings.auto_contrast, "on by default");
        app.show_document(doc);
        assert!(matches!(app.doc.as_ref().unwrap().pages[0].full, image::DynamicImage::ImageRgb8(_)), "kept in colour");

        // Auto contrast: a threshold for each page on its own.
        let Tone::Threshold(t0) = app.page_tone(0) else { panic!() };
        let Tone::Threshold(t1) = app.page_tone(1) else { panic!() };
        assert!((40..240).contains(&t0) && (110..190).contains(&t1) && t0 != t1, "{t0} {t1}");
        // Without it, one level (set by hand) for all pages.
        app.config.settings.auto_contrast = false;
        assert_eq!(app.page_tone(0), Tone::Threshold(processing::DEFAULT_THRESHOLD));
        // A level set by hand applies to that page only, on top of either.
        app.thresholds.insert(1, 77);
        assert_eq!(app.page_tone(1), Tone::Threshold(77));
        assert_eq!(app.page_tone(0), Tone::Threshold(processing::DEFAULT_THRESHOLD), "other pages unchanged");
        app.config.settings.auto_contrast = true;
        assert_eq!(app.page_tone(1), Tone::Threshold(77), "kept with Auto contrast");
        assert_eq!(app.page_tone(0), Tone::Threshold(t0));
        app.config.settings.auto_contrast = false;
        app.thresholds.insert(0, 77);

        // Preview textures follow the tone; the panel renders and keeps its width.
        let ctx = egui::Context::default();
        let w = run_frames(&mut app, &ctx, 3);
        assert_eq!(app.textures.values().next().unwrap().tone, Tone::Threshold(77));
        app.thresholds.clear();
        app.config.settings.auto_contrast = true;
        let w2 = run_frames(&mut app, &ctx, 3);
        assert_eq!(app.textures.values().next().unwrap().tone, Tone::Threshold(t0));
        assert_eq!(w, w2);

        // Grayscale: per-page levels, then brightness and contrast on top.
        app.config.settings.color = ColorMode::Gray;
        let Tone::Adjust { levels: l0, .. } = app.page_tone(0) else { panic!() };
        let Tone::Adjust { levels: l1, brightness, .. } = app.page_tone(1) else { panic!() };
        assert_eq!(brightness, 0.0);
        assert!(l1.black > l0.black && l1.white < l0.white, "dull page is stretched more: {l0:?} {l1:?}");
        let dull = app.page_tone(1).apply(app.doc.as_ref().unwrap().page(1, false)).into_owned().into_luma8();
        assert!(dull.get_pixel(100, 10).0[0] >= 250 && dull.get_pixel(100, 41).0[0] <= 5, "white paper, black text");
        app.config.settings.brightness = 10.0;
        assert_eq!(app.page_tone(0), Tone::Adjust { brightness: 10.0, contrast: 0.0, levels: l0 });
        app.config.settings.auto_contrast = false;
        assert_eq!(app.page_tone(0), Tone::Adjust { brightness: 10.0, contrast: 0.0, levels: processing::Levels::NONE });
        run_frames(&mut app, &ctx, 2);

        // Colour: unchanged without auto contrast, stretched per page with it.
        app.config.settings.color = ColorMode::Color;
        assert_eq!(app.page_tone(0), Tone::None);
        app.config.settings.auto_contrast = true;
        assert_eq!(app.page_tone(1), Tone::Levels(l1));
        assert_eq!(app.page_tone(1).apply(app.doc.as_ref().unwrap().page(1, false)).color(), image::ColorType::Rgb8);
        run_frames(&mut app, &ctx, 2);
    }


    #[test]
    fn auto_rotate_straightens_all_pages() {
        let mut app = ScanApp::with_config(Config::default());
        app.persist = false;
        // A page of text lines, tilted clockwise by `tilt` degrees.
        let tilted_page = |tilt: f32| {
            let mut img = image::RgbImage::from_pixel(800, 1100, image::Rgb([240, 240, 240]));
            for y in (100..1000).step_by(30) {
                for x in (80..720).filter(|x| x % 14 < 9) {
                    for dy in 0..8 {
                        img.put_pixel(x, y + dy, image::Rgb([30, 30, 30]));
                    }
                }
            }
            let img = output::rotate_degrees(&image::DynamicImage::ImageRgb8(img), tilt, false).into_rgb8();
            processing::process_page(img, false)
        };
        let blank = processing::process_page(image::RgbImage::from_pixel(800, 1100, image::Rgb([240, 240, 240])), false);
        let mut doc = ScannedDocument::new(vec![tilted_page(2.0), tilted_page(-1.2), blank], 75, 1).unwrap();
        doc.detect_skew(MAX_ROTATION, &|_| {});
        assert_eq!(doc.skewed_count(), 2);
        app.show_document(doc);
        assert!((app.rotation(0) + 2.0).abs() <= 0.1, "{}", app.rotation(0));
        assert!((app.rotation(1) - 1.2).abs() <= 0.1, "{}", app.rotation(1));
        assert_eq!(app.rotation(2), 0.0, "blank page is left alone");
        assert!(app.message.as_ref().unwrap().0.contains("Straightened 2 pages."));
    }

    #[test]
    fn saved_paths_are_handed_to_the_caller() {
        let dir = tempfile::tempdir().unwrap();
        let result = dir.path().join("result.txt");
        let mut app = ScanApp::with_config(Config::default());
        app.persist = false;
        app.options = StartOptions { result_file: Some(result.clone()), quit_after_save: true, ..Default::default() };
        app.config.target_dir = Some(dir.path().to_path_buf());
        app.config.settings.format = OutputFormat::Png;
        let page = ScannedPage {
            full: image::DynamicImage::ImageRgb8(image::RgbImage::new(20, 30)),
            cropped: None,
            blank: false,
        };
        app.show_document(ScannedDocument::new(vec![page], 75, 1).unwrap());
        app.name = "Brief".into();
        let doc = app.doc.clone().unwrap();
        let groups = output::output_groups(&doc, &app.config.settings, &HashSet::new());
        let built = output::build(&doc, &app.config.settings, &[], &groups, &|_| {}).unwrap();
        let ctx = egui::Context::default();
        app.finish_save(built, &ctx);

        let saved = dir.path().join("Brief.png");
        assert!(saved.is_file());
        assert_eq!(std::fs::read_to_string(&result).unwrap(), format!("{}\n", saved.display()));
        assert_eq!(*app.saved_files.lock().unwrap(), vec![saved.clone()]);

        // The scan stays open and can be saved again in another format.
        assert!(app.doc.is_some(), "scan is kept after saving");
        assert!(app.step_done(Section::Save));
        app.config.settings.format = OutputFormat::Jpeg;
        let built = output::build(&doc, &app.config.settings, &[], &groups, &|_| {}).unwrap();
        app.finish_save(built, &ctx);
        let jpeg = dir.path().join("Brief.jpg");
        assert!(jpeg.is_file(), "same name, other format");
        assert_eq!(app.saved_from_scan, vec![saved, jpeg]);
        app.discard_document();
        assert!(app.saved_from_scan.is_empty() && !app.step_done(Section::Save));
    }

    #[test]
    fn flatbed_pages_are_added_to_the_document() {
        let mut app = ScanApp::with_config(Config::default());
        app.persist = false;
        app.config.settings.source = Source::Flatbed;
        let page = || ScannedPage {
            full: image::DynamicImage::ImageRgb8(image::RgbImage::new(20, 30)),
            cropped: None,
            blank: false,
        };
        assert!(!app.can_add_pages(), "nothing to add to yet");
        app.show_document(ScannedDocument::new(vec![page()], 75, 1).unwrap());
        assert!(app.can_add_pages());
        app.rotations.insert(app.page_key(0), 1.0);

        let mut more = ScannedDocument::new(vec![page()], 75, 1).unwrap();
        more.skew.insert((0, false), -2.0);
        app.append_pages(more);
        assert_eq!(app.visible_pages(), vec![0, 1]);
        assert_eq!(app.page, 1, "shows the new page");
        assert_eq!(app.rotation(0), 1.0, "edits of earlier pages are kept");
        assert_eq!(app.rotation(1), -2.0, "new page is straightened");
        assert_eq!(app.doc.as_ref().unwrap().doc_count(), 1, "one document");

        // A page moved to the front stays there when more pages are added.
        app.move_page(-1);
        app.append_pages(ScannedDocument::new(vec![page()], 75, 1).unwrap());
        assert_eq!(app.visible_pages(), vec![1, 0, 2]);
        let groups = output::output_groups_in(
            app.doc.as_ref().unwrap(),
            &crate::config::ScanSettings { combine_pdf: false, ..Default::default() },
            &HashSet::new(),
            &app.order,
        );
        assert_eq!(groups, vec![vec![1, 0, 2]], "saved as one PDF in the shown order");

        // With the feeder selected, pages are not added.
        app.config.settings.source = Source::Feeder;
        assert!(!app.can_add_pages());
    }

    #[test]
    fn viewer_bar_flips_pages_and_zooms() {
        let mut app = ScanApp::with_config(Config::default());
        app.persist = false;
        let page = || ScannedPage {
            full: image::DynamicImage::ImageRgb8(image::RgbImage::new(200, 300)),
            cropped: None,
            blank: false,
        };
        app.show_document(ScannedDocument::new(vec![page(), page()], 75, 1).unwrap());
        let ctx = egui::Context::default();
        let panel = run_frames(&mut app, &ctx, 3)[2];
        let screen = Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1200.0, 820.0));
        let click = |pos: egui::Pos2| egui::RawInput {
            screen_rect: Some(screen),
            events: vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed: true, modifiers: Default::default() },
                egui::Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed: false, modifiers: Default::default() },
            ],
            ..Default::default()
        };
        // The bar runs along the bottom of the viewer, right of the side panel.
        let y = 820.0 - 19.0;
        let first_button = egui::pos2(panel + 10.0 + 18.0, y);
        let next_button = egui::pos2(panel + 10.0 + 36.0 + 8.0 + 110.0 + 8.0 + 18.0, y);
        let _ = ctx.run_ui(click(next_button), |ui| {
            app.draw(ui);
        });
        assert_eq!(app.page, 1, "› shows the next page");
        run_frames(&mut app, &ctx, 1);
        let _ = ctx.run_ui(click(first_button), |ui| {
            app.draw(ui);
        });
        assert_eq!(app.page, 0, "‹ goes back");
        run_frames(&mut app, &ctx, 1);

        // "100 %" is the rightmost button.
        let _ = ctx.run_ui(click(egui::pos2(1200.0 - 10.0 - 30.0, y)), |ui| {
            app.draw(ui);
        });
        run_frames(&mut app, &ctx, 1);
        assert!((app.view.zoom - 1.0).abs() < 1e-3 && !app.view.fit, "zoom {}", app.view.zoom);
    }

    #[test]
    fn keeps_looking_while_no_scanner_is_found() {
        let mut app = ScanApp::with_config(Config::default());
        app.persist = false;
        app.config.scanner_id = Some("escl:hp".into());
        let ctx = egui::Context::default();

        // Scanner switched off: the choice is kept and a new search is planned.
        app.scanners_found(Vec::new(), &ctx);
        assert_eq!(app.config.scanner_id.as_deref(), Some("escl:hp"));
        let at = app.next_discovery.expect("retry planned");
        assert!(at > Instant::now() && at <= Instant::now() + DISCOVERY_RETRY);
        assert!(!app.step_done(Section::Scanner));

        // It shows up again: selected, no more searching.
        let hp = ScannerInfo {
            id: "escl:hp".into(),
            name: "HP".into(),
            backend: scanner::Backend::Escl { base: "http://127.0.0.1:9/eSCL".into() },
        };
        app.scanners_found(vec![hp], &ctx);
        assert!(app.next_discovery.is_none());
        assert_eq!(
            app.config.known_scanners,
            vec![crate::config::KnownScanner {
                id: "escl:hp".into(),
                name: "HP".into(),
                base: "http://127.0.0.1:9/eSCL".into()
            }],
            "its address is remembered for when Bonjour misses it"
        );
        assert_eq!(app.selected_scanner().map(|s| s.name.as_str()), Some("HP"));
        assert!(app.step_done(Section::Scanner));
    }

    #[test]
    fn one_section_open_at_a_time() {
        let mut app = ScanApp::with_config(Config::default());
        app.persist = false;
        assert_eq!(app.open_section, Some(Section::Scanner), "no scanner chosen yet");
        // Later steps are locked until the ones before them are done.
        assert!(!app.step_available(Section::Scan) && !app.step_available(Section::Preview));
        app.config.scanner_id = Some("x".into());
        assert!(app.step_available(Section::Scan) && !app.step_done(Section::Scanner), "chosen but not found");
        app.scanners = vec![ScannerInfo {
            id: "x".into(),
            name: "X".into(),
            backend: scanner::Backend::Escl { base: "http://127.0.0.1:9/eSCL".into() },
        }];
        assert!(app.step_done(Section::Scanner));
        assert!(!app.step_available(Section::Save), "nothing scanned yet");
        let page = || ScannedPage {
            full: image::DynamicImage::ImageRgb8(image::RgbImage::new(20, 30)),
            cropped: None,
            blank: false,
        };
        app.show_document(ScannedDocument::new(vec![page()], 75, 1).unwrap());
        assert_eq!(app.open_section, Some(Section::Preview), "preview opens after scanning");
        assert!(app.step_done(Section::Scan) && app.step_available(Section::Save));
        app.open_section = Some(Section::Save);
        app.discard_document();
        assert_eq!(app.open_section, Some(Section::Scan), "back to scanning afterwards");
        assert!(!app.step_available(Section::Preview), "locked again without a scan");

        // Clicking a header opens it and closes the others.
        let ctx = egui::Context::default();
        run_frames(&mut app, &ctx, 2);
        let click = |pos: egui::Pos2| {
            let mut input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1200.0, 820.0))),
                ..Default::default()
            };
            input.events = vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed: true, modifiers: Default::default() },
                egui::Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed: false, modifiers: Default::default() },
            ];
            input
        };
        // The first header ("1 Scanner") sits at the top of the panel.
        let _ = ctx.run_ui(click(egui::pos2(60.0, 26.0)), |ui| {
            app.draw(ui);
        });
        assert_eq!(app.open_section, Some(Section::Scanner));
        let _ = ctx.run_ui(click(egui::pos2(60.0, 26.0)), |ui| {
            app.draw(ui);
        });
        assert_eq!(app.open_section, None, "clicking the open header closes it");
    }
}

