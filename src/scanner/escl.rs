//! eSCL ("AirScan") network scanner backend.

use super::{Backend, Capabilities, ScannerInfo};
use crate::config::{ColorMode, ScanSettings, Source};
use anyhow::{anyhow, bail, Context, Result};
use image::RgbImage;
use std::net::IpAddr;
use std::time::{Duration, Instant};

const SERVICE: &str = "_uscan._tcp.local.";
const MAX_IMAGE_BYTES: u64 = 512 * 1024 * 1024;

fn agent(timeout: Duration) -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_global(Some(timeout))
        .http_status_as_error(false)
        .build()
        .into()
}

/// Accepts `host`, `host:port`, `http://host:port` or a full base URL and returns
/// an eSCL base URL without trailing slash.
pub fn normalize_base(input: &str) -> String {
    let mut s = input.trim().trim_end_matches('/').to_string();
    if !s.starts_with("http://") && !s.starts_with("https://") {
        s = format!("http://{s}");
    }
    let after_scheme = s.splitn(2, "://").nth(1).unwrap_or("");
    if !after_scheme.contains('/') {
        s.push_str("/eSCL");
    }
    s
}

/// Printer services that multi-function devices announce. Some devices stop
/// announcing their scanner service (e.g. in sleep mode) but keep these.
const PRINTER_SERVICES: [&str; 2] = ["_printer._tcp.local.", "_ipp._tcp.local."];

/// A printer announcement that may belong to a device that can also scan.
struct PrinterCandidate {
    uuid: Option<String>,
    name: String,
    host: String,
}

/// Prefers an IPv4 address of a resolved service; falls back to its host name.
fn service_host(svc: &mdns_sd::ResolvedService) -> (String, bool) {
    let mut addrs: Vec<IpAddr> = svc.addresses.iter().map(|a| a.to_ip_addr()).collect();
    addrs.sort_by_key(|a| !a.is_ipv4());
    match addrs.first() {
        Some(IpAddr::V4(a)) => (a.to_string(), true),
        _ => (svc.host.trim_end_matches('.').to_string(), false),
    }
}

