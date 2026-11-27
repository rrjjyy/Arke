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
use arke_core::thumbs::{Thumbnail, decode_design_thumbnail, decode_psd_composite};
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
            // CorelDRAW's own preview may contain artwork the vector converter cannot draw.
            if stored
                .as_ref()
                .is_some_and(|t| large || t.width.max(t.height) >= side)
            {
                return stored;
            }
            render_cdr(source.as_mut(), side)
                .filter(|t| t.has_visible_pixels() && (stored.is_none() || t.has_visible_detail()))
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

fn render_cdr(source: &mut dyn ReadSeek, side: u32) -> Option<Thumbnail> {
    static SVG: LazyLock<gpui::SvgRenderer> =
        LazyLock::new(|| gpui::SvgRenderer::new(Arc::new(())));
    let mut command = Command::new(tool("cdr/cdr2xhtml.exe")?);
    let dir = WorkDir::new()?;
    stage(source, &dir.0.join("source.cdr"), 0, None)?;
    let out = dir.0.join("pages.xhtml");
    command.arg("source.cdr").stdout(File::create(&out).ok()?);
    run(&mut command, &dir, &out)?;
    let bytes = fs::read(out).ok()?;
    let svg = first_svg(&bytes)?;
    crate::explorer::raster_svg(&SVG, &svg, side)
        .and_then(|image| crate::media::thumbnail_of(&image))
}

/// libcdr emits multiple SVG pages inside one XHTML document.
fn first_svg(bytes: &[u8]) -> Option<Vec<u8>> {
    let bytes = std::str::from_utf8(bytes).ok()?;
    for (open, close) in [("<svg:svg", "</svg:svg>"), ("<svg", "</svg>")] {
        let Some((_, page)) = bytes.split_once(open) else {
            continue;
        };
        let (page, _) = page.split_once(close)?;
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
        return Some(svg.into_bytes());
    }
    None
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
