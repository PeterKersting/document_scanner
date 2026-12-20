//! Writing scan results to a temporary folder (PDF with OCR, JPEG, PNG) and
//! moving them to their final location.

use crate::config::{ColorMode, OutputFormat, ScanSettings};
use crate::processing;
use anyhow::{bail, Context, Result};
use image::codecs::jpeg::{JpegEncoder, PixelDensity};
use image::{DynamicImage, ExtendedColorType};
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;

/// One scanned page, kept in memory until the document is saved.
pub struct ScannedPage {
    /// The whole scan area, in colour (the colour mode is applied when
    /// previewing and saving, see [`Tone`]).
    pub full: DynamicImage,
    /// The page cropped and straightened along its detected edges, if found.
    pub cropped: Option<DynamicImage>,
    /// The page looks empty (typically the back of a one-sided sheet).
    pub blank: bool,
}

/// A finished scan waiting in its temporary folder. The output format, OCR and
/// cropping are chosen afterwards, when the document is saved.
pub struct ScannedDocument {
    /// Temporary folder holding the raw scan; deleted when the document is dropped.
    pub temp: tempfile::TempDir,
    pub resolution: u32,
    pub pages: Vec<ScannedPage>,
    /// Document (sheet) number of every page: duplex feeder scans pair front
    /// and back, pages added on the flatbed join the last document.
    pub doc_of: Vec<usize>,
    /// Whether page edges were looked for while scanning.
    pub edges_detected: bool,
    /// Rotation in degrees (clockwise) that straightens the lines of text,
    /// per (page, auto-cropped variant); filled by [`Self::detect_skew`].
    pub skew: HashMap<(usize, bool), f32>,
}

impl ScannedDocument {
    /// Stores the scanned pages in a new temporary folder.
    pub fn new(pages: Vec<ScannedPage>, resolution: u32, pages_per_doc: usize) -> Result<Self> {
        let temp = tempfile::Builder::new().prefix("scandesk-").tempdir()?;
        for (i, page) in pages.iter().enumerate() {
            write_raw_page(temp.path(), i, page, resolution)?;
        }
        let per_doc = pages_per_doc.max(1);
        Ok(Self {
            temp,
            resolution,
            doc_of: (0..pages.len()).map(|i| i / per_doc).collect(),
            pages,
            edges_detected: true,
            skew: HashMap::new(),
        })
    }

    /// Measures how far the text on every page is tilted, for the full scan
    /// and for the auto-cropped variant. Pages without clear lines of text
    /// get no entry.
    pub fn detect_skew(&mut self, max_degrees: f32, progress: &dyn Fn(String)) {
        let total = self.pages.len();
        for (i, page) in self.pages.iter().enumerate() {
            progress(format!("Straightening page {} of {total}…", i + 1));
            let variants = [(false, Some(&page.full)), (true, page.cropped.as_ref())];
            for (crop, img) in variants {
                let Some(img) = img else { continue };
                if let Some(deg) = processing::detect_skew(img, max_degrees) {
                    if deg != 0.0 {
                        self.skew.insert((i, crop), deg);
                    }
                }
            }
        }
    }

    /// Number of pages whose text was found to be tilted.
    pub fn skewed_count(&self) -> usize {
        self.skew.keys().map(|k| k.0).collect::<HashSet<_>>().len()
    }

    /// Adds the pages of a further scan to the end of the last document
    /// (e.g. the next page of a letter scanned on the flatbed). Returns the
    /// indices of the new pages.
    pub fn append(&mut self, more: ScannedDocument) -> Result<std::ops::Range<usize>> {
        let start = self.pages.len();
        let last_doc = self.doc_of.last().copied().unwrap_or(0);
        for (k, page) in more.pages.iter().enumerate() {
            write_raw_page(self.temp.path(), start + k, page, self.resolution)?;
        }
        for ((i, crop), deg) in more.skew {
            self.skew.insert((start + i, crop), deg);
        }
        self.doc_of.extend(std::iter::repeat_n(last_doc, more.pages.len()));
        self.pages.extend(more.pages);
        self.edges_detected |= more.edges_detected;
        Ok(start..self.pages.len())
    }

    /// Number of documents (sheets) in the scan.
    pub fn doc_count(&self) -> usize {
        self.doc_of.last().map_or(0, |d| d + 1)
    }

    /// Page indices of each document, leaving out pages the user deleted and
    /// optionally blank pages (documents that end up empty are dropped).
    pub fn documents(&self, skip_blank: bool, deleted: &HashSet<usize>) -> Vec<Vec<usize>> {
        let mut docs = vec![Vec::new(); self.doc_count()];
        for (i, &d) in self.doc_of.iter().enumerate() {
            if !deleted.contains(&i) && !(skip_blank && self.pages[i].blank) {
                docs[d].push(i);
            }
        }
        docs.retain(|d| !d.is_empty());
        docs
    }

    pub fn blank_count(&self) -> usize {
        self.pages.iter().filter(|p| p.blank).count()
    }

    pub fn page(&self, i: usize, crop: bool) -> &DynamicImage {
        let p = &self.pages[i];
        match (&p.cropped, crop) {
            (Some(c), true) => c,
            _ => &p.full,
        }
    }

