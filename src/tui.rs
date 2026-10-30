//! Terminal lifecycle for LocalPDF-TUI: raw mode, alternate screen,
//! panic-safe restoration, and the event loop that feeds `App`.

use crossterm::cursor::{Hide, Show};
use crossterm::event::{Event, KeyCode, KeyEventKind, KeyModifiers, KeyEvent};
use crossterm::execute;
use crossterm::terminal::{EnterAlternateScreen, LeaveAlternateScreen};
use ratatui::backend::CrosstermBackend;
use ratatui::Terminal;

use std::collections::VecDeque;
use std::io::stdout;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::engine::Engine;
use crate::error::{AppError, AppResult};
use crate::ui;

/// Which operations the dashboard offers, in display order.
pub const OPS: &[&str] = &[
    "Merge",
    "Split",
    "Compress",
    "Rotate",
    "Delete",
    "Info",
    "Watermark",
    "PageNum",
    "Metadata",
    "Extract Text",
    "Extract Images",
    "Scrub",
    "TOC",
    "Convert",
];
pub const OPS_DESC: &[&str] = &[
    "concatenate the whole file queue into one document",
    "extract page ranges — or `even` / `odd` — from the highlighted file",
    "rebuild + flate-compress the highlighted file",
    "set /Rotate on pages — input `ranges:degrees`, e.g. 1,3:90",
    "remove page ranges from the highlighted file",
    "report pages, size, encryption and metadata",
    "stamp a diagonal text watermark on every page",
    "print the 1-based page number on each page",
    "set one Info key — input `Key=Value`, e.g. Title=Q3",
    "pull text out of pages — input ranges optional (blank = all)",
    "pull embedded images into `output/<name>-images/`",
    "strip /Info + XMP metadata so a shared copy leaks nothing",
    "list the document's bookmarks with resolved page numbers",
    "text → docx/xlsx/html/txt — type the target below",
];

/// Operations whose context input line is a page range spec.
pub const HAS_RANGE_INPUT: &[usize] = &[1, 4, 9]; // Split, Delete, Extract Text
/// The rotate op takes `ranges:degrees` in the input line.
pub const ROTATE_INPUT: usize = 3;
/// The watermark, metadata and convert ops take free-text input lines.
pub const TEXT_INPUT: &[usize] = &[6, 8, 13]; // Watermark, Metadata, Convert

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Panel {
    Queue,
    Ops,
}

/// Top-level input mode: the dashboard, the add-file path prompt started
/// with `[f]`, or the quit confirmation started with `[q]`/`[esc]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Normal,
    AddFile,
    ConfirmQuit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatusKind {
    Info,
    Ok,
    Error,
}

#[derive(Debug, Clone)]
pub struct QueueEntry {
    pub path: PathBuf,
    pub size_kb: u64,
}

/// Outcome of a worker-thread job, delivered through the channel.
enum JobResult {
    Ok(String),
    Err(String),
}

/// A long-running operation executing on a worker thread so the UI stays
/// responsive (spinner + elapsed time) while the engine grinds.
pub struct Job {
    rx: std::sync::mpsc::Receiver<JobResult>,
    pub label: String,
    started: std::time::Instant,
}

impl Job {
    /// Milliseconds since the job started — the UI turns this into a
    /// spinner frame, so no extra tick state is needed.
    pub fn elapsed_ms(&self) -> u64 {
        self.started.elapsed().as_millis() as u64
    }
}

/// All interactive state. The render pass (`ui::render`) is a pure reader of
/// this struct; all mutation happens in `handle_key`, so the draw loop never
/// allocates beyond the widget text it pre-computes here.
pub struct App {
    pub engine: Engine,
    pub queue: Vec<QueueEntry>,
    pub queue_lines: Vec<String>,
    pub q_index: usize,
    pub ops_index: usize,
    pub focus: Panel,
    pub ctx_input: String,
    pub mode: Mode,
    pub file_input: String,
    pub log: VecDeque<String>,
    sample_counter: u32,
    should_quit: bool,
    job: Option<Job>,
}