/// Browses mDNS for eSCL scanners for `timeout`.
///
/// Scanners announce `_uscan._tcp`. Multi-function devices whose scanner
/// announcement is missing are found through their printer announcement and
/// asked directly whether they speak eSCL.
pub fn discover(timeout: Duration) -> Vec<ScannerInfo> {
    let mut found: Vec<ScannerInfo> = Vec::new();
    let daemon = match mdns_sd::ServiceDaemon::new() {
        Ok(d) => d,
        Err(e) => {
            log::warn!("mDNS unavailable: {e}");
            return found;
        }
    };
    let mut browsers = Vec::new();
    for service in std::iter::once(SERVICE).chain(PRINTER_SERVICES) {
        match daemon.browse(service) {
            Ok(rx) => browsers.push((service, rx)),
            Err(e) => log::warn!("mDNS browse for {service} failed: {e}"),
        }
    }
    let mut printers: Vec<PrinterCandidate> = Vec::new();
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        let mut idle = true;
        for (service, rx) in &browsers {
            while let Ok(event) = rx.try_recv() {
                idle = false;
                let mdns_sd::ServiceEvent::ServiceResolved(svc) = event else { continue };
                let txt = &svc.txt_properties;
                let uuid = txt
                    .get_property_val_str("UUID")
                    .or(txt.get_property_val_str("uuid"))
                    .map(|u| u.to_lowercase());
                let (host, ipv4) = service_host(&svc);
                if *service != SERVICE {
                    // Printer announcement: remember it unless the device says it cannot scan.
                    if txt.get_property_val_str("Scan").is_some_and(|v| v.eq_ignore_ascii_case("F")) {
                        continue;
                    }
                    let name = txt
                        .get_property_val_str("ty")
                        .map(str::to_string)
                        .unwrap_or_else(|| svc.fullname.split("._").next().unwrap_or(&svc.fullname).to_string());
                    if !printers.iter().any(|p| p.host == host || (uuid.is_some() && p.uuid == uuid)) {
                        printers.push(PrinterCandidate { uuid, name, host });
                    }
                    continue;
                }
                let rs = txt
                    .get_property_val_str("rs")
                    .unwrap_or("eSCL")
                    .trim_matches('/')
                    .to_string();
                let base = if rs.is_empty() {
                    format!("http://{host}:{}", svc.port)
                } else {
                    format!("http://{host}:{}/{rs}", svc.port)
                };
                let instance = svc
                    .fullname
                    .strip_suffix(&format!(".{SERVICE}"))
                    .unwrap_or(&svc.fullname)
                    .to_string();
                let name = txt
                    .get_property_val_str("ty")
                    .map(str::to_string)
                    .unwrap_or(instance);
                let id = match &uuid {
                    Some(u) => format!("escl:{u}"),
                    None => format!("escl:{}", svc.fullname),
                };
                if let Some(existing) = found.iter_mut().find(|s| s.id == id) {
                    // Same device seen on another interface; keep an IPv4 entry.
                    if ipv4 {
                        existing.backend = Backend::Escl { base };
                    }
                } else {
                    found.push(ScannerInfo {
                        id,
                        name,
                        backend: Backend::Escl { base },
                    });
                }
            }
        }
        if idle {
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    for (service, _) in &browsers {
        let _ = daemon.stop_browse(service);
    }
    let _ = daemon.shutdown();

    // Devices only seen as printers: ask them for eSCL scanner capabilities.
    let candidates: Vec<PrinterCandidate> = printers
        .into_iter()
        .filter(|p| !found.iter().any(|s| is_same_device(s, p)))
        .collect();
    let probes: Vec<_> = candidates
        .into_iter()
        .map(|p| std::thread::spawn(move || probe_printer(p)))
        .collect();
    for probe in probes {
        if let Ok(Some(scanner)) = probe.join() {
            if !found.iter().any(|s| s.id == scanner.id) {
                log::info!("found {} through its printer announcement", scanner.name);
                found.push(scanner);
            }
        }
    }
    found
}

fn is_same_device(scanner: &ScannerInfo, printer: &PrinterCandidate) -> bool {
    if let Some(u) = &printer.uuid {
        if scanner.id == format!("escl:{u}") {
            return true;
        }
    }
    matches!(&scanner.backend, Backend::Escl { base } if base_host(base) == Some(printer.host.as_str()))
}

/// Host part of an eSCL base URL (`http://host:port/eSCL` → `host`).
fn base_host(base: &str) -> Option<&str> {
    let rest = base.split_once("://")?.1;
    let authority = rest.split('/').next()?;
    Some(authority.rsplit_once(':').map_or(authority, |(h, _)| h))
}

/// Checks whether a printer also offers an eSCL scanner at the usual address.
fn probe_printer(p: PrinterCandidate) -> Option<ScannerInfo> {
    let mut scanner = identify(&format!("http://{}/eSCL", p.host))?;
    if let Some(u) = p.uuid {
        scanner.id = format!("escl:{u}");
    }
    scanner.name = p.name;
    Some(scanner)
}

/// Asks the eSCL scanner at `base` for its capabilities. Returns it with the
/// same id as its Bonjour announcement (from the UUID it reports) and its
/// model name, or `None` if nothing answers there.
pub fn identify(base: &str) -> Option<ScannerInfo> {
    let base = base.trim_end_matches('/').to_string();
    let mut resp = agent(Duration::from_secs(3)).get(&format!("{base}/ScannerCapabilities")).call().ok()?;
    if resp.status() != 200 {
        return None;
    }
    let body = resp.body_mut().read_to_string().ok()?;
    if !body.contains("ScannerCapabilities") {
        return None;
    }
    Some(identity_from_capabilities(&body, base))
}

fn identity_from_capabilities(xml: &str, base: String) -> ScannerInfo {
    let id = match xml_text(xml, "UUID") {
        Some(u) if !u.is_empty() => format!("escl:{}", u.to_lowercase()),
        _ => format!("escl-url:{base}"),
    };
    let name = xml_text(xml, "MakeAndModel")
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| base_host(&base).unwrap_or(&base).to_string());
    ScannerInfo { id, name, backend: Backend::Escl { base } }
}