    pub fn edges_found(&self) -> usize {
        self.pages.iter().filter(|p| p.cropped.is_some()).count()
    }
}

/// Keeps a copy of a raw scanned page in the document's temporary folder.
fn write_raw_page(dir: &Path, i: usize, page: &ScannedPage, resolution: u32) -> Result<()> {
    let path = dir.join(format!("scan-{:03}.jpg", i + 1));
    std::fs::write(&path, encode_jpeg(&page.full, 95, resolution)?)?;
    Ok(())
}

/// Crops an image to a normalised rectangle `[x0, y0, x1, y1]` (0…1).
pub fn crop_normalized(img: &DynamicImage, c: [f32; 4]) -> DynamicImage {
    let (w, h) = (img.width() as f32, img.height() as f32);
    let x0 = (c[0].clamp(0.0, 1.0) * w).round() as u32;
    let y0 = (c[1].clamp(0.0, 1.0) * h).round() as u32;
    let x1 = ((c[2].clamp(0.0, 1.0) * w).round() as u32).max(x0 + 1).min(img.width());
    let y1 = ((c[3].clamp(0.0, 1.0) * h).round() as u32).max(y0 + 1).min(img.height());
    img.crop_imm(x0, y0, x1 - x0, y1 - y0)
}

/// Rotates an image by `degrees` clockwise around its centre, keeping its size.
/// Uncovered corners become white. Bilevel images stay bilevel.
pub fn rotate_degrees(img: &DynamicImage, degrees: f32, bilevel: bool) -> DynamicImage {
    use imageproc::geometric_transformations::{rotate_about_center, Border, Interpolation};
    if degrees.abs() < 0.005 {
        return img.clone();
    }
    let theta = degrees.to_radians();
    match img {
        DynamicImage::ImageLuma8(g) => {
            let mut out = rotate_about_center(g, theta, Interpolation::Bilinear, Border::Constant(image::Luma([255])));
            if bilevel {
                out.pixels_mut().for_each(|p| p.0[0] = if p.0[0] < 128 { 0 } else { 255 });
            }
            DynamicImage::ImageLuma8(out)
        }
        other => DynamicImage::ImageRgb8(rotate_about_center(
            &other.to_rgb8(),
            theta,
            Interpolation::Bilinear,
            Border::Constant(image::Rgb([255, 255, 255])),
        )),
    }
}

/// Tonal adjustment of a page, applied before rotating and cropping.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum Tone {
    /// Unchanged colour page. In [`build`], the default for the colour mode
    /// of the settings (automatic threshold for black & white).
    #[default]
    None,
    /// Colour page with its levels stretched (automatic contrast).
    Levels(processing::Levels),
    /// Grayscale with `levels` (automatic contrast, or [`processing::Levels::NONE`])
    /// and then brightness and contrast, both −100…100.
    Adjust { brightness: f32, contrast: f32, levels: processing::Levels },
    /// Black & white: pixels darker than this level become black.
    Threshold(u8),
}

impl Tone {
    pub fn apply<'a>(self, img: &'a DynamicImage) -> Cow<'a, DynamicImage> {
        match self {
            Tone::None => Cow::Borrowed(img),
            Tone::Levels(levels) => Cow::Owned(processing::apply_levels(img, levels)),
            Tone::Adjust { brightness, contrast, levels } => {
                Cow::Owned(processing::adjust_gray(img, levels, brightness, contrast))
            }
            Tone::Threshold(level) => Cow::Owned(processing::threshold(img, level)),
        }
    }
}

/// Turns an image clockwise by `n` quarter turns.
pub fn turn_quarters(img: &DynamicImage, n: u8) -> DynamicImage {
    match n % 4 {
        1 => img.rotate90(),
        2 => img.rotate180(),
        3 => img.rotate270(),
        _ => img.clone(),
    }
}

/// Changes the user made to one page in the preview.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct PageEdit {
    pub tone: Tone,
    /// Quarter turns clockwise (0…3), applied before the fine rotation.
    pub quarter_turns: u8,
    /// Rotation in degrees, clockwise; applied before the crop.
    pub rotation: f32,
    /// Manual crop as normalised `[x0, y0, x1, y1]` (0…1) of the rotated page.
    pub crop: Option<[f32; 4]>,
}

/// How the scanned pages are split into output files: one entry per file,
/// each holding the page indices that go into it, in scan order.
pub fn output_groups(doc: &ScannedDocument, settings: &ScanSettings, deleted: &HashSet<usize>) -> Vec<Vec<usize>> {
    let order: Vec<usize> = (0..doc.pages.len()).collect();
    output_groups_in(doc, settings, deleted, &order)
}

