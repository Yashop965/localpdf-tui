//! Central orchestrator for LocalPDF-TUI.
//!
//! Two execution modes share one codebase:
//!
//! * **Interactive** (default): launches the polished TUI dashboard.
//! * **Headless agent** (`--json`): bypasses the TUI entirely, runs one
//!   operation against the sandboxed engine, and prints exactly one
//!   deterministic JSON document to stdout. The exit code carries status.

use localpdf_tui::{engine, error, office, tui};

use clap::Parser;
use std::path::{Path, PathBuf};
use std::process;

use engine::Engine;
use error::AppError;

#[derive(Parser)]
#[command(
    name = "localpdf-tui",
    version,
    about = "LocalPDF-TUI — a private, terminal-native PDF toolkit (local ILovePDF)"
)]
struct Cli {
    /// Headless agent mode: emit one deterministic JSON document on stdout.
    #[arg(long)]
    json: bool,

    /// Files to merge in order (agent mode).
    #[arg(long, num_args = 1..)]
    merge: Vec<PathBuf>,

    /// Source document for split (agent mode).
    #[arg(long)]
    split: Option<PathBuf>,

    /// Source document for rotate (agent mode; needs --pages and --degrees).
    #[arg(long)]
    rotate: Option<PathBuf>,

    /// Rotation angle: 90, 180, or 270 (agent mode, with --rotate).
    #[arg(long)]
    degrees: Option<u32>,

    /// Source document for reorder (agent mode; needs --order).
    #[arg(long)]
    reorder: Option<PathBuf>,

    /// New page order: every page number exactly once, e.g. `3,1,2` (with --reorder).
    #[arg(long)]
    order: Option<String>,

    /// Source document for delete-pages (agent mode; needs --pages).
    #[arg(long)]
    delete_pages: Option<PathBuf>,

    /// Source document for compress (agent mode).
    #[arg(long)]
    compress: Option<PathBuf>,

    /// Source document for info (agent mode; read-only report).
    #[arg(long)]
    info: Option<PathBuf>,

    /// Source document for watermark (agent mode; requires --text).
    #[arg(long)]
    watermark: Option<PathBuf>,

    /// Text stamped diagonally across every page (with --watermark).
    #[arg(long)]
    text: Option<String>,

    /// Source document for page-number stamping (agent mode).
    #[arg(long)]
    pagenum: Option<PathBuf>,

    /// Source document for metadata edits (agent mode; needs one or more --meta Key=Value).
    #[arg(long)]
    set_metadata: Option<PathBuf>,

    /// Metadata Key=Value pair, e.g. `Title=Q3 Report` (repeatable, with --set-metadata).
    #[arg(long = "meta")]
    meta: Vec<String>,

    /// Source document for text extraction (agent mode; optionally with --pages / --output).
    #[arg(long)]
    extract_text: Option<PathBuf>,

    /// Source document for image extraction (agent mode; images land in --out-dir).
    #[arg(long)]
    extract_images: Option<PathBuf>,

    /// Destination directory for --extract-images (default: `<source-stem>-images`).
    #[arg(long)]
    out_dir: Option<PathBuf>,

    /// Raster images to assemble into a new PDF, one page per image (agent mode).
    #[arg(long, num_args = 1..)]
    from_images: Vec<PathBuf>,

    /// Compression level 0-9 for --compress (default 9).
    #[arg(long)]
    level: Option<u32>,

    /// Source document to encrypt with AES-128 (agent mode; needs --password).
    #[arg(long)]
    encrypt: Option<PathBuf>,

    /// Source document to decrypt (agent mode; needs --password).
    #[arg(long)]
    decrypt: Option<PathBuf>,

    /// User password for --encrypt, or the password for --decrypt.
    #[arg(long)]
    password: Option<String>,

    /// Owner password for --encrypt (default: same as --password).
    #[arg(long)]
    owner_password: Option<String>,

    /// Source document for xref repair / clean re-save (agent mode).
    #[arg(long)]
    repair: Option<PathBuf>,

    /// Source document for metadata scrub (agent mode; strips /Info + XMP).
    #[arg(long)]
    scrub: Option<PathBuf>,