/// Text of the first element named `local` (any namespace prefix) in `xml`.
fn xml_text(xml: &str, local: &str) -> Option<String> {
    let doc = roxmltree::Document::parse(xml).ok()?;
    doc.descendants()
        .find(|n| n.tag_name().name() == local)
        .and_then(|n| n.text())
        .map(|t| t.trim().to_string())
}

// ---- XML helpers ---------------------------------------------------------

fn children<'a>(node: roxmltree::Node<'a, 'a>, name: &'a str) -> impl Iterator<Item = roxmltree::Node<'a, 'a>> {
    node.children().filter(move |n| n.tag_name().name() == name)
}

fn descendants<'a>(node: roxmltree::Node<'a, 'a>, name: &'a str) -> impl Iterator<Item = roxmltree::Node<'a, 'a>> {
    node.descendants().filter(move |n| n.tag_name().name() == name)
}

fn text_of<'a>(node: roxmltree::Node<'a, 'a>, name: &str) -> Option<&'a str> {
    node.descendants()
        .find(|n| n.tag_name().name() == name)
        .and_then(|n| n.text())
        .map(str::trim)
}

fn max_size(caps: roxmltree::Node) -> Option<(u32, u32)> {
    let w = text_of(caps, "MaxWidth")?.parse().ok()?;
    let h = text_of(caps, "MaxHeight")?.parse().ok()?;
    Some((w, h))
}

pub fn parse_capabilities(xml: &str) -> Result<Capabilities> {
    let doc = roxmltree::Document::parse(xml).context("invalid capabilities XML")?;
    let root = doc.root_element();
    let mut caps = Capabilities {
        sources: Vec::new(),
        resolutions: Vec::new(),
        colors: Vec::new(),
        platen_max: (2550, 3508),
        adf_max: (2550, 4200),
        escl_version: text_of(root, "Version").map(str::to_string),
    };

    let mut input_caps = Vec::new();
    if let Some(platen) = descendants(root, "PlatenInputCaps").next() {
        caps.sources.push(Source::Flatbed);
        if let Some(m) = max_size(platen) {
            caps.platen_max = m;
        }
        input_caps.push(platen);
    }
    if let Some(adf) = descendants(root, "AdfSimplexInputCaps").next() {
        caps.sources.push(Source::Feeder);
        if let Some(m) = max_size(adf) {
            caps.adf_max = m;
        }
        input_caps.push(adf);
        let duplex = descendants(root, "AdfDuplexInputCaps").next().is_some()
            || descendants(root, "AdfOption").any(|n| n.text() == Some("Duplex"));
        if duplex {
            caps.sources.push(Source::FeederDuplex);
        }
    }

    for ic in &input_caps {
        for r in descendants(*ic, "DiscreteResolution") {
            if let Some(x) = children(r, "XResolution").next().and_then(|n| n.text()) {
                if let Ok(x) = x.trim().parse::<u32>() {
                    caps.resolutions.push(x);
                }
            }
        }
        if let Some(range) = descendants(*ic, "XResolutionRange").next() {
            let min: u32 = text_of(range, "Min").and_then(|s| s.parse().ok()).unwrap_or(75);
            let max: u32 = text_of(range, "Max").and_then(|s| s.parse().ok()).unwrap_or(600);
            for r in [75, 100, 150, 200, 300, 400, 600, 1200] {
                if r >= min && r <= max {
                    caps.resolutions.push(r);
                }
            }
        }
        for m in descendants(*ic, "ColorMode") {
            match m.text().map(str::trim) {
                Some("RGB24") | Some("RGB48") => caps.colors.push(ColorMode::Color),
                Some("Grayscale8") | Some("Grayscale16") => caps.colors.push(ColorMode::Gray),
                _ => {}
            }
        }
    }
    caps.resolutions.sort_unstable();
    caps.resolutions.dedup();
    if caps.resolutions.is_empty() {
        caps.resolutions = vec![75, 150, 300, 600];
    }
    if caps.colors.is_empty() {
        caps.colors.push(ColorMode::Color);
    }
    // Black & white is produced locally from a grayscale scan.
    caps.colors.push(ColorMode::BlackWhite);
    let mut seen = Vec::new();
    caps.colors.retain(|c| {
        let new = !seen.contains(c);
        seen.push(*c);
        new
    });
    caps.colors.sort_by_key(|c| ColorMode::ALL.iter().position(|x| x == c));
    if caps.sources.is_empty() {
        caps.sources.push(Source::Flatbed);
    }
    Ok(caps)
}