impl App {
    pub fn new(engine: Engine) -> Self {
        let base = crate::engine::strip_verbatim_prefix(engine.root());
        let mut app = Self {
            engine,
            queue: Vec::new(),
            queue_lines: Vec::new(),
            q_index: 0,
            ops_index: 0,
            focus: Panel::Queue,
            ctx_input: String::new(),
            mode: Mode::Normal,
            file_input: String::new(),
            log: VecDeque::new(),
            sample_counter: 0,
            should_quit: false,
            job: None,
        };
        app.set_log(
            StatusKind::Info,
            &format!(
                "ready — base folder {base} (originals/ · output/) · [a] sample · [f] add files · [d] remove · [enter] run · [q] quit"
            ),
        );
        app
    }

    /// Currently running worker job, if any (label + elapsed ms) — the
    /// render pass animates a spinner from these.
    pub fn job_info(&self) -> Option<(&str, u64)> {
        self.job.as_ref().map(|j| (j.label.as_str(), j.elapsed_ms()))
    }

    fn set_log(&mut self, kind: StatusKind, msg: &str) {
        let mark = match kind {
            StatusKind::Ok => "✓",
            StatusKind::Error => "✗",
            StatusKind::Info => "·",
        };
        self.log.push_back(format!("{mark} {msg}"));
        while self.log.len() > 3 {
            self.log.pop_front();
        }
    }

    fn rebuild_queue_lines(&mut self) {
        self.queue_lines = self
            .queue
            .iter()
            .enumerate()
            .map(|(i, e)| {
                let name = e
                    .path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                format!("{:>2}. {}  ·  {} KB", i + 1, name, e.size_kb)
            })
            .collect();
    }

    /// `[a]` — generate a real one-page sample PDF in the workspace and queue
    /// it, so merge/split can be demonstrated with zero external input.
    fn add_sample(&mut self) {
        self.sample_counter += 1;
        let n = self.sample_counter;
        let name = format!("sample_{n}.pdf");
        match self.engine.generate_sample(&name, &format!("Sample PDF {n}")) {
            Ok(path) => {
                let size_kb = path.metadata().map(|m| m.len() / 1024).unwrap_or(0);
                self.queue.push(QueueEntry { path, size_kb });
                self.rebuild_queue_lines();
                self.q_index = self.queue.len() - 1;
                self.focus = Panel::Queue;
                self.set_log(StatusKind::Ok, &format!("queued {name} ({size_kb} KB)"));
            }
            Err(e) => self.set_log(StatusKind::Error, &format!("sample generation failed: {e}")),
        }
    }

    /// `[f]` — start the add-file prompt: type one or more paths
    /// (`;`-separated) into the bottom input line, confirm with [enter].
    /// Paths may be workspace-relative or absolute (Downloads, Desktop,
    /// Documents are trusted read roots).
    fn start_add_file(&mut self) {
        self.mode = Mode::AddFile;
        self.file_input.clear();
        self.focus = Panel::Queue;
        self.set_log(
            StatusKind::Info,
            "add files: type a path (or several, separated by ; — quotes ok) — [enter] add · [esc] cancel",
        );
    }

    /// Commit the typed path(s): resolve each through the sandbox engine
    /// and queue them. Rejected paths log an error and drop back to the
    /// dashboard; accepted ones join the queue.
    fn commit_add_file(&mut self) {
        let spec = self.file_input.trim().to_string();
        self.mode = Mode::Normal;
        self.file_input.clear();
        if spec.is_empty() {
            self.set_log(StatusKind::Error, "empty path — nothing added");
            return;
        }
        let mut added = 0u32;
        let mut rejected = 0u32;
        for piece in spec.split(';') {
            let piece = piece.trim();
            // Users often wrap paths in quotes (spaces, shell paste) — the
            // quotes are not part of the path, and a leading `"` would make
            // an absolute path look relative.
            let piece = piece.trim_matches(|c| c == '"' || c == '\'');
            if piece.is_empty() {
                continue;
            }
            let path = match self.engine.resolve(Path::new(piece)) {
                Ok(p) => p,
                Err(e) => {
                    rejected += 1;
                    self.set_log(StatusKind::Error, &format!("cannot add '{piece}': {e}"));
                    continue;
                }
            };
            let size_kb = path.metadata().map(|m| m.len() / 1024).unwrap_or(0);
            self.queue.push(QueueEntry { path, size_kb });
            added += 1;
        }
        if added > 0 {
            self.rebuild_queue_lines();
            self.q_index = self.queue.len() - 1;
            self.focus = Panel::Queue;
            self.set_log(
                StatusKind::Ok,
                &format!(
                    "added {added} file{} to the queue",
                    if added == 1 { "" } else { "s" }
                ),
            );
        } else if rejected > 0 {
            // The per-path errors above already logged; keep focus.
        }
    }

