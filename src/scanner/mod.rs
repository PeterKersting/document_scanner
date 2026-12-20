//! Scanner discovery and scanning.
//!
//! Two backends are supported:
//! * **eSCL / AirScan** (network scanners announced via Bonjour/mDNS) – pure Rust,
//!   works on macOS, Linux and Windows. This is what macOS Image Capture uses for
//!   most current network scanners and multifunction printers.
//! * **SANE** via the `scanimage` command line tool (USB scanners on Linux, or on
//!   macOS after `brew install sane-backends`).

pub mod escl;
pub mod sane;

use crate::config::{ColorMode, ScanSettings, Source};
use anyhow::Result;
use image::RgbImage;
use std::time::Duration;

#[derive(Clone, Debug, PartialEq)]
pub enum Backend {
    /// eSCL base URL, e.g. `http://192.168.1.20:8080/eSCL`
    Escl { base: String },
    /// SANE device name as printed by `scanimage -L`
    Sane { device: String },
}

#[derive(Clone, Debug, PartialEq)]
pub struct ScannerInfo {
    /// Stable id used to remember the scanner between runs.
    pub id: String,
    pub name: String,
    pub backend: Backend,
}

impl ScannerInfo {
    pub fn kind(&self) -> &'static str {
        match self.backend {
            Backend::Escl { .. } => "network",
            Backend::Sane { .. } => "SANE",
        }
    }
}

/// What a scanner supports. Sizes are in 1/300 inch.
#[derive(Clone, Debug)]
pub struct Capabilities {
    pub sources: Vec<Source>,
    pub resolutions: Vec<u32>,
    pub colors: Vec<ColorMode>,
    /// Maximum scan area of the flatbed (width, height).
    pub platen_max: (u32, u32),
    /// Maximum scan area of the document feeder (width, height).
    pub adf_max: (u32, u32),
    pub escl_version: Option<String>,
}

impl Capabilities {
    pub fn max_for(&self, source: Source) -> (u32, u32) {
        if source.is_feeder() {
            self.adf_max
        } else {
            self.platen_max
        }
    }
}

impl Default for Capabilities {
    fn default() -> Self {
        Self {
            sources: vec![Source::Flatbed],
            resolutions: vec![75, 150, 200, 300, 600],
            colors: ColorMode::ALL.to_vec(),
            platen_max: (2550, 3508),
            adf_max: (2550, 4200),
            escl_version: None,
        }
    }
}

/// Finds all scanners reachable from this machine.
/// Looks for scanners: Bonjour (eSCL), SANE, scanners added by address
/// (`manual`) and network scanners found before (`known`), which are asked
/// directly when Bonjour misses them.
pub fn discover(timeout: Duration, manual: &[String], known: &[crate::config::KnownScanner]) -> Vec<ScannerInfo> {
    let sane = std::thread::spawn(sane::discover);
    let mut found = escl::discover(timeout);
    // Ask the remembered and hand-added addresses in parallel.
    let mut asks: Vec<(String, Option<String>, Option<String>)> = Vec::new(); // (base, known id, known name)
    for k in known {
        if !found.iter().any(|s| s.id == k.id) {
            asks.push((k.base.clone(), Some(k.id.clone()), Some(k.name.clone())));
        }
    }
    for url in manual {
        let base = escl::normalize_base(url);
        if !asks.iter().any(|a| a.0 == base) {
            asks.push((base, None, None));
        }
    }
    let answers: Vec<_> = asks
        .into_iter()
        .map(|(base, id, name)| std::thread::spawn(move || (escl::identify(&base), base, id, name)))
        .collect();
    for answer in answers {
        let Ok((info, base, known_id, known_name)) = answer.join() else { continue };
        match (info, known_id) {
            // A remembered scanner answered at its old address (and is still the same device).
            (Some(mut s), Some(id)) if s.id == id || s.id.starts_with("escl-url:") => {
                s.id = id;
                s.name = known_name.unwrap_or(s.name);
                if !found.iter().any(|f| f.id == s.id) {
                    log::info!("found {} at its last known address {base}", s.name);
                    found.push(s);
                }
            }
            (_, Some(_)) => {}
            // Added by hand: listed even when it does not answer right now.
            (info, None) => {
                let s = info.unwrap_or_else(|| ScannerInfo {
                    id: format!("escl-url:{base}"),
                    name: format!("{base} (manual)"),
                    backend: Backend::Escl { base: base.clone() },
                });
                if !found.iter().any(|f| f.id == s.id || f.backend == s.backend) {
                    found.push(s);
                }
            }
        }
    }
    if let Ok(mut s) = sane.join() {
        // AirScan devices also show up in SANE (airscan backend); prefer the native eSCL entry.
        if !found.is_empty() {
            s.retain(|d| match &d.backend {
                Backend::Sane { device } => {
                    !(device.starts_with("airscan:") || device.starts_with("escl:"))
                }
                _ => true,
            });
        }
        found.extend(s);
    }
    found
}

pub fn capabilities(scanner: &ScannerInfo) -> Result<Capabilities> {
    match &scanner.backend {
        Backend::Escl { base } => escl::capabilities(base),
        Backend::Sane { device } => sane::capabilities(device),
    }
}

/// Scans all pages and returns them as RGB images (colour reduction happens later).
pub fn scan(
    scanner: &ScannerInfo,
    settings: &ScanSettings,
    caps: &Capabilities,
    progress: &dyn Fn(String),
) -> Result<Vec<RgbImage>> {
    match &scanner.backend {
        Backend::Escl { base } => escl::scan(base, settings, caps, progress),
        Backend::Sane { device } => sane::scan(device, settings, progress),
    }
}
