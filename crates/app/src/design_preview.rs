//! Content previews for image and vector documents that Windows doesn't decode by itself.

use std::fs::{self, File};
use std::io::{self, Read, SeekFrom};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use arke_core::Fs;
use arke_core::fs::ReadSeek;
use arke_core::thumbs::{
    Thumbnail, decode_cdr_preview, decode_design_thumbnail, decode_psd_composite,
};
use gpui::{ParsedSvg, RenderImage, SvgRenderer};
use windows::Win32::Foundation::HANDLE;
use windows::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_ACTIVE_PROCESS,
    JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOB_OBJECT_LIMIT_PROCESS_MEMORY,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
    SetInformationJobObject,
};
use windows::Win32::System::Threading::{BELOW_NORMAL_PRIORITY_CLASS, CREATE_NO_WINDOW};

use crate::shell::Shell;

const MAX_INPUT: u64 = 256 * 1024 * 1024;
const MAX_OUTPUT: u64 = 32 * 1024 * 1024;
const HELPER_TIMEOUT: Duration = Duration::from_secs(12);
const HELPER_MEMORY: usize = 512 * 1024 * 1024;

pub(crate) fn render(
    fs: &dyn Fs,
    shell: &dyn Shell,
    path: &Path,
    extension: &str,
    side: u32,
    large: bool,
) -> Option<Thumbnail> {
    let mut source = fs.open(path).ok()?;
    let embedded =
        |reader: &mut Box<dyn ReadSeek>| decode_design_thumbnail(reader, extension, side);
    match extension {
        "cdr" => {
            let stored = embedded(&mut source).filter(Thumbnail::has_visible_pixels);
            if stored
                .as_ref()
                .is_some_and(|t| t.width.max(t.height) >= side)
            {
                return stored;
            }
            render_cdr(source.as_mut(), side)
                .and_then(|(image, _)| crate::media::thumbnail_of(&image))
                .or(stored)
        }
        "psd" | "psb" => {
            // Use the embedded bitmap in the grid when it already has enough pixels.
            let stored = if large { None } else { embedded(&mut source) };
            if stored
                .as_ref()
                .is_some_and(|t| t.width.max(t.height) >= side)
            {
                return stored;
            }
            decode_psd_composite(&mut source, side)
                .or(stored)
                .or_else(|| large.then(|| embedded(&mut source)).flatten())
        }
        "ai" | "eps" | "ps" => render_print_document(source.as_mut(), shell, extension, side)
            .or_else(|| embedded(&mut source)),
        _ => None,
    }
}

fn tool(relative: &str) -> Option<PathBuf> {
    let path = std::env::current_exe()
        .ok()?
        .parent()?
        .join("preview-tools")
        .join(relative);
    path.is_file().then_some(path)
}

static CDR_SVG: LazyLock<SvgRenderer> = LazyLock::new(|| SvgRenderer::new(Arc::new(())));
const CDR_PAGE_LIMIT: usize = 16;
const CDR_PROBE_SIDE: u32 = 512;
const CDR_MIN_EMBEDDED_SIDE: u32 = 1024;
const CDR_EMBEDDED_SIDE: u32 = 4096;

pub(crate) struct CdrVector(ParsedSvg);

impl CdrVector {
    pub(crate) fn render(&self, side: u32) -> Option<Arc<RenderImage>> {
        crate::explorer::raster_parsed_svg(&CDR_SVG, &self.0, side)
    }

    fn has_artwork(&self) -> bool {
        self.render(CDR_PROBE_SIDE)
            .and_then(|image| crate::media::thumbnail_of(&image))
            .is_some_and(|thumb| thumb.has_visible_detail())
    }
}

/// Render artwork from the original document. Embedded pixels must already be large enough to
/// fill the fitted preview without upscaling and must contain visible detail.
pub(crate) fn load_cdr(
    fs: &dyn Fs,
    path: &Path,
    target: (u32, u32),
) -> Option<(Arc<RenderImage>, Option<CdrVector>)> {
    let mut source = fs.open(path).ok()?;
    let side = target.0.max(target.1).clamp(1600, 3072);
    if let Some((image, vector)) = render_cdr(source.as_mut(), side) {
        return Some((image, Some(vector)));
    }
    let thumb = decode_cdr_preview(&mut source, CDR_EMBEDDED_SIDE, |thumb| {
        cdr_embedded_fits(thumb, target)
    })?;
    crate::media::to_render_image(thumb).map(|image| (image, None))
}

fn cdr_embedded_fits(thumb: &Thumbnail, target: (u32, u32)) -> bool {
    thumb.width.max(thumb.height) >= CDR_MIN_EMBEDDED_SIDE
        && (thumb.width >= target.0 || thumb.height >= target.1)
        && thumb.has_visible_detail()
}