    /// The highlighted queue file (bounds-checked) — the source for every
    /// single-file operation.
    fn active_source(&self) -> Option<&PathBuf> {
        if self.queue.is_empty() {
            return None;
        }
        let idx = self.q_index.min(self.queue.len() - 1);
        Some(&self.queue[idx].path)
    }

    /// Run `work` on a worker thread; results arrive through the channel
    /// and are drained by [`App::pump`]. The label drives the live
    /// spinner banner while the job is in flight.
    fn spawn_job(
        &mut self,
        label: String,
        work: impl FnOnce(Engine) -> Result<String, String> + Send + 'static,
    ) {
        let engine = self.engine.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let outcome: JobResult = match work(engine) {
                Ok(msg) => JobResult::Ok(msg),
                Err(msg) => JobResult::Err(msg),
            };
            let _ = tx.send(outcome);
        });
        self.job = Some(Job {
            rx,
            label,
            started: std::time::Instant::now(),
        });
    }

    /// Drain finished worker jobs into the status log. Called every
    /// iteration of the event loop; headless tests call it on demand.
    pub fn pump(&mut self) {
        let Some(job) = self.job.as_ref() else {
            return;
        };
        // Drain finished results into a local buffer first: `job` is an
        // immutable borrow of `self.job`, and `set_log` needs it back.
        let mut results: Vec<JobResult> = Vec::new();
        while let Ok(res) = job.rx.try_recv() {
            results.push(res);
        }
        if results.is_empty() {
            return;
        }
        self.job = None;
        for res in results {
            match res {
                JobResult::Ok(msg) => self.set_log(StatusKind::Ok, &msg),
                JobResult::Err(msg) => self.set_log(StatusKind::Error, &msg),
            }
        }
    }

    /// `[d]` — drop the highlighted queue entry.
    fn remove_selected(&mut self) {
        if self.queue.is_empty() {
            self.set_log(StatusKind::Info, "queue is empty — nothing to remove");
            return;
        }
        let name = self.queue[self.q_index]
            .path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        self.queue.remove(self.q_index);
        if self.q_index >= self.queue.len() {
            self.q_index = self.queue.len().saturating_sub(1);
        }
        self.rebuild_queue_lines();
        self.set_log(StatusKind::Info, &format!("removed '{name}' from the queue"));
    }

    /// `[q]`/`[esc]` — quit immediately when the queue is empty, otherwise
    /// ask for confirmation so a half-built job list isn't lost by
    /// accident.
    fn request_quit(&mut self) {
        if self.queue.is_empty() && self.job.is_none() {
            self.should_quit = true;
            return;
        }
        self.mode = Mode::ConfirmQuit;
        self.set_log(StatusKind::Info, "quit? [y] yes · [n] keep working");
    }

    /// Answer the quit confirmation.
    fn answer_quit(&mut self, yes: bool) {
        self.mode = Mode::Normal;
        if yes {
            self.should_quit = true;
        } else {
            self.set_log(StatusKind::Info, "staying — queue kept");
        }
    }

    /// Parse the rotate input line `ranges:degrees` (degrees optional,
    /// defaults to 90).
    fn parse_rotate_input(&self) -> Result<(String, u32), String> {
        let spec = self.ctx_input.trim();
        if spec.is_empty() {
            return Err("type a page range for rotate, e.g. 1,3:90".into());
        }
        let (range_part, deg_part) = match spec.split_once(':') {
            Some((r, d)) => (r.trim(), d.trim()),
            None => (spec, "90"),
        };
        if range_part.is_empty() {
            return Err("missing page range before ':'".into());
        }
        let degrees = deg_part
            .parse::<u32>()
            .map_err(|_| format!("'{}' is not a number (use 90, 180, 270)", deg_part))?;
        Ok((range_part.to_string(), degrees))
    }

    /// Run the highlighted operation: validate inputs synchronously, then
    /// hand the real work to a worker thread ([`App::spawn_job`]) so the
    /// dashboard stays alive with a spinner while the engine grinds.
    fn run_selected_op(&mut self) {
        let op = self.ops_index;
        match op {
            0 => {
                // Merge: archive the whole queue, one output document.
                if self.queue.is_empty() {
                    self.set_log(StatusKind::Error, "queue is empty — press [a] to add a sample file or [f] your own");
                    return;
                }
                let paths: Vec<PathBuf> = self.queue.iter().map(|e| e.path.clone()).collect();
                let n = paths.len();
                let archived = paths.clone();
                let out = self.engine.root().join("output").join("merged.pdf");
                let label = format!("merge {n} file{}", if n == 1 { "" } else { "s" });
                self.spawn_job(label, move |engine| {
                    engine.prepare_workdirs().map_err(|e| e.to_string())?;
                    engine
                        .archive_originals(&archived)
                        .map_err(|e| e.to_string())?;
                    let report = engine.merge(&archived, &out).map_err(|e| e.to_string())?;
                    Ok(format!(
                        "merged {n} file{} → {} ({} pages) · originals kept",
                        if n == 1 { "" } else { "s" },
                        report.output_file,
                        report.pages
                    ))
                });
            }
            1 => {
                // Split: page ranges, or the `even` / `odd` keyword.
                let Some(source) = self.require_source() else { return; };
                let spec = self.ctx_input.trim().to_string();
                if spec.is_empty() {
                    self.set_log(StatusKind::Error, "type a page range (e.g. 1-3,5) or even/odd");
                    return;
                }
                let out = self.stuffixed("split");
                self.spawn_job(format!("split '{spec}'"), move |engine| {
                    engine.prepare_workdirs().map_err(|e| e.to_string())?;
                    engine.archive_originals(std::slice::from_ref(&source)).map_err(|e| e.to_string())?;
                    engine
                        .split(&source, &spec, &out)
                        .map(|r| format!("split '{spec}' → {} ({} pages)", r.output_file, r.pages))
                        .map_err(|e| e.to_string())
                });
            }
            2 => {
                // Compress.
                let Some(source) = self.require_source() else { return; };
                let out = self.stuffixed("compressed");
                let stem = source.file_stem().and_then(|s| s.to_str()).unwrap_or("file");
                self.spawn_job(format!("compress · {stem}"), move |engine| {
                    engine.prepare_workdirs().map_err(|e| e.to_string())?;
                    engine.archive_originals(std::slice::from_ref(&source)).map_err(|e| e.to_string())?;
                    engine
                        .compress(&source, &out, 9)
                        .map(|r| format!("compressed → {} ({} pages)", r.output_file, r.pages))
                        .map_err(|e| e.to_string())
                });
            }
            3 => {
                // Rotate.
                let Some(source) = self.require_source() else { return; };
                let (spec, degrees) = match self.parse_rotate_input() {
                    Ok(v) => v,
                    Err(msg) => {
                        self.set_log(StatusKind::Error, &msg);
                        return;
                    }
                };
                let out = self.stuffixed("rotated");
                self.spawn_job(format!("rotate '{spec}' by {degrees}°"), move |engine| {
                    engine.prepare_workdirs().map_err(|e| e.to_string())?;
                    engine.archive_originals(std::slice::from_ref(&source)).map_err(|e| e.to_string())?;
                    engine
                        .rotate(&source, &spec, degrees, &out)
                        .map(|r| format!("rotated '{spec}' by {degrees}° → {} ({} pages)", r.output_file, r.pages))
                        .map_err(|e| e.to_string())
                });
            }
            4 => {
                // Delete pages.
                let Some(source) = self.require_source() else { return; };
                let spec = self.ctx_input.trim().to_string();
                if spec.is_empty() {
                    self.set_log(StatusKind::Error, "type the page ranges to delete (e.g. 2,4-5) or even/odd");
                    return;
                }
                let out = self.stuffixed("trimmed");
                self.spawn_job(format!("delete '{spec}'"), move |engine| {
                    engine.prepare_workdirs().map_err(|e| e.to_string())?;
                    engine.archive_originals(std::slice::from_ref(&source)).map_err(|e| e.to_string())?;
                    engine
                        .delete_pages(&source, &spec, &out)
                        .map(|r| format!("deleted '{spec}' → {} ({} pages kept)", r.output_file, r.pages))
                        .map_err(|e| e.to_string())
                });
            }
            5 => {
                // Info: read-only, no archive.
                let Some(source) = self.require_source() else { return; };
                let stem = source.file_stem().and_then(|s| s.to_str()).unwrap_or("file");
                self.spawn_job(format!("info · {stem}"), move |engine| {
                    let r = engine.info(&source).map_err(|e| e.to_string())?;
                    Ok(format!(
                        "{}: {} pages · {} KB · {} · '{}'",
                        r.source_file,
                        r.pages,
                        r.file_size_bytes / 1024,
                        if r.encrypted { "encrypted" } else { "plain" },
                        r.title.clone().unwrap_or_default()
                    ))
                });
            }
            6 => {
                // Watermark.
                let Some(source) = self.require_source() else { return; };
                let text = self.ctx_input.trim().to_string();
                if text.is_empty() {
                    self.set_log(StatusKind::Error, "type the watermark text first, e.g. DRAFT");
                    return;
                }
                let out = self.stuffixed("watermarked");
                self.spawn_job(format!("watermark '{text}'"), move |engine| {
                    engine.prepare_workdirs().map_err(|e| e.to_string())?;
                    engine.archive_originals(std::slice::from_ref(&source)).map_err(|e| e.to_string())?;
                    engine
                        .watermark(&source, &text, &out)
                        .map(|r| format!("watermarked '{text}' → {} ({} pages)", r.output_file, r.pages))
                        .map_err(|e| e.to_string())
                });
            }
            7 => {
                // Page numbers.
                let Some(source) = self.require_source() else { return; };
                let out = self.stuffixed("numbered");
                let stem = source.file_stem().and_then(|s| s.to_str()).unwrap_or("file");
                self.spawn_job(format!("page numbers · {stem}"), move |engine| {
                    engine.prepare_workdirs().map_err(|e| e.to_string())?;
                    engine.archive_originals(std::slice::from_ref(&source)).map_err(|e| e.to_string())?;
                    engine
                        .page_numbers(&source, &out)
                        .map(|r| format!("numbered → {} ({} pages)", r.output_file, r.pages))
                        .map_err(|e| e.to_string())
                });
            }
            8 => {
                // Metadata.
                let Some(source) = self.require_source() else { return; };
                let spec = self.ctx_input.trim().to_string();
                let Some((key, value)) = spec.split_once('=').and_then(|(k, v)| {
                    let k = k.trim();
                    (!k.is_empty()).then(|| (k.to_string(), v.trim().to_string()))
                }) else {
                    self.set_log(StatusKind::Error, "type a Key=Value pair, e.g. Title=Q3");
                    return;
                };
                let out = self.stuffixed("meta");
                self.spawn_job(format!("set {key}='{value}'"), move |engine| {
                    let pairs = vec![(key.clone(), value.clone())];
                    engine.prepare_workdirs().map_err(|e| e.to_string())?;
                    engine.archive_originals(std::slice::from_ref(&source)).map_err(|e| e.to_string())?;
                    engine
                        .set_metadata(&source, &pairs, &out)
                        .map(|r| format!("set {key}='{value}' → {} ({} pages)", r.output_file, r.pages))
                        .map_err(|e| e.to_string())
                });
            }
            9 => {
                // Extract text: read-only (optionally written to a file).
                let Some(source) = self.require_source() else { return; };
                let spec = self.ctx_input.trim().to_string();
                let spec = if spec.is_empty() { None } else { Some(spec) };
                let stem = source.file_stem().and_then(|s| s.to_str()).unwrap_or("file");
                self.spawn_job(format!("extract text · {stem}"), move |engine| {
                    let r = engine
                        .extract_text(&source, spec.as_deref(), None)
                        .map_err(|e| e.to_string())?;
                    let preview = r
                        .text
                        .as_deref()
                        .and_then(|t| t.lines().find(|l| !l.trim().is_empty()))
                        .unwrap_or("");
                    Ok(format!(
                        "extracted {} chars from {} page{} · '{}'",
                        r.characters,
                        r.pages,
                        if r.pages == 1 { "" } else { "s" },
                        preview.chars().take(28).collect::<String>()
                    ))
                });
            }
            10 => {
                // Extract images into output/<stem>-images/.
                let Some(source) = self.require_source() else { return; };
                let stem = source
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("out")
                    .to_string();
                let out_dir = self.engine.output_dir().join(format!("{stem}-images"));
                self.spawn_job(format!("extract images ({stem})"), move |engine| {
                    let r = engine
                        .extract_images(&source, &out_dir)
                        .map_err(|e| e.to_string())?;
                    Ok(format!(
                        "pulled {} image{} → {} ({} unsupported)",
                        r.found,
                        if r.found == 1 { "" } else { "s" },
                        out_dir.display(),
                        r.skipped
                    ))
                });
            }
            11 => {
                // Scrub: strip /Info + XMP so a shared copy leaks nothing.
                let Some(source) = self.require_source() else { return; };
                let out = self.stuffixed("scrubbed");
                let stem = source.file_stem().and_then(|s| s.to_str()).unwrap_or("file");
                self.spawn_job(format!("scrub · {stem}"), move |engine| {
                    engine.prepare_workdirs().map_err(|e| e.to_string())?;
                    engine.archive_originals(std::slice::from_ref(&source)).map_err(|e| e.to_string())?;
                    let r = engine.scrub(&source, &out).map_err(|e| e.to_string())?;
                    let removed = if r.removed.is_empty() {
                        "nothing to strip".to_string()
                    } else {
                        r.removed.join("+")
                    };
                    Ok(format!("scrubbed [{removed}] → {} ({} pages)", r.output_file, r.pages))
                });
            }
            12 => {
                // TOC: flatten the bookmark tree.
                let Some(source) = self.require_source() else { return; };
                let stem = source.file_stem().and_then(|s| s.to_str()).unwrap_or("file");
                self.spawn_job(format!("bookmarks · {stem}"), move |engine| {
                    let r = engine.toc(&source).map_err(|e| e.to_string())?;
                    if r.entries.is_empty() {
                        Ok(format!("no bookmarks in a {}-page document", r.pages))
                    } else {
                        let first = &r.entries[0];
                        Ok(format!(
                            "{} bookmark{} · first: '{}' p.{}",
                            r.entries.len(),
                            if r.entries.len() == 1 { "" } else { "s" },
                            first.title.chars().take(24).collect::<String>(),
                            first.page.map(|p| p.to_string()).unwrap_or_else(|| "?".into())
                        ))
                    }
                });
            }
            13 => {
                // Convert: text-based export to docx/xlsx/html/txt.
                let Some(source) = self.require_source() else { return; };
                let target = self.ctx_input.trim().to_ascii_lowercase();
                if !matches!(target.as_str(), "docx" | "xlsx" | "html" | "txt") {
                    self.set_log(
                        StatusKind::Error,
                        "type the target: docx · xlsx · html · txt",
                    );
                    return;
                }
                let out = self.stuffixed(&target);
                self.spawn_job(format!("convert → {target}"), move |engine| {
                    engine.prepare_workdirs().map_err(|e| e.to_string())?;
                    engine.archive_originals(std::slice::from_ref(&source)).map_err(|e| e.to_string())?;
                    let r = engine
                        .convert(&source, &target, Some(&out))
                        .map_err(|e| e.to_string())?;
                    Ok(format!(
                        "converted {} chars → {} ({target})",
                        r.characters,
                        r.output_file
                    ))
                });
            }
            _ => unreachable!("OPS must match OPS_DESC"),
        }
    }

    /// The highlighted source file, or a logged error + control back to
    /// the caller's `return` site (used by every single-file op).
    fn require_source(&mut self) -> Option<PathBuf> {
        match self.active_source() {
            Some(s) => Some(s.clone()),
            None => {
                self.set_log(StatusKind::Error, "no file selected — press [a] or [f] to queue one first");
                None
            }
        }
    }

    /// `output/<stem>_<suffix>.pdf` for the highlighted source.
    fn stuffixed(&mut self, suffix: &str) -> PathBuf {
        let stem = self
            .active_source()
            .and_then(|s| s.file_stem())
            .and_then(|s| s.to_str())
            .unwrap_or("file");
        self.engine.suffixed_output(stem, suffix, "pdf")
    }

    fn move_cursor(&mut self, delta: isize) {
        match self.focus {
            Panel::Queue => {
                if self.queue.is_empty() {
                    self.q_index = 0;
                    return;
                }
                if delta < 0 {
                    self.q_index = self.q_index.saturating_sub(1);
                } else {
                    self.q_index = self.q_index.saturating_add(1).min(self.queue.len() - 1);
                }
            }
            Panel::Ops => {
                if delta < 0 {
                    self.ops_index = self.ops_index.saturating_sub(1);
                } else {
                    self.ops_index = self.ops_index.saturating_add(1).min(OPS.len() - 1);
                }
            }
        }
    }

    fn switch_focus(&mut self, panel: Panel) {
        if self.focus == panel {
            return;
        }
        self.focus = panel;
        if panel == Panel::Queue && self.queue.is_empty() {
            self.q_index = 0;
        }
    }

    /// Whether the currently selected operation has a context input line.
    fn op_takes_input(&self) -> bool {
        HAS_RANGE_INPUT.contains(&self.ops_index)
            || self.ops_index == ROTATE_INPUT
            || TEXT_INPUT.contains(&self.ops_index)
    }

    /// Whether `c` is a valid context-input character for the current op.
    fn op_accepts(&self, c: char) -> bool {
        if !self.op_takes_input() || self.ctx_input.len() >= 24 {
            return false;
        }
        match self.ops_index {
            ROTATE_INPUT => {
                c.is_ascii_digit() || c == ',' || c == '-' || (c == ':' && !self.ctx_input.contains(':'))
            }
            6 | 8 => (c.is_ascii() && !c.is_ascii_control()) || c == ' ',
            13 => c.is_ascii_lowercase(), // convert target: docx/xlsx/html/txt
            _ => c.is_ascii_digit() || c == ',' || c == '-',
        }
    }

    pub fn handle_key(&mut self, key: KeyEvent) {
        // A running job owns the keyboard except for the quit path.
        if self.job.is_some() {
            let quit = match key.code {
                KeyCode::Esc => true,
                KeyCode::Char('q') if key.modifiers == KeyModifiers::NONE => true,
                KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => true,
                _ => false,
            };
            if quit {
                self.request_quit();
            }
            return;
        }

        // The add-file prompt consumes the keyboard until [enter]/[esc].
        if self.mode == Mode::AddFile {
            match key.code {
                KeyCode::Esc => self.start_cancel_add_file(),
                KeyCode::Enter => self.commit_add_file(),
                KeyCode::Backspace => {
                    self.file_input.pop();
                }
                KeyCode::Char(c)
                    if c.is_ascii()
                        && !c.is_ascii_control()
                        && self.file_input.len() < 160 =>
                {
                    self.file_input.push(c);
                }
                _ => {}
            }
            return;
        }

        // The quit confirmation eats everything except its answers.
        if self.mode == Mode::ConfirmQuit {
            match key.code {
                KeyCode::Char('y') if key.modifiers == KeyModifiers::NONE => self.answer_quit(true),
                KeyCode::Char('n') if key.modifiers == KeyModifiers::NONE => self.answer_quit(false),
                KeyCode::Esc => self.answer_quit(false),
                _ => {}
            }
            return;
        }

        let plain = key.modifiers == KeyModifiers::NONE;
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Char('q') if plain => self.request_quit(),
            KeyCode::Esc => self.request_quit(),
            KeyCode::Char('c') if ctrl => self.request_quit(),
            KeyCode::Char('a') if plain => self.add_sample(),
            KeyCode::Char('f') if plain => self.start_add_file(),
            KeyCode::Char('d') if plain && self.focus == Panel::Queue => self.remove_selected(),
            KeyCode::Up => self.move_cursor(-1),
            KeyCode::Down => self.move_cursor(1),
            KeyCode::Left | KeyCode::BackTab => self.switch_focus(Panel::Queue),
            KeyCode::Right | KeyCode::Tab => self.switch_focus(Panel::Ops),
            KeyCode::Enter if self.focus == Panel::Ops => self.run_selected_op(),
            KeyCode::Backspace if self.focus == Panel::Ops && self.op_takes_input() => {
                self.ctx_input.pop();
            }
            KeyCode::Char(c) if self.focus == Panel::Ops && self.op_accepts(c) => {
                self.ctx_input.push(c);
            }
            _ => {}
        }
    }

    /// [esc] inside the add-file prompt cancels it (not the app).
    fn start_cancel_add_file(&mut self) {
        self.mode = Mode::Normal;
        self.file_input.clear();
        self.set_log(StatusKind::Info, "add-file cancelled");
    }

    pub fn should_quit(&self) -> bool {
        self.should_quit
    }
}