pub fn capabilities(base: &str) -> Result<Capabilities> {
    let url = format!("{base}/ScannerCapabilities");
    let mut resp = agent(Duration::from_secs(10))
        .get(&url)
        .call()
        .with_context(|| format!("cannot reach scanner at {url}"))?;
    if !resp.status().is_success() {
        bail!("scanner answered {} for {url}", resp.status());
    }
    let xml = resp.body_mut().read_to_string()?;
    parse_capabilities(&xml)
}

fn scanner_state(base: &str) -> Option<(String, String)> {
    let mut resp = agent(Duration::from_secs(10))
        .get(&format!("{base}/ScannerStatus"))
        .call()
        .ok()?;
    let xml = resp.body_mut().read_to_string().ok()?;
    let doc = roxmltree::Document::parse(&xml).ok()?;
    let root = doc.root_element();
    let state = text_of(root, "State").unwrap_or("").to_string();
    let adf = text_of(root, "AdfState").unwrap_or("").to_string();
    Some((state, adf))
}

/// Builds the ScanSettings request body.
pub fn scan_settings_xml(settings: &ScanSettings, caps: &Capabilities) -> String {
    let (max_w, max_h) = caps.max_for(settings.source);
    let (w, h) = match settings.page_size.mm() {
        Some((wmm, hmm)) => (
            ((wmm / 25.4 * 300.0).round() as u32).min(max_w),
            ((hmm / 25.4 * 300.0).round() as u32).min(max_h),
        ),
        None => (max_w, max_h),
    };
    let color = match settings.color {
        ColorMode::Color if caps.colors.contains(&ColorMode::Color) => "RGB24",
        ColorMode::Color => "Grayscale8",
        _ if caps.colors.contains(&ColorMode::Gray) => "Grayscale8",
        _ => "RGB24",
    };
    let source = if settings.source.is_feeder() { "Feeder" } else { "Platen" };
    let duplex = if settings.source.is_feeder() {
        format!(
            "\n  <scan:Duplex>{}</scan:Duplex>",
            settings.source == Source::FeederDuplex
        )
    } else {
        String::new()
    };
    let version = caps.escl_version.as_deref().unwrap_or("2.0");
    let res = settings.resolution;
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<scan:ScanSettings xmlns:scan="http://schemas.hp.com/imaging/escl/2011/05/03" xmlns:pwg="http://www.pwg.org/schemas/2010/12/sm">
  <pwg:Version>{version}</pwg:Version>
  <scan:Intent>Document</scan:Intent>
  <pwg:ScanRegions>
    <pwg:ScanRegion>
      <pwg:Height>{h}</pwg:Height>
      <pwg:ContentRegionUnits>escl:ThreeHundredthsOfInches</pwg:ContentRegionUnits>
      <pwg:Width>{w}</pwg:Width>
      <pwg:XOffset>0</pwg:XOffset>
      <pwg:YOffset>0</pwg:YOffset>
    </pwg:ScanRegion>
  </pwg:ScanRegions>
  <pwg:InputSource>{source}</pwg:InputSource>{duplex}
  <scan:ColorMode>{color}</scan:ColorMode>
  <scan:XResolution>{res}</scan:XResolution>
  <scan:YResolution>{res}</scan:YResolution>
  <pwg:DocumentFormat>image/jpeg</pwg:DocumentFormat>
  <scan:DocumentFormatExt>image/jpeg</scan:DocumentFormatExt>
</scan:ScanSettings>"#
    )
}