/// Like [`output_groups`], with the pages rearranged into `order` (a
/// permutation of all page indices). A combined PDF and single images follow
/// `order` exactly; separate PDFs keep the pages of each sheet together, sheets
/// sorted by their first page in `order`.
pub fn output_groups_in(
    doc: &ScannedDocument,
    settings: &ScanSettings,
    deleted: &HashSet<usize>,
    order: &[usize],
) -> Vec<Vec<usize>> {
    let keep = |i: &usize| !deleted.contains(i) && !(settings.skip_blank && doc.pages[*i].blank);
    let all: Vec<usize> = order.iter().copied().filter(keep).collect();
    match settings.format {
        OutputFormat::Pdf if settings.combine_pdf => {
            if all.is_empty() { Vec::new() } else { vec![all] }
        }
        OutputFormat::Pdf => {
            let mut rank = vec![usize::MAX; doc.pages.len()];
            for (r, &p) in order.iter().enumerate() {
                rank[p] = r;
            }
            let mut docs = doc.documents(settings.skip_blank, deleted);
            for d in &mut docs {
                d.sort_by_key(|p| rank[*p]);
            }
            docs.sort_by_key(|d| rank[d[0]]);
            docs
        }
        _ => all.into_iter().map(|i| vec![i]).collect(),
    }
}

/// Files written for saving, plus notes for the user.
pub struct BuiltOutput {
    pub files: Vec<PathBuf>,
    pub notes: Vec<String>,
}

// ---- tesseract ------------------------------------------------------------

pub fn tesseract_bin() -> Option<PathBuf> {
    which::which("tesseract").ok().or_else(|| {
        // Apps started from Finder don't inherit the shell PATH.
        ["/opt/homebrew/bin/tesseract", "/usr/local/bin/tesseract", "/usr/bin/tesseract"]
            .iter()
            .map(PathBuf::from)
            .find(|p| p.exists())
    })
}

fn tesseract_cmd(bin: &Path) -> Command {
    let mut cmd = Command::new(bin);
    // A stale TESSDATA_PREFIX pointing to a missing folder breaks tesseract.
    if let Some(prefix) = std::env::var_os("TESSDATA_PREFIX") {
        if !Path::new(&prefix).is_dir() {
            cmd.env_remove("TESSDATA_PREFIX");
        }
    }
    cmd
}

pub fn tesseract_languages() -> Vec<String> {
    let Some(bin) = tesseract_bin() else { return Vec::new() };
    let Ok(out) = tesseract_cmd(&bin).arg("--list-langs").output() else {
        return Vec::new();
    };
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .skip_while(|l| !l.starts_with("List of available languages"))
        .skip(1)
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
        .collect()
}

/// Keeps only installed languages from a "deu+eng" style list.
fn usable_languages(requested: &str, installed: &[String]) -> String {
    let langs: Vec<&str> = requested
        .split(['+', ',', ' '])
        .map(str::trim)
        .filter(|l| !l.is_empty() && installed.iter().any(|i| i == l))
        .collect();
    if langs.is_empty() {
        if installed.iter().any(|i| i == "eng") {
            "eng".into()
        } else {
            installed.first().cloned().unwrap_or_default()
        }
    } else {
        langs.join("+")
    }
}

// ---- encoding ---------------------------------------------------------------

fn encode_jpeg(img: &DynamicImage, quality: u8, dpi: u32) -> Result<Vec<u8>> {
    let mut buf = Vec::new();
    let mut enc = JpegEncoder::new_with_quality(&mut buf, quality);
    enc.set_pixel_density(PixelDensity::dpi(dpi.min(u16::MAX as u32) as u16));
    match img {
        DynamicImage::ImageLuma8(g) => enc.encode(g.as_raw(), g.width(), g.height(), ExtendedColorType::L8)?,
        other => {
            let rgb = other.to_rgb8();
            enc.encode(rgb.as_raw(), rgb.width(), rgb.height(), ExtendedColorType::Rgb8)?
        }
    }
    Ok(buf)
}

/// Writes a PDF with one full-page JPEG image per page (no text layer).
/// How a page image is stored in a PDF.
pub enum PdfImage {
    /// JPEG data (DCTDecode), grayscale or RGB.
    Jpeg { data: Vec<u8>, gray: bool },
    /// Black & white at 1 bit per pixel, rows packed MSB first, 1 = white,
    /// deflate-compressed (FlateDecode).
    Bilevel { data: Vec<u8> },
}

pub struct PdfPage {
    pub image: PdfImage,
    pub width: u32,
    pub height: u32,
}

impl PdfPage {
    /// Encodes a page for the PDF: black & white pages losslessly at 1 bit
    /// per pixel, everything else as JPEG.
    pub fn encode(img: &DynamicImage, bilevel: bool, quality: u8, dpi: u32) -> Result<Self> {
        let image = if bilevel {
            PdfImage::Bilevel { data: deflate(&pack_bilevel(&img.to_luma8()))? }
        } else {
            PdfImage::Jpeg {
                data: encode_jpeg(img, quality, dpi)?,
                gray: matches!(img, DynamicImage::ImageLuma8(_)),
            }
        };
        Ok(Self { image, width: img.width(), height: img.height() })
    }
}

/// Packs a black & white image into 1 bit per pixel, each row padded to a
/// whole byte, most significant bit first; 1 = white (DeviceGray / PNG order).
pub fn pack_bilevel(img: &image::GrayImage) -> Vec<u8> {
    let w = img.width() as usize;
    let row_bytes = w.div_ceil(8);
    let mut out = vec![0u8; row_bytes * img.height() as usize];
    for (y, row) in img.rows().enumerate() {
        let line = &mut out[y * row_bytes..(y + 1) * row_bytes];
        for (x, p) in row.enumerate() {
            if p.0[0] >= 128 {
                line[x / 8] |= 0x80 >> (x % 8);
            }
        }
    }
    out
}