    /// Source document for reading the bookmark tree (agent mode; read-only).
    #[arg(long)]
    toc: Option<PathBuf>,

    /// Export the text layer to .docx (agent mode; minimal OOXML package).
    #[arg(long)]
    to_docx: Option<PathBuf>,

    /// Export the text layer to .xlsx (agent mode; one sheet per page).
    #[arg(long)]
    to_xlsx: Option<PathBuf>,

    /// Export one .html per page (agent mode).
    #[arg(long)]
    to_html: Option<PathBuf>,

    /// Export the text layer to plain .txt (agent mode).
    #[arg(long)]
    to_txt: Option<PathBuf>,

    /// Export xlsx cell values to .csv (agent mode; needs an .xlsx source).
    #[arg(long)]
    to_csv: Option<PathBuf>,

    /// Export office content to .pdf (agent mode; text reflow via lopdf).
    #[arg(long)]
    to_pdf: Option<PathBuf>,

    /// Source .xlsx for sheet surgery (agent mode; pairs with --keep / --drop / --order).
    #[arg(long)]
    sheets: Option<PathBuf>,

    /// 1-based sheet indexes to keep with --sheets (e.g. `1,3`).
    #[arg(long)]
    keep: Option<String>,

    /// 1-based sheet indexes to drop with --sheets (e.g. `2,4`).
    #[arg(long)]
    drop: Option<String>,

    /// Directory of PDFs to run --op over, in sorted name order (agent mode).
    #[arg(long)]
    batch: Option<PathBuf>,

    /// Operation for --batch: compress | repair | scrub | pagenum.
    #[arg(long)]
    op: Option<String>,

    /// 1-based page ranges, e.g. `1-3,5` (agent mode, with --split / --rotate / --delete-pages / --extract-text).
    #[arg(long)]
    pages: Option<String>,

    /// Output path (agent mode; per-operation defaults live in the workspace).
    #[arg(long)]
    output: Option<PathBuf>,

    /// Sandbox root: all file access is pinned under this directory (default: CWD).
    #[arg(long)]
    workspace: Option<PathBuf>,
}

fn main() {
    let cli = Cli::parse();

    let workspace = match cli.workspace.clone() {
        Some(w) => w,
        None if cli.json => std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
        None => tui_workspace_root(),
    };
    if !cli.json {
        let _ = std::fs::create_dir_all(&workspace);
    }
    let engine = match Engine::new(&workspace) {
        Ok(e) => e,
        Err(e) => {
            eprintln!("error: {e}");
            process::exit(2);
        }
    };

    if cli.json {
        process::exit(run_agent(&cli, &engine));
    }

    match tui::run(tui::App::new(engine)) {
        Ok(()) => {}
        Err(e) => {
            eprintln!("error: {e}");
            process::exit(1);
        }
    }
}

/// TUI default root: CWD when the user starts from a real project folder;
/// `Downloads/localpdf` (created on the fly) when CWD is a drive root or
/// the home folder, so nobody ever boots into their bare profile.
fn tui_workspace_root() -> PathBuf {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let home = std::env::var_os("USERPROFILE")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(PathBuf::from));
    let at_root_or_home = cwd.components().count() <= 1
        || home.as_ref().is_some_and(|h| cwd == *h);
    if at_root_or_home {
        let base = home.unwrap_or(cwd);
        let w = base.join("Downloads").join("localpdf");
        let _ = std::fs::create_dir_all(&w);
        return w;
    }
    cwd
}

/// Agent-mode result shapes: write operations report a file, `info` reports
/// document facts, extraction reports inline content. All serialize to a
/// single stable JSON document.
enum AgentOutcome {
    Op(engine::OperationReport),
    Info(engine::InfoReport),
    ExtractText(engine::ExtractTextReport),
    ExtractImages(engine::ExtractImagesReport),
    Encrypt(engine::EncryptionReport),
    Repair(engine::RepairReport),
    Batch(engine::BatchReport),
    Scrub(engine::ScrubReport),
    Toc(engine::TocReport),
    Convert(engine::ConvertReport),
    OfficeInfo(office::OfficeInfoReport),
    OfficeOp(office::OfficeOpReport),
}