fn absolute_job_url(base: &str, location: &str) -> String {
    if location.starts_with("http://") || location.starts_with("https://") {
        return location.trim_end_matches('/').to_string();
    }
    // base = scheme://host:port/path → keep scheme://host:port
    let scheme_end = base.find("://").map(|i| i + 3).unwrap_or(0);
    let host_end = base[scheme_end..]
        .find('/')
        .map(|i| i + scheme_end)
        .unwrap_or(base.len());
    let origin = &base[..host_end];
    if location.starts_with('/') {
        format!("{origin}{}", location.trim_end_matches('/'))
    } else {
        format!("{base}/{}", location.trim_end_matches('/'))
    }
}

pub fn scan(
    base: &str,
    settings: &ScanSettings,
    caps: &Capabilities,
    progress: &dyn Fn(String),
) -> Result<Vec<RgbImage>> {
    if let Some((state, adf)) = scanner_state(base) {
        if settings.source.is_feeder() && adf.contains("Empty") {
            bail!("The document feeder is empty. Insert the pages and try again.");
        }
        if state == "Processing" || state == "Testing" {
            progress("Scanner is busy, waiting…".into());
        }
    }

    let http = agent(Duration::from_secs(300));
    let body = scan_settings_xml(settings, caps);
    log::debug!("ScanSettings:\n{body}");

    // Create the job (retry while the scanner is busy).
    let mut job_url = None;
    for attempt in 0..30 {
        let resp = http
            .post(&format!("{base}/ScanJobs"))
            .header("Content-Type", "text/xml")
            .send(body.as_bytes())
            .context("cannot start scan job")?;
        match resp.status().as_u16() {
            200 | 201 => {
                let loc = resp
                    .headers()
                    .get("Location")
                    .and_then(|v| v.to_str().ok())
                    .ok_or_else(|| anyhow!("scanner did not return a job location"))?;
                job_url = Some(absolute_job_url(base, loc));
                break;
            }
            503 => {
                progress(format!("Scanner busy, retrying ({})…", attempt + 1));
                std::thread::sleep(Duration::from_secs(2));
            }
            409 if settings.source.is_feeder() => {
                bail!("The scanner refused the job (409). Is the document feeder empty?")
            }
            code => bail!("The scanner rejected the scan settings (HTTP {code})."),
        }
    }
    let job_url = job_url.ok_or_else(|| anyhow!("scanner stayed busy"))?;
    log::info!("scan job {job_url}");

    let mut pages = Vec::new();
    let mut busy_retries = 0;
    loop {
        progress(format!("Scanning page {}…", pages.len() + 1));
        let mut resp = http
            .get(&format!("{job_url}/NextDocument"))
            .call()
            .context("lost connection to scanner")?;
        match resp.status().as_u16() {
            200 => {
                busy_retries = 0;
                let bytes = resp
                    .body_mut()
                    .with_config()
                    .limit(MAX_IMAGE_BYTES)
                    .read_to_vec()
                    .context("failed to download scanned page")?;
                progress(format!("Received page {} ({} KB)", pages.len() + 1, bytes.len() / 1024));
                let img = image::load_from_memory(&bytes)
                    .context("scanner sent an unreadable image")?
                    .to_rgb8();
                pages.push(img);
                if !settings.source.is_feeder() {
                    break;
                }
            }
            404 | 410 => break, // no more pages
            503 if busy_retries < 60 => {
                busy_retries += 1;
                std::thread::sleep(Duration::from_millis(1000));
            }
            code => {
                let _ = http.delete(&job_url).call();
                if pages.is_empty() {
                    bail!("Scanning failed (HTTP {code}).");
                }
                log::warn!("NextDocument returned {code}; keeping {} page(s)", pages.len());
                break;
            }
        }
    }
    if pages.is_empty() {
        bail!("The scanner returned no pages.");
    }
    Ok(pages)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_comes_from_capabilities() {
        let xml = r#"<?xml version="1.0"?><scan:ScannerCapabilities xmlns:scan="http://schemas.hp.com/imaging/escl/2011/05/03" xmlns:pwg="http://www.pwg.org/schemas/2010/12/sm">
            <pwg:MakeAndModel>HP LaserJet Pro MFP 4102dw</pwg:MakeAndModel>
            <scan:UUID>34F48E71-76F3-4ABE-9ECD-747C1FE7F64B</scan:UUID></scan:ScannerCapabilities>"#;
        let s = identity_from_capabilities(xml, "http://192.168.0.137/eSCL".into());
        assert_eq!(s.id, "escl:34f48e71-76f3-4abe-9ecd-747c1fe7f64b", "same id as the Bonjour announcement");
        assert_eq!(s.name, "HP LaserJet Pro MFP 4102dw");
        // Without UUID and model: identified by its address.
        let s = identity_from_capabilities("<ScannerCapabilities/>", "http://10.0.0.5:8080/eSCL".into());
        assert_eq!(s.id, "escl-url:http://10.0.0.5:8080/eSCL");
        assert_eq!(s.name, "10.0.0.5");
    }

    #[test]
    fn host_of_base_url() {
        assert_eq!(base_host("http://192.168.0.137:80/eSCL"), Some("192.168.0.137"));
        assert_eq!(base_host("http://HP.local/eSCL"), Some("HP.local"));
    }

    #[test]
    fn base_urls() {
        assert_eq!(normalize_base("192.168.1.5:8080"), "http://192.168.1.5:8080/eSCL");
        assert_eq!(normalize_base("http://h:80/eSCL/"), "http://h:80/eSCL");
        assert_eq!(
            absolute_job_url("http://h:8080/eSCL", "/eSCL/ScanJobs/1"),
            "http://h:8080/eSCL/ScanJobs/1"
        );
    }

    #[test]
    fn parses_capabilities() {
        let xml = r#"<scan:ScannerCapabilities xmlns:scan="s" xmlns:pwg="p">
          <pwg:Version>2.63</pwg:Version>
          <scan:Platen><scan:PlatenInputCaps><scan:MaxWidth>2550</scan:MaxWidth><scan:MaxHeight>3508</scan:MaxHeight>
          <scan:SettingProfiles><scan:SettingProfile><scan:ColorModes><scan:ColorMode>Grayscale8</scan:ColorMode><scan:ColorMode>RGB24</scan:ColorMode></scan:ColorModes>
          <scan:SupportedResolutions><scan:DiscreteResolutions>
            <scan:DiscreteResolution><scan:XResolution>300</scan:XResolution><scan:YResolution>300</scan:YResolution></scan:DiscreteResolution>
            <scan:DiscreteResolution><scan:XResolution>150</scan:XResolution><scan:YResolution>150</scan:YResolution></scan:DiscreteResolution>
          </scan:DiscreteResolutions></scan:SupportedResolutions></scan:SettingProfile></scan:SettingProfiles></scan:PlatenInputCaps></scan:Platen>
          <scan:Adf><scan:AdfSimplexInputCaps><scan:MaxWidth>2550</scan:MaxWidth><scan:MaxHeight>4200</scan:MaxHeight></scan:AdfSimplexInputCaps>
          <scan:AdfOptions><scan:AdfOption>Duplex</scan:AdfOption></scan:AdfOptions></scan:Adf>
        </scan:ScannerCapabilities>"#;
        let c = parse_capabilities(xml).unwrap();
        assert_eq!(c.sources, vec![Source::Flatbed, Source::Feeder, Source::FeederDuplex]);
        assert_eq!(c.resolutions, vec![150, 300]);
        assert_eq!(c.colors, vec![ColorMode::Color, ColorMode::Gray, ColorMode::BlackWhite]);
        assert_eq!(c.adf_max, (2550, 4200));
        assert_eq!(c.escl_version.as_deref(), Some("2.63"));
    }
}