fn render_cdr(source: &mut dyn ReadSeek, side: u32) -> Option<(Arc<RenderImage>, CdrVector)> {
    let mut command = Command::new(tool("cdr/cdr2xhtml.exe")?);
    let dir = WorkDir::new()?;
    stage(source, &dir.0.join("source.cdr"), 0, None)?;
    let out = dir.0.join("pages.xhtml");
    command.arg("source.cdr").stdout(File::create(&out).ok()?);
    run(&mut command, &dir, &out)?;
    let document = fs::read_to_string(out).ok()?;
    render_cdr_pages(&document, side)
}

fn render_cdr_pages(document: &str, side: u32) -> Option<(Arc<RenderImage>, CdrVector)> {
    cdr_pages(document).take(CDR_PAGE_LIMIT).find_map(|svg| {
        let vector = CdrVector(crate::explorer::parse_preview_svg(
            &CDR_SVG,
            svg.as_bytes(),
        )?);
        if !vector.has_artwork() {
            return None;
        }
        Some((vector.render(side)?, vector))
    })
}

/// libcdr emits one standalone SVG fragment per page inside XHTML. Copy declarations inherited
/// from the wrapper to each SVG fragment before parsing.
fn cdr_pages(document: &str) -> impl Iterator<Item = String> + '_ {
    let (open, close) = if document.contains("<svg:svg") {
        ("<svg:svg", "</svg:svg>")
    } else {
        ("<svg", "</svg>")
    };
    let mut rest = document;
    std::iter::from_fn(move || {
        while let Some((_, tail)) = rest.split_once(open) {
            rest = tail;
            if !tail.starts_with(|c: char| c == '>' || c.is_ascii_whitespace()) {
                continue;
            }
            let (page, next) = tail.split_once(close)?;
            rest = next;
            let (header, content) = page.split_once('>')?;
            let mut svg = String::with_capacity(page.len() + 160);
            svg.push_str(open);
            if open == "<svg:svg" && !header.contains("xmlns:svg") {
                svg.push_str(r#" xmlns:svg="http://www.w3.org/2000/svg""#);
            }
            if open == "<svg" && !header.contains("xmlns=") {
                svg.push_str(r#" xmlns="http://www.w3.org/2000/svg""#);
            }
            if !header.contains("xmlns:xlink") {
                svg.push_str(r#" xmlns:xlink="http://www.w3.org/1999/xlink""#);
            }
            svg.push_str(header);
            svg.push('>');
            svg.push_str(content);
            svg.push_str(close);
            return Some(svg);
        }
        None
    })
}

fn render_print_document(
    source: &mut dyn ReadSeek,
    shell: &dyn Shell,
    extension: &str,
    side: u32,
) -> Option<Thumbnail> {
    let mut header = [0; 32];
    source.rewind().ok()?;
    source.read_exact(&mut header).ok()?;
    let dir = WorkDir::new()?;
    let pdf = dir.0.join("document.pdf");
    if extension == "ai" && header.starts_with(b"%PDF-") {
        stage(source, &pdf, 0, None)?;
    } else {
        let dos_eps = header.starts_with(&[0xc5, 0xd0, 0xd3, 0xc6]);
        let (offset, length) = if dos_eps {
            let offset = u64::from(u32::from_le_bytes(header[4..8].try_into().ok()?));
            let length = u64::from(u32::from_le_bytes(header[8..12].try_into().ok()?));
            if offset < 30 || length == 0 {
                return None;
            }
            (offset, Some(length))
        } else if header.starts_with(b"%!PS") {
            (0, None)
        } else {
            return None;
        };
        let mut command = Command::new(tool("ghostscript/bin/gswin64c.exe")?);
        stage(source, &dir.0.join("source.ps"), offset, length)?;
        command
            .env_remove("GS_OPTIONS")
            .env_remove("GS_LIB")
            .env_remove("GS_FONTPATH")
            .args([
                "-dSAFER",
                "-dBATCH",
                "-dNOPAUSE",
                "-dFirstPage=1",
                "-dLastPage=1",
                "-sDEVICE=pdfwrite",
                "-sOutputFile=document.pdf",
            ]);
        if dos_eps || extension != "ps" || header.windows(4).any(|w| w == b"EPSF") {
            command.arg("-dEPSCrop");
        }
        command.args(["-f", "source.ps"]).stdout(Stdio::null());
        run(&mut command, &dir, &pdf)?;
    }
    shell.pdf_thumbnail(&pdf, side).ok().flatten()
}

fn stage(
    source: &mut dyn ReadSeek,
    destination: &Path,
    offset: u64,
    length: Option<u64>,
) -> Option<()> {
    let end = source.seek(SeekFrom::End(0)).ok()?;
    let length = length.unwrap_or(end.checked_sub(offset)?);
    if !(1..=MAX_INPUT).contains(&length) || offset.checked_add(length)? > end {
        return None;
    }
    source.seek(SeekFrom::Start(offset)).ok()?;
    let copied = io::copy(
        &mut source.take(length),
        &mut File::create(destination).ok()?,
    )
    .ok()?;
    (copied == length).then_some(())
}

fn run(command: &mut Command, dir: &WorkDir, out: &Path) -> Option<()> {
    let mut child = command
        .creation_flags(CREATE_NO_WINDOW.0 | BELOW_NORMAL_PRIORITY_CLASS.0)
        .current_dir(&dir.0)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let Some(_job) = bounded_job(&child) else {
        // It can finish before it is assigned, especially on a format error.
        if child
            .try_wait()
            .ok()
            .flatten()
            .is_some_and(|status| status.success())
        {
            return complete_output(out);
        }
        let _ = child.kill();
        let _ = child.wait();
        return None;
    };
    let deadline = Instant::now() + HELPER_TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.success().then(|| complete_output(out)).flatten(),
            Ok(None) if Instant::now() < deadline && output_size(out) <= MAX_OUTPUT => {
                std::thread::sleep(Duration::from_millis(15));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
}

fn complete_output(path: &Path) -> Option<()> {
    (1..=MAX_OUTPUT).contains(&output_size(path)).then_some(())
}

fn output_size(path: &Path) -> u64 {
    fs::metadata(path).map_or(0, |meta| meta.len())
}

fn bounded_job(child: &Child) -> Option<OwnedHandle> {
    // SAFETY: the job handle is newly owned, the child handle is borrowed until assignment,
    // and the extended limit information lives for the duration of the Win32 call.
    unsafe {
        let job = CreateJobObjectW(None, None).ok()?;
        let owned = OwnedHandle::from_raw_handle(job.0);
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
            | JOB_OBJECT_LIMIT_ACTIVE_PROCESS
            | JOB_OBJECT_LIMIT_PROCESS_MEMORY;
        limits.BasicLimitInformation.ActiveProcessLimit = 1;
        limits.ProcessMemoryLimit = HELPER_MEMORY;
        SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            (&raw const limits).cast(),
            size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        )
        .ok()?;
        AssignProcessToJobObject(job, HANDLE(child.as_raw_handle())).ok()?;
        Some(owned)
    }
}

struct WorkDir(PathBuf);

impl WorkDir {
    fn new() -> Option<Self> {
        static SERIAL: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir();
        for _ in 0..8 {
            let serial = SERIAL.fetch_add(1, Ordering::Relaxed);
            let path = dir.join(format!("arke-design-{}-{serial}", std::process::id()));
            match fs::create_dir(&path) {
                Ok(()) => return Some(Self(path)),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                Err(_) => return None,
            }
        }
        None
    }
}

impl Drop for WorkDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skips_blank_cdr_pages_and_rerenders_the_artwork_at_zoom_size() -> anyhow::Result<()> {
        let document = r#"<html><body>
            <svg:svg width="200" height="100"></svg:svg>
            <svg:svg width="100" height="200">
                <svg:rect width="100" height="200" fill="white"/>
            </svg:svg>
            <svg:svg width="200" height="100">
                <svg:rect x="25" y="20" width="150" height="60" fill="red"/>
            </svg:svg></body></html>"#;
        let (fit, vector) = render_cdr_pages(document, 1600)
            .ok_or_else(|| anyhow::anyhow!("the third page has artwork"))?;
        let zoom = vector
            .render(4096)
            .ok_or_else(|| anyhow::anyhow!("the saved page can be rasterized again"))?;
        assert_eq!((fit.size(0).width.0, fit.size(0).height.0), (1600, 800));
        assert_eq!((zoom.size(0).width.0, zoom.size(0).height.0), (4096, 2048));
        let pixels = crate::media::thumbnail_of(&zoom)
            .ok_or_else(|| anyhow::anyhow!("zoom image has pixels"))?;
        let center = (pixels.height / 2 * pixels.width + pixels.width / 2) as usize * 4;
        assert_eq!(&pixels.rgba[center..center + 4], &[255, 0, 0, 255]);
        Ok(())
    }

    #[test]
    fn embedded_cdr_image_must_fit_at_native_resolution() {
        let mut thumb = Thumbnail {
            width: 512,
            height: 256,
            rgba: vec![255, 0, 0, 255, 0, 0, 255, 255],
        };
        assert!(!cdr_embedded_fits(&thumb, (480, 400)));
        thumb.width = 1200;
        thumb.height = 600;
        assert!(!cdr_embedded_fits(&thumb, (1400, 800)));
        assert!(cdr_embedded_fits(&thumb, (1200, 800)));
        assert!(cdr_embedded_fits(&thumb, (1400, 600)));
        thumb.rgba.fill(255);
        assert!(!cdr_embedded_fits(&thumb, (1200, 800)));
    }
}