/// The output extension that matches the source's family (`docx`/`xlsx` for
/// office packages, else the caller's default).
fn source_ext(engine: &Engine, source: &Path, fallback: &'static str) -> &'static str {
    match engine.detect_kind(source) {
        Ok(office::Format::Docx) => "docx",
        Ok(office::Format::Xlsx) => "xlsx",
        _ => fallback,
    }
}

/// For ops that only make sense on a page layer: when the source is an
/// office package, print the JSON error and hand back `Some(exit_code)`.
fn pdf_only_guard(engine: &Engine, op: &str, source: &Path) -> Option<i32> {
    if let Ok(kind) = engine.detect_kind(source)
        && matches!(kind, office::Format::Docx | office::Format::Xlsx)
    {
        let k = kind.as_str();
        return Some(agent_error(
            op,
            &format!("'{k}' files have no page layer — use compress, info, scrub, metadata, extract-text, extract-images, toc, convert, or sheets"),
        ));
    }
    None
}

/// Agent mode: one operation, one JSON document on stdout, status as exit code.
fn run_agent(cli: &Cli, engine: &Engine) -> i32 {
    let outcome: (&str, Result<AgentOutcome, AppError>) = if !cli.merge.is_empty() {
        let kinds: Vec<Result<office::Format, AppError>> =
            cli.merge.iter().map(|p| engine.detect_kind(p)).collect();
        let all_docx = !kinds.is_empty()
            && kinds
                .iter()
                .all(|k| matches!(k, Ok(office::Format::Docx)));
        let all_xlsx = !kinds.is_empty()
            && kinds
                .iter()
                .all(|k| matches!(k, Ok(office::Format::Xlsx)));
        let has_pdf = kinds.iter().any(|k| matches!(k, Ok(office::Format::Pdf)));
        let has_office = kinds
            .iter()
            .any(|k| matches!(k, Ok(office::Format::Docx) | Ok(office::Format::Xlsx)));
        if all_docx && !has_pdf {
            let output = if cli.output.is_some() {
                Ok(cli.output.clone().unwrap())
            } else {
                engine
                    .prepare_workdirs()
                    .and_then(|_| engine.archive_originals(&cli.merge))
                    .map(|_| engine.output_dir().join("merged.docx"))
            };
            (
                "merge",
                output
                    .and_then(|out| engine.docx_merge(&cli.merge, &out))
                    .map(AgentOutcome::OfficeOp),
            )
        } else if all_xlsx && !has_pdf {
            (
                "merge",
                Err(AppError::Operation(
                    "xlsx merge is not supported — use --sheets keep/drop/order instead".into(),
                )),
            )
        } else if has_pdf && has_office {
            (
                "merge",
                Err(AppError::Operation(
                    "cannot merge PDF and office files in one call".into(),
                )),
            )
        } else {
            let output = if cli.output.is_some() {
                Ok(cli.output.clone().unwrap())
            } else {
                engine
                    .prepare_workdirs()
                    .and_then(|_| engine.archive_originals(&cli.merge))
                    .map(|_| engine.output_dir().join("merged.pdf"))
            };
            (
                "merge",
                output
                    .and_then(|out| engine.merge(&cli.merge, &out))
                    .map(AgentOutcome::Op),
            )
        }
    } else if let Some(source) = &cli.rotate {
        if let Some(code) = pdf_only_guard(engine, "rotate", source) {
            return code;
        }
        let output = managed_default(cli, engine, source, "rotated", "pdf");
        match (&cli.pages, cli.degrees) {
            (Some(spec), Some(degrees)) => (
                "rotate",
                output
                    .and_then(|out| engine.rotate(source, spec, degrees, &out))
                    .map(AgentOutcome::Op),
            ),
            _ => (
                "rotate",
                Err(AppError::Operation(
                    "--rotate requires --pages <ranges> and --degrees 90|180|270".into(),
                )),
            ),
        }
    } else if let Some(source) = &cli.reorder {
        let output = managed_default(
            cli,
            engine,
            source,
            "reordered",
            source_ext(engine, source, "pdf"),
        );
        match (engine.detect_kind(source), &cli.order) {
            (Ok(office::Format::Xlsx), Some(order)) => (
                "reorder",
                output
                    .and_then(|out| engine.xlsx_sheets_op(source, "order", order, &out))
                    .map(AgentOutcome::OfficeOp),
            ),
            (Ok(office::Format::Docx), _) => (
                "reorder",
                Err(AppError::Operation(
                    "'docx' files have no sheet layer — use --merge for Word documents".into(),
                )),
            ),
            (_, Some(order)) => (
                "reorder",
                output
                    .and_then(|out| engine.reorder(source, order, &out))
                    .map(AgentOutcome::Op),
            ),
            (_, None) => (
                "reorder",
                Err(AppError::Operation(
                    "--reorder requires --order <list, e.g. 3,1,2>".into(),
                )),
            ),
        }
    } else if let Some(source) = &cli.delete_pages {
        if let Some(code) = pdf_only_guard(engine, "delete-pages", source) {
            return code;
        }
        let output = managed_default(cli, engine, source, "trimmed", "pdf");
        match &cli.pages {
            Some(spec) => (
                "delete",
                output
                    .and_then(|out| engine.delete_pages(source, spec, &out))
                    .map(AgentOutcome::Op),
            ),
            None => (
                "delete",
                Err(AppError::Operation("--delete-pages requires --pages <ranges>".into())),
            ),
        }
    } else if let Some(source) = &cli.watermark {
        if let Some(code) = pdf_only_guard(engine, "watermark", source) {
            return code;
        }
        let output = managed_default(cli, engine, source, "watermarked", "pdf");
        match &cli.text {
            Some(t) if !t.trim().is_empty() => (
                "watermark",
                output
                    .and_then(|out| engine.watermark(source, t, &out))
                    .map(AgentOutcome::Op),
            ),
            _ => (
                "watermark",
                Err(AppError::Operation("--watermark requires --text <string>".into())),
            ),
        }
    } else if let Some(source) = &cli.pagenum {
        if let Some(code) = pdf_only_guard(engine, "page-numbers", source) {
            return code;
        }
        let output = managed_default(cli, engine, source, "numbered", "pdf");
        (
            "page-numbers",
            output
                .and_then(|out| engine.page_numbers(source, &out))
                .map(AgentOutcome::Op),
        )
    } else if let Some(source) = &cli.set_metadata {
        let output = managed_default(
            cli,
            engine,
            source,
            "meta",
            source_ext(engine, source, "pdf"),
        );
        if cli.meta.is_empty() {
            (
                "metadata",
                Err(AppError::Operation(
                    "--set-metadata requires at least one --meta Key=Value".into(),
                )),
            )
        } else {
            (
                "metadata",
                metadata_pairs(&cli.meta).and_then(|pairs| {
                    match engine.detect_kind(source) {
                        Ok(office::Format::Docx) | Ok(office::Format::Xlsx) => output
                            .and_then(|out| engine.office_set_metadata(source, &pairs, &out))
                            .map(AgentOutcome::OfficeOp),
                        _ => output
                            .and_then(|out| engine.set_metadata(source, &pairs, &out))
                            .map(AgentOutcome::Op),
                    }
                }),
            )
        }
    } else if let Some(source) = &cli.extract_text {
        let out: Option<&Path> = cli.output.as_ref().map(PathBuf::as_path);
        match engine.detect_kind(source) {
            Ok(office::Format::Docx) | Ok(office::Format::Xlsx) => (
                "extract-text",
                engine.office_extract_text(source, out).map(AgentOutcome::ExtractText),
            ),
            _ => (
                "extract-text",
                engine
                    .extract_text(source, cli.pages.as_deref(), out)
                    .map(AgentOutcome::ExtractText),
            ),
        }
    } else if let Some(source) = &cli.extract_images {
        let out_dir = cli.out_dir.clone().unwrap_or_else(|| {
            PathBuf::from(format!(
                "{}-images",
                source
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("out")
            ))
        });
        match engine.detect_kind(source) {
            Ok(office::Format::Docx) | Ok(office::Format::Xlsx) => (
                "extract-images",
                engine
                    .office_extract_images(source, &out_dir)
                    .map(AgentOutcome::ExtractImages),
            ),
            _ => (
                "extract-images",
                engine.extract_images(source, &out_dir).map(AgentOutcome::ExtractImages),
            ),
        }
    } else if !cli.from_images.is_empty() {
        let refs: Vec<&Path> = cli.from_images.iter().map(PathBuf::as_path).collect();
        let output = if cli.output.is_some() {
            Ok(cli.output.clone().unwrap())
        } else {
            engine
                .prepare_workdirs()
                .and_then(|_| engine.archive_originals(&cli.from_images))
                .map(|_| engine.output_dir().join("from-images.pdf"))
        };
        (
            "from-images",
            output
                .and_then(|out| engine.from_images(&refs, &out))
                .map(AgentOutcome::Op),
        )
    } else if let Some(source) = &cli.compress {
        let output = managed_default(
            cli,
            engine,
            source,
            "compressed",
            source_ext(engine, source, "pdf"),
        );
        let level = cli.level.unwrap_or(9);
        match engine.detect_kind(source) {
            Ok(office::Format::Docx) | Ok(office::Format::Xlsx) => (
                "compress",
                output
                    .and_then(|out| engine.office_compress(source, &out, level))
                    .map(AgentOutcome::OfficeOp),
            ),
            _ => (
                "compress",
                output
                    .and_then(|out| engine.compress(source, &out, level))
                    .map(AgentOutcome::Op),
            ),
        }
    } else if let Some(source) = &cli.encrypt {
        if let Some(code) = pdf_only_guard(engine, "encrypt", source) {
            return code;
        }
        let output = managed_default(cli, engine, source, "encrypted", "pdf");
        let user_pw = match &cli.password {
            Some(p) => p.clone(),
            None => return agent_error("encrypt", "--encrypt requires --password <string>"),
        };
        let owner_pw = cli.owner_password.clone().unwrap_or(user_pw.clone());
        (
            "encrypt",
            output
                .and_then(|out| engine.encrypt(source, &user_pw, &owner_pw, &out))
                .map(AgentOutcome::Encrypt),
        )
    } else if let Some(source) = &cli.decrypt {
        if let Some(code) = pdf_only_guard(engine, "decrypt", source) {
            return code;
        }
        let output = managed_default(cli, engine, source, "decrypted", "pdf");
        let pw = match &cli.password {
            Some(p) => p.clone(),
            None => return agent_error("decrypt", "--decrypt requires --password <string>"),
        };
        (
            "decrypt",
            output
                .and_then(|out| engine.decrypt(source, &pw, &out))
                .map(AgentOutcome::Encrypt),
        )
    } else if let Some(source) = &cli.repair {
        let output = managed_default(
            cli,
            engine,
            source,
            "repaired",
            source_ext(engine, source, "pdf"),
        );
        match engine.detect_kind(source) {
            Ok(office::Format::Docx) | Ok(office::Format::Xlsx) => (
                "repair",
                output
                    .and_then(|out| engine.office_repair(source, &out))
                    .map(AgentOutcome::Repair),
            ),
            _ => (
                "repair",
                output
                    .and_then(|out| engine.repair(source, &out))
                    .map(AgentOutcome::Repair),
            ),
        }
    } else if let Some(source) = &cli.scrub {
        let output = managed_default(
            cli,
            engine,
            source,
            "scrubbed",
            source_ext(engine, source, "pdf"),
        );
        match engine.detect_kind(source) {
            Ok(office::Format::Docx) | Ok(office::Format::Xlsx) => (
                "scrub",
                output
                    .and_then(|out| engine.office_scrub(source, &out))
                    .map(AgentOutcome::Scrub),
            ),
            _ => (
                "scrub",
                output
                    .and_then(|out| engine.scrub(source, &out))
                    .map(AgentOutcome::Scrub),
            ),
        }
    } else if let Some(source) = &cli.toc {
        match engine.detect_kind(source) {
            Ok(office::Format::Docx) | Ok(office::Format::Xlsx) => (
                "toc",
                engine.office_toc(source).map(AgentOutcome::Toc),
            ),
            _ => ("toc", engine.toc(source).map(AgentOutcome::Toc)),
        }
    } else if let Some((source, target)) = convert_target(cli) {
        let explicit = cli.output.clone();
        match engine.detect_kind(source) {
            Ok(office::Format::Docx) | Ok(office::Format::Xlsx) => (
                "convert",
                engine
                    .office_convert(source, target, explicit.as_deref())
                    .map(AgentOutcome::Convert),
            ),
            _ => (
                "convert",
                engine
                    .convert(source, target, explicit.as_deref())
                    .map(AgentOutcome::Convert),
            ),
        }
    } else if let Some(source) = &cli.sheets {
        let op = if cli.keep.is_some() {
            "keep"
        } else if cli.drop.is_some() {
            "drop"
        } else {
            "order"
        };
        let spec = match op {
            "keep" => cli.keep.as_deref(),
            "drop" => cli.drop.as_deref(),
            _ => cli.order.as_deref(),
        }
        .unwrap_or("");
        let output = managed_default(cli, engine, source, "sheets", "xlsx");
        (
            "sheets",
            output
                .and_then(|out| engine.xlsx_sheets_op(source, op, spec, &out))
                .map(AgentOutcome::OfficeOp),
        )
    } else if let Some(dir) = &cli.batch {
        let op_name = match &cli.op {
            Some(o) => o.clone(),
            None => {
                return agent_error(
                    "batch",
                    "--batch requires --op <compress|repair|scrub|pagenum>",
                )
            }
        };
        let out_dir = cli.out_dir.clone().unwrap_or_else(|| {
            PathBuf::from(format!(
                "{}-out",
                dir.file_stem().and_then(|s| s.to_str()).unwrap_or("batch")
            ))
        });
        ("batch", engine.batch(dir, &op_name, &out_dir).map(AgentOutcome::Batch))
    } else if let Some(source) = &cli.info {
        match engine.detect_kind(source) {
            Ok(office::Format::Docx) | Ok(office::Format::Xlsx) => (
                "info",
                engine.office_info(source).map(AgentOutcome::OfficeInfo),
            ),
            _ => ("info", engine.info(source).map(AgentOutcome::Info)),
        }
    } else if let (Some(source), Some(spec)) = (&cli.split, &cli.pages) {
        if let Some(code) = pdf_only_guard(engine, "split", source) {
            return code;
        }
        let output = default_output(cli, "split.pdf");
        ("split", split_with_spec(engine, source, spec, &output).map(AgentOutcome::Op))
    } else if cli.split.is_some() {
        return agent_error("split", "--pages is required with --split");
    } else {
        return agent_error(
            "agent",
            "--json requires one of: --merge <files…> | --split <file> --pages <ranges> | \
             --rotate <file> --pages <ranges> --degrees 90|180|270 | --reorder <file> --order 3,1,2 \
             | --delete-pages <file> --pages <ranges> | --compress <file> [--level 0-9] \
             | --info <file> | --watermark <file> --text <str> | --pagenum <file> \
             | --set-metadata <file> --meta K=V… | --extract-text <file> [--pages r] [--output f] \
             | --extract-images <file> [--out-dir d] | --from-images <img…> [--output f] \
             | --encrypt <file> --password <pw> [--owner-password <pw>] | --decrypt <file> --password <pw> \
             | --repair <file> | --scrub <file> | --toc <file> \
             | --to-docx|--to-xlsx|--to-html|--to-txt|--to-csv <file> \
             | --sheets <file> (--keep 1,3 | --drop 2,4 | --order 3,1,2) \
             | --batch <dir> --op compress|repair|scrub|pagenum [--out-dir d] \
             (docx/xlsx sources auto-route: info/scrub/metadata/extract/compress/repair/toc/convert; \
             all may take --workspace <dir>)",
        );
    };

    let (operation, result) = outcome;
    match result {
        Ok(AgentOutcome::Op(report)) => {
            println!("{}", to_json(&report));
            0
        }
        Ok(AgentOutcome::Info(report)) => print_json(&report),
        Ok(AgentOutcome::ExtractText(report)) => print_json(&report),
        Ok(AgentOutcome::ExtractImages(report)) => print_json(&report),
        Ok(AgentOutcome::Encrypt(report)) => print_json(&report),
        Ok(AgentOutcome::Scrub(report)) => print_json(&report),
        Ok(AgentOutcome::Toc(report)) => print_json(&report),
        Ok(AgentOutcome::Convert(report)) => print_json(&report),
        Ok(AgentOutcome::Repair(report)) => print_json(&report),
        Ok(AgentOutcome::Batch(report)) => print_json(&report),
        Ok(AgentOutcome::OfficeInfo(report)) => print_json(&report),
        Ok(AgentOutcome::OfficeOp(report)) => print_json(&report),
        Err(e) => agent_error(operation, &e.to_string()),
    }
}

/// Serialize any report shape to one line of JSON and exit 0.
fn print_json<T: serde::Serialize>(report: &T) -> i32 {
    match serde_json::to_string(report) {
        Ok(doc) => {
            println!("{doc}");
            0
        }
        Err(_) => agent_error("unknown", "json serialization failed"),
    }
}

/// Parse repeatable `--meta Key=Value` arguments into typed pairs.
fn metadata_pairs(raw: &[String]) -> Result<Vec<(String, String)>, AppError> {
    let mut out = Vec::new();
    for item in raw {
        let (key, value) = item
            .split_once('=')
            .ok_or_else(|| AppError::Operation(format!("--meta pair '{item}' must be Key=Value")))?;
        let key = key.trim();
        if key.is_empty() {
            return Err(AppError::Operation(format!("--meta key in '{item}' is empty")));
        }
        out.push((key.to_string(), value.trim().to_string()));
    }
    Ok(out)
}

fn default_output(cli: &Cli, fallback: &str) -> std::path::PathBuf {
    cli.output
        .clone()
        .unwrap_or_else(|| std::path::PathBuf::from(fallback))
}

/// Managed destination for write ops: an explicit `--output` (sandbox-checked
/// via `resolve_destination`), else `output/<stem>_<suffix>.<ext>` with the
/// source archived into `originals/` first so a mistake is always recoverable.
fn managed_default(
    cli: &Cli,
    engine: &Engine,
    source: &Path,
    suffix: &str,
    ext: &str,
) -> Result<PathBuf, AppError> {
    if let Some(out) = &cli.output {
        return engine.resolve_destination(out);
    }
    let stem = source
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("file")
        .to_string();
    engine.prepare_workdirs()?;
    let refs = vec![source.to_path_buf()];
    engine.archive_originals(&refs)?;
    Ok(engine.suffixed_output(&stem, suffix, ext))
}

/// Which `--to-*` conversion flag was passed, and its target name
/// (`docx` wins when several are given — each flag implies its own op).
fn convert_target(cli: &Cli) -> Option<(&Path, &'static str)> {
    match (
        cli.to_docx.as_deref(),
        cli.to_xlsx.as_deref(),
        cli.to_html.as_deref(),
        cli.to_txt.as_deref(),
        cli.to_csv.as_deref(),
        cli.to_pdf.as_deref(),
    ) {
        (Some(s), _, _, _, _, _) => Some((s, "docx")),
        (None, Some(s), _, _, _, _) => Some((s, "xlsx")),
        (None, None, Some(s), _, _, _) => Some((s, "html")),
        (None, None, None, Some(s), _, _) => Some((s, "txt")),
        (None, None, None, None, Some(s), _) => Some((s, "csv")),
        (None, None, None, None, None, Some(s)) => Some((s, "pdf")),
        _ => None,
    }
}

fn split_with_spec(
    engine: &Engine,
    source: &Path,
    spec: &str,
    output: &Path,
) -> Result<engine::OperationReport, AppError> {
    // The engine takes the raw spec so `even` / `odd` work in agent mode too.
    engine.split(source, spec, output)
}

/// Stable field order: status first, then operation-specific fields.
fn to_json(report: &engine::OperationReport) -> String {
    serde_json::to_string(report).unwrap_or_else(|_| {
        r#"{"status":"error","operation":"unknown","error":"json serialization failed"}"#.to_string()
    })
}

/// The only failure shape in agent mode.
fn agent_error(operation: &str, message: &str) -> i32 {
    let doc = serde_json::json!({
        "status": "error",
        "operation": operation,
        "error": message,
    });
    println!("{}", doc.to_string());
    1
}