fn deflate(data: &[u8]) -> Result<Vec<u8>> {
    let mut z = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::best());
    z.write_all(data)?;
    Ok(z.finish()?)
}

/// Encodes a black & white image as a 1-bit grayscale PNG with its resolution.
pub fn encode_png_bilevel(img: &image::GrayImage, dpi: u32) -> Result<Vec<u8>> {
    let mut buf = Vec::new();
    {
        let mut enc = png::Encoder::new(&mut buf, img.width(), img.height());
        enc.set_color(png::ColorType::Grayscale);
        enc.set_depth(png::BitDepth::One);
        enc.set_compression(png::Compression::High);
        let ppm = (dpi as f64 / 0.0254).round() as u32;
        enc.set_pixel_dims(Some(png::PixelDimensions { xppu: ppm, yppu: ppm, unit: png::Unit::Meter }));
        let mut writer = enc.write_header()?;
        writer.write_image_data(&pack_bilevel(img))?;
    }
    Ok(buf)
}

pub fn write_image_pdf(path: &Path, pages: &[PdfPage], dpi: u32) -> Result<()> {
    let mut out: Vec<u8> = Vec::new();
    let mut offsets: Vec<usize> = Vec::new();
    out.extend_from_slice(b"%PDF-1.4\n%\xE2\xE3\xCF\xD3\n");

    let n = pages.len();
    // Object numbering: 1 catalog, 2 pages, 3 info, then per page: page, contents, image.
    let page_obj = |i: usize| 4 + i * 3;
    let obj = |out: &mut Vec<u8>, offsets: &mut Vec<usize>, body: &[u8]| {
        offsets.push(out.len());
        let num = offsets.len();
        out.extend_from_slice(format!("{num} 0 obj\n").as_bytes());
        out.extend_from_slice(body);
        out.extend_from_slice(b"\nendobj\n");
    };

    obj(&mut out, &mut offsets, b"<< /Type /Catalog /Pages 2 0 R >>");
    let kids: Vec<String> = (0..n).map(|i| format!("{} 0 R", page_obj(i))).collect();
    obj(
        &mut out,
        &mut offsets,
        format!("<< /Type /Pages /Kids [{}] /Count {n} >>", kids.join(" ")).as_bytes(),
    );
    obj(
        &mut out,
        &mut offsets,
        b"<< /Producer (ScanDesk) /Creator (ScanDesk) >>",
    );
    for (i, page) in pages.iter().enumerate() {
        let (w, h) = (page.width, page.height);
        let pw = w as f32 * 72.0 / dpi as f32;
        let ph = h as f32 * 72.0 / dpi as f32;
        let p = page_obj(i);
        obj(
            &mut out,
            &mut offsets,
            format!(
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 {pw:.2} {ph:.2}] /Contents {} 0 R /Resources << /XObject << /Im0 {} 0 R >> >> >>",
                p + 1,
                p + 2
            )
            .as_bytes(),
        );
        let content = format!("q {pw:.2} 0 0 {ph:.2} 0 0 cm /Im0 Do Q");
        obj(
            &mut out,
            &mut offsets,
            format!("<< /Length {} >>\nstream\n{content}\nendstream", content.len()).as_bytes(),
        );
        let (data, color, bits, filter) = match &page.image {
            PdfImage::Jpeg { data, gray } => (data, if *gray { "DeviceGray" } else { "DeviceRGB" }, 8, "DCTDecode"),
            PdfImage::Bilevel { data } => (data, "DeviceGray", 1, "FlateDecode"),
        };
        let mut img = format!(
            "<< /Type /XObject /Subtype /Image /Width {w} /Height {h} /ColorSpace /{color} /BitsPerComponent {bits} /Filter /{filter} /Length {} >>\nstream\n",
            data.len()
        )
        .into_bytes();
        img.extend_from_slice(data);
        img.extend_from_slice(b"\nendstream");
        obj(&mut out, &mut offsets, &img);
    }
    let xref = out.len();
    out.extend_from_slice(format!("xref\n0 {}\n0000000000 65535 f \n", offsets.len() + 1).as_bytes());
    for o in &offsets {
        out.extend_from_slice(format!("{o:010} 00000 n \n").as_bytes());
    }
    out.extend_from_slice(
        format!(
            "trailer\n<< /Size {} /Root 1 0 R /Info 3 0 R >>\nstartxref\n{xref}\n%%EOF\n",
            offsets.len() + 1
        )
        .as_bytes(),
    );
    let mut f = std::fs::File::create(path)?;
    f.write_all(&out)?;
    Ok(())
}