/// Run the interactive dashboard. Owns the terminal for its whole lifetime
/// and guarantees the visible terminal is restored on both clean exit and
/// panic.
pub fn run(mut app: App) -> AppResult<()> {
    crossterm::terminal::enable_raw_mode().map_err(|e| AppError::Io("enable raw mode".into(), e))?;
    let mut out = stdout();
    execute!(out, EnterAlternateScreen, Hide)
        .map_err(|e| AppError::Io("enter alternate screen".into(), e))?;
    let mut terminal = Terminal::new(CrosstermBackend::new(out))?;
    terminal.clear()?;
    install_panic_hook();

    loop {
        terminal.draw(|f| ui::render(f, &mut app))?;
        // Absorb finished worker jobs into the status log.
        app.pump();
        if app.should_quit() {
            break;
        }
        // While a job is in flight the banner animates, so poll faster.
        let timeout = if app.job_info().is_some() {
            Duration::from_millis(80)
        } else {
            Duration::from_millis(250)
        };
        if crossterm::event::poll(timeout)? {
            if let Event::Key(key) = crossterm::event::read()? {
                // Windows reports every physical keypress as a Press *and*
                // a Release; acting on both double-fired every operation.
                if matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) {
                    app.handle_key(key);
                }
            }
        }
    }

    // Reveal the cursor: crossterm's `Show` command (below) handles it; the
    // alternate screen is left via the same sequence on a fresh stdout.
    crossterm::execute!(stdout(), LeaveAlternateScreen, Show)
        .map_err(|e| AppError::Io("leave alternate screen".into(), e))?;
    crossterm::terminal::disable_raw_mode().map_err(|e| AppError::Io("disable raw mode".into(), e))?;
    Ok(())
}

/// If the event loop ever unwinds, drop the alternate screen and raw mode
/// before the original hook runs, so the user's shell is left intact.
fn install_panic_hook() {
    let original_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = crossterm::terminal::disable_raw_mode();
        let _ = crossterm::execute!(stdout(), LeaveAlternateScreen, Show);
        original_hook(info);
    }));
}