/// Runs tesseract on the page images and produces a searchable PDF
/// (page image + invisible OCR text layer).
fn ocr_pdf(bin: &Path, images: &[PathBuf], out_base: &Path, lang: &str, dpi: u32) -> Result<PathBuf> {
    // Must not be named like the "txt" output (document.txt), which tesseract writes.
    let list = out_base.with_extension("lst");
    let mut text = String::new();
    for p in images {
        text.push_str(&p.display().to_string());
        text.push('\n');
    }
    std::fs::write(&list, text)?;
    let out = tesseract_cmd(bin)
        .arg(&list)
        .arg(out_base)
        .args(["-l", lang, "--dpi", &dpi.to_string(), "-c", "textonly_pdf=0", "pdf", "txt"])
        .output()
        .context("failed to run tesseract")?;
    let pdf = out_base.with_extension("pdf");
    if !out.status.success() || !pdf.exists() {
        bail!("tesseract failed: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(pdf)
}

/// Writes the scan in the requested format into a fresh subfolder of its
/// temporary folder: one file per entry of `groups` (see [`output_groups`]).
/// Runs OCR for PDF if enabled.
///
/// `edits` holds the rotation and manual crop per page (missing = unchanged).
pub fn build(
    doc: &ScannedDocument,
    settings: &ScanSettings,
    edits: &[PageEdit],
    groups: &[Vec<usize>],
    progress: &dyn Fn(String),
) -> Result<BuiltOutput> {
    if groups.is_empty() {
        bail!("There is nothing to save – all pages are deleted or blank.");
    }
    let out_dir = tempfile::Builder::new().prefix("out-").tempdir_in(doc.temp.path())?.keep();
    let dpi = doc.resolution;
    // Returns the finished page and whether it is pure black & white.
    let image = |i: usize| -> (Cow<DynamicImage>, bool) {
        let img = doc.page(i, settings.auto_crop);
        let edit = edits.get(i).copied().unwrap_or_default();
        let tone = match (edit.tone, settings.color) {
            (Tone::None, ColorMode::BlackWhite) => Tone::Threshold(if settings.auto_contrast {
                processing::auto_threshold(img)
            } else {
                processing::DEFAULT_THRESHOLD
            }),
            (Tone::None, ColorMode::Gray) => Tone::Adjust {
                brightness: settings.brightness,
                contrast: settings.contrast,
                levels: if settings.auto_contrast { processing::auto_levels(img) } else { processing::Levels::NONE },
            },
            (Tone::None, ColorMode::Color) if settings.auto_contrast => Tone::Levels(processing::auto_levels(img)),
            (t, _) => t,
        };
        let bilevel = matches!(tone, Tone::Threshold(_));
        let img = tone.apply(img);
        let img = match edit.quarter_turns % 4 {
            0 => img,
            n => Cow::Owned(turn_quarters(&img, n)),
        };
        let img = if edit.rotation.abs() >= 0.005 {
            Cow::Owned(rotate_degrees(&img, edit.rotation, bilevel))
        } else {
            img
        };
        let img = match edit.crop {
            Some(c) => Cow::Owned(crop_normalized(&img, c)),
            None => img,
        };
        (img, bilevel)
    };
    let mut notes = Vec::new();
    let mut files = Vec::new();

    match settings.format {
        OutputFormat::Jpeg | OutputFormat::Png => {
            let jpeg = settings.format == OutputFormat::Jpeg;
            for (k, &i) in groups.iter().flatten().enumerate() {
                progress(format!("Encoding page {} of {}…", k + 1, groups.len()));
                let (img, bilevel) = image(i);
                let path = out_dir.join(format!("page-{:03}.{}", k + 1, settings.format.extension()));
                if jpeg {
                    std::fs::write(&path, encode_jpeg(&img, settings.jpeg_quality, dpi)?)?;
                } else if bilevel {
                    std::fs::write(&path, encode_png_bilevel(&img.to_luma8(), dpi)?)?;
                } else {
                    img.save(&path)?;
                }
                files.push(path);
            }
        }
        OutputFormat::Pdf => {
            let ocr = if settings.ocr {
                match tesseract_bin() {
                    Some(bin) => Some((bin, usable_languages(&settings.ocr_lang, &tesseract_languages()))),
                    None => {
                        notes.push(
                            "OCR skipped: tesseract not found (install with `brew install tesseract tesseract-lang`)".into(),
                        );
                        None
                    }
                }
            } else {
                None
            };
            let mut chars = 0usize;
            let mut ocr_failed = None;
            for (g, pages) in groups.iter().enumerate() {
                let n = g + 1;
                let of = groups.len();
                // Colour and grayscale pages go in as JPEG, which tesseract passes
                // through unchanged. Black & white pages go in as 1-bit PNG, which
                // tesseract keeps at 1 bit per pixel (Flate-compressed).
                let mut page_files = Vec::new();
                let mut pdf_pages = Vec::new();
                for &i in pages {
                    let (img, bilevel) = image(i);
                    let page = PdfPage::encode(&img, bilevel, settings.jpeg_quality, dpi)?;
                    if ocr.is_some() {
                        let (path, bytes) = match &page.image {
                            PdfImage::Jpeg { data, .. } => (out_dir.join(format!("doc{n:03}-page{i:03}.jpg")), data.clone()),
                            PdfImage::Bilevel { .. } => {
                                (out_dir.join(format!("doc{n:03}-page{i:03}.png")), encode_png_bilevel(&img.to_luma8(), dpi)?)
                            }
                        };
                        std::fs::write(&path, bytes)?;
                        page_files.push(path);
                    }
                    pdf_pages.push(page);
                }
                let base = out_dir.join(format!("document-{n:03}"));
                let target = base.with_extension("pdf");
                let mut done = false;
                if let Some((bin, lang)) = &ocr {
                    progress(if of > 1 {
                        format!("Text recognition ({lang}), document {n} of {of}…")
                    } else {
                        format!("Text recognition ({lang})…")
                    });
                    match ocr_pdf(bin, &page_files, &base, lang, dpi) {
                        Ok(pdf) => {
                            chars += std::fs::read_to_string(base.with_extension("txt"))
                                .map(|t| t.chars().filter(|c| !c.is_whitespace()).count())
                                .unwrap_or(0);
                            if pdf != target {
                                std::fs::rename(&pdf, &target)?;
                            }
                            done = true;
                        }
                        Err(e) => ocr_failed = Some(e),
                    }
                }
                if !done {
                    progress(format!("Writing PDF {n} of {of}…"));
                    write_image_pdf(&target, &pdf_pages, dpi)?;
                }
                files.push(target);
            }
            if let Some((_, lang)) = &ocr {
                notes.push(format!("OCR ({lang}): {chars} characters recognised"));
            }
            if let Some(e) = ocr_failed {
                notes.push(format!("OCR failed for some pages, saved without text layer: {e}"));
            }
        }
    }
    Ok(BuiltOutput { files, notes })
}

/// Moves a file, falling back to copy + delete across file systems.
pub fn move_file(from: &Path, to: &Path) -> Result<()> {
    if to.exists() {
        bail!("{} already exists", to.display());
    }
    if std::fs::rename(from, to).is_ok() {
        return Ok(());
    }
    std::fs::copy(from, to).with_context(|| format!("cannot write {}", to.display()))?;
    std::fs::remove_file(from).ok();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn languages_are_filtered() {
        let installed = vec!["deu".to_string(), "eng".to_string(), "osd".to_string()];
        assert_eq!(usable_languages("deu+eng", &installed), "deu+eng");
        assert_eq!(usable_languages("fra+eng", &installed), "eng");
        assert_eq!(usable_languages("xyz", &installed), "eng");
    }

    fn test_doc(blank: &[bool], pages_per_doc: usize) -> ScannedDocument {
        let pages = blank
            .iter()
            .map(|&b| ScannedPage {
                full: DynamicImage::ImageRgb8(image::RgbImage::from_pixel(100, 140, image::Rgb([250, 250, 250]))),
                cropped: None,
                blank: b,
            })
            .collect();
        ScannedDocument::new(pages, 75, pages_per_doc).unwrap()
    }

    #[test]
    fn appended_pages_join_the_last_document() {
        let mut doc = test_doc(&[false], 1);
        let mut more = test_doc(&[false, false], 1);
        more.skew.insert((1, false), 1.5);
        assert_eq!(doc.append(more).unwrap(), 1..3);
        assert_eq!(doc.pages.len(), 3);
        assert_eq!(doc.doc_count(), 1);
        assert_eq!(doc.documents(false, &HashSet::new()), vec![vec![0, 1, 2]]);
        assert_eq!(doc.skew.get(&(2, false)), Some(&1.5));
        assert!(doc.temp.path().join("scan-003.jpg").is_file());
        // Separate PDFs: still one file, as it is one document.
        let s = ScanSettings { combine_pdf: false, ..Default::default() };
        assert_eq!(output_groups(&doc, &s, &HashSet::new()), vec![vec![0, 1, 2]]);
        // After a duplex scan the extra pages join the last sheet.
        let mut duplex = test_doc(&[false; 4], 2);
        duplex.append(test_doc(&[false], 1)).unwrap();
        assert_eq!(duplex.documents(false, &HashSet::new()), vec![vec![0, 1], vec![2, 3, 4]]);
    }

    #[test]
    fn groups_duplex_documents() {
        // 3 sheets, duplex: the back of sheet 2 is blank.
        let doc = test_doc(&[false, false, false, true, false, false], 2);
        assert_eq!(doc.doc_count(), 3);
        let none = HashSet::new();
        let mut s = ScanSettings { ocr: false, ..Default::default() };

        s.combine_pdf = false;
        assert_eq!(output_groups(&doc, &s, &none), vec![vec![0, 1], vec![2], vec![4, 5]]);
        s.skip_blank = false;
        assert_eq!(output_groups(&doc, &s, &none), vec![vec![0, 1], vec![2, 3], vec![4, 5]]);
        s.combine_pdf = true;
        s.skip_blank = true;
        assert_eq!(output_groups(&doc, &s, &none), vec![vec![0, 1, 2, 4, 5]]);
        s.format = OutputFormat::Jpeg;
        assert_eq!(output_groups(&doc, &s, &none).len(), 5);

        // Separate PDFs are written, one per document.
        s.format = OutputFormat::Pdf;
        s.combine_pdf = false;
        let groups = output_groups(&doc, &s, &none);
        let built = build(&doc, &s, &[], &groups, &|_| {}).unwrap();
        assert_eq!(built.files.len(), 3);
        let pdf = std::fs::read(&built.files[1]).unwrap();
        assert_eq!(String::from_utf8_lossy(&pdf).matches("/Type /Page ").count(), 1);
        let pdf = std::fs::read(&built.files[0]).unwrap();
        assert_eq!(String::from_utf8_lossy(&pdf).matches("/Type /Page ").count(), 2);
    }

    #[test]
    fn deleted_pages_are_left_out() {
        let doc = test_doc(&[false, false, false, false], 2);
        let s = ScanSettings { combine_pdf: false, ..Default::default() };
        let deleted: HashSet<usize> = [1, 2, 3].into_iter().collect();
        assert_eq!(output_groups(&doc, &s, &deleted), vec![vec![0]]);
        let deleted: HashSet<usize> = [0, 1, 2, 3].into_iter().collect();
        assert!(output_groups(&doc, &s, &deleted).is_empty());
    }

    #[test]
    fn rearranged_pages_are_saved_in_order() {
        // Two duplex sheets: 0/1 and 2/3, pages rearranged to 3, 0, 2, 1.
        let doc = test_doc(&[false, false, false, false], 2);
        let order = [3, 0, 2, 1];
        let none = HashSet::new();
        let combined = ScanSettings::default();
        assert_eq!(output_groups_in(&doc, &combined, &none, &order), vec![vec![3, 0, 2, 1]]);
        let images = ScanSettings { format: OutputFormat::Png, ..Default::default() };
        assert_eq!(output_groups_in(&doc, &images, &none, &order), vec![vec![3], vec![0], vec![2], vec![1]]);
        // One PDF per sheet: sheets stay together, the second sheet comes first.
        let separate = ScanSettings { combine_pdf: false, ..Default::default() };
        assert_eq!(output_groups_in(&doc, &separate, &none, &order), vec![vec![3, 2], vec![0, 1]]);
        let deleted: HashSet<usize> = [0].into_iter().collect();
        assert_eq!(output_groups_in(&doc, &combined, &deleted, &order), vec![vec![3, 2, 1]]);
    }

    #[test]
    fn all_blank_is_an_error() {
        let doc = test_doc(&[true, true], 2);
        let s = ScanSettings::default();
        let none = HashSet::new();
        let groups = output_groups(&doc, &s, &none);
        assert!(groups.is_empty());
        assert!(build(&doc, &s, &[], &groups, &|_| {}).is_err());
    }

    #[test]
    fn crops_normalized() {
        let img = DynamicImage::ImageRgb8(image::RgbImage::new(200, 100));
        let c = crop_normalized(&img, [0.25, 0.1, 0.75, 0.9]);
        assert_eq!((c.width(), c.height()), (100, 80));
    }

    #[test]
    fn rotation_is_clockwise_and_keeps_size() {
        // A black dot right of the centre moves down when turned clockwise.
        let mut img = image::GrayImage::from_pixel(201, 201, image::Luma([255]));
        for y in 95..106 {
            for x in 170..181 {
                img.put_pixel(x, y, image::Luma([0]));
            }
        }
        let out = rotate_degrees(&DynamicImage::ImageLuma8(img), 5.0, true).into_luma8();
        assert_eq!(out.dimensions(), (201, 201));
        let (s, c) = 5f32.to_radians().sin_cos();
        let (x, y) = (100.0 + 75.0 * c, 100.0 + 75.0 * s);
        assert_eq!(out.get_pixel(x.round() as u32, y.round() as u32).0[0], 0);
        assert!(out.pixels().all(|p| p.0[0] == 0 || p.0[0] == 255), "stays bilevel");
        assert_eq!(out.get_pixel(0, 0).0[0], 255, "corners are white");
    }

    /// Gray page with a dark bar.
    fn bar_doc() -> ScannedDocument {
        let mut gray = image::GrayImage::from_pixel(200, 280, image::Luma([235]));
        for y in 100..110 {
            for x in 30..170 {
                gray.put_pixel(x, y, image::Luma([60]));
            }
        }
        let page = ScannedPage { full: DynamicImage::ImageLuma8(gray), cropped: None, blank: false };
        ScannedDocument::new(vec![page], 75, 1).unwrap()
    }

    #[test]
    fn black_and_white_is_thresholded_when_saving() {
        let doc = bar_doc();
        let s = ScanSettings { format: OutputFormat::Png, color: ColorMode::BlackWhite, ..Default::default() };
        let groups = output_groups(&doc, &s, &HashSet::new());
        // Automatic threshold.
        let built = build(&doc, &s, &[], &groups, &|_| {}).unwrap();
        let out = image::open(&built.files[0]).unwrap().into_luma8();
        assert!(out.pixels().all(|p| p.0[0] == 0 || p.0[0] == 255));
        assert_eq!(out.get_pixel(100, 105).0[0], 0);
        assert_eq!(out.get_pixel(100, 20).0[0], 255);
        // A threshold below the bar's gray leaves the page white.
        let edit = PageEdit { tone: Tone::Threshold(50), ..Default::default() };
        let built = build(&doc, &s, &[edit], &groups, &|_| {}).unwrap();
        let out = image::open(&built.files[0]).unwrap().into_luma8();
        assert!(out.pixels().all(|p| p.0[0] == 255));
    }

    #[test]
    fn grayscale_brightness_is_applied_when_saving() {
        let doc = bar_doc();
        let s = ScanSettings { format: OutputFormat::Png, color: ColorMode::Gray, ..Default::default() };
        let groups = output_groups(&doc, &s, &HashSet::new());
        let edit = PageEdit {
            tone: Tone::Adjust { brightness: -20.0, contrast: 0.0, levels: processing::Levels::NONE },
            ..Default::default()
        };
        let built = build(&doc, &s, &[edit], &groups, &|_| {}).unwrap();
        let out = image::open(&built.files[0]).unwrap().into_luma8();
        assert_eq!(out.get_pixel(100, 20).0[0], 235 - 26);
        assert_eq!(out.get_pixel(100, 105).0[0], 60 - 26);
    }

    #[test]
    fn quarter_turns_are_applied_before_the_crop() {
        // 200 × 280 page with a dark bar in its top quarter.
        let doc = bar_doc();
        let s = ScanSettings { format: OutputFormat::Png, ..Default::default() };
        let groups = output_groups(&doc, &s, &HashSet::new());
        // One turn clockwise: landscape, the bar now runs top to bottom on the right.
        let edit = PageEdit { quarter_turns: 1, ..Default::default() };
        let built = build(&doc, &s, &[edit], &groups, &|_| {}).unwrap();
        let out = image::open(&built.files[0]).unwrap().into_luma8();
        assert_eq!(out.dimensions(), (280, 200));
        assert!(out.get_pixel(280 - 105, 100).0[0] < 100);
        // Crop to the right half of the turned page: 140 × 200.
        let edit = PageEdit { quarter_turns: 1, crop: Some([0.5, 0.0, 1.0, 1.0]), ..Default::default() };
        let built = build(&doc, &s, &[edit], &groups, &|_| {}).unwrap();
        let out = image::open(&built.files[0]).unwrap().into_luma8();
        assert_eq!(out.dimensions(), (140, 200));
    }

    #[test]
    fn packs_black_and_white_rows() {
        // 10 px wide: two bytes per row, padded; 1 = white.
        let mut img = image::GrayImage::from_pixel(10, 2, image::Luma([255]));
        img.put_pixel(0, 0, image::Luma([0]));
        img.put_pixel(9, 1, image::Luma([0]));
        assert_eq!(pack_bilevel(&img), vec![0b0111_1111, 0b1100_0000, 0b1111_1111, 0b1000_0000]);
    }

    #[test]
    fn black_and_white_png_is_one_bit() {
        let doc = bar_doc();
        let s = ScanSettings { format: OutputFormat::Png, color: ColorMode::BlackWhite, ..Default::default() };
        let groups = output_groups(&doc, &s, &HashSet::new());
        let built = build(&doc, &s, &[], &groups, &|_| {}).unwrap();
        let bytes = std::fs::read(&built.files[0]).unwrap();
        assert_eq!(bytes[24], 1, "IHDR bit depth");
        assert_eq!(bytes[25], 0, "IHDR colour type: grayscale");
        let out = image::load_from_memory(&bytes).unwrap().into_luma8();
        assert_eq!(out.get_pixel(100, 105).0[0], 0);
        assert_eq!(out.get_pixel(100, 20).0[0], 255);
    }

    #[test]
    fn black_and_white_pdf_pages_are_one_bit() {
        let doc = bar_doc();
        let s = ScanSettings { color: ColorMode::BlackWhite, ocr: false, ..Default::default() };
        let groups = output_groups(&doc, &s, &HashSet::new());
        let built = build(&doc, &s, &[], &groups, &|_| {}).unwrap();
        let pdf = std::fs::read(&built.files[0]).unwrap();
        let text = String::from_utf8_lossy(&pdf);
        assert!(text.contains("/BitsPerComponent 1 /Filter /FlateDecode"), "{text:.400}");
        assert!(!text.contains("DCTDecode"));
        // The image stream inflates back to the packed page.
        let start = pdf.windows(12).position(|w| w == b"/FlateDecode").unwrap();
        let data_start = pdf[start..].windows(7).position(|w| w == b"stream\n").unwrap() + start + 7;
        let data_end = pdf[data_start..].windows(10).position(|w| w == b"\nendstream").unwrap() + data_start;
        let mut raw = Vec::new();
        std::io::Read::read_to_end(&mut flate2::read::ZlibDecoder::new(&pdf[data_start..data_end]), &mut raw).unwrap();
        let w = 200usize.div_ceil(8);
        assert_eq!(raw.len(), w * 280);
        assert_eq!(raw[105 * w + 100 / 8] & (0x80 >> (100 % 8)), 0, "bar is black");
        assert_ne!(raw[20 * w + 100 / 8] & (0x80 >> (100 % 8)), 0, "paper is white");
    }

    #[test]
    fn writes_plain_pdf() {
        let dir = tempfile::tempdir().unwrap();
        let img = DynamicImage::ImageRgb8(image::RgbImage::from_pixel(300, 400, image::Rgb([200, 10, 10])));
        let jpeg = encode_jpeg(&img, 80, 150).unwrap();
        let path = dir.path().join("t.pdf");
        let page = |data: Vec<u8>| PdfPage { image: PdfImage::Jpeg { data, gray: false }, width: 300, height: 400 };
        write_image_pdf(&path, &[page(jpeg.clone()), page(jpeg)], 150).unwrap();
        let bytes = std::fs::read(&path).unwrap();
        assert!(bytes.starts_with(b"%PDF-1.4"));
        assert!(bytes.ends_with(b"%%EOF\n"));
    }
}
