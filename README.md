# LocalPDF-TUI

A **private, offline, terminal-native PDF toolkit** — a local ILovePDF.
Zero network, zero cloud: every operation happens on your machine, in one
fast Rust binary, with two frontends over the same engine:

- a polished **TUI dashboard** for humans,
- a deterministic **JSON CLI** for AI agents.

## Features (v0.6)

Office files (`.docx` / `.xlsx`) are first-class in the engine: the same code
auto-detects the format from the file's zip structure and routes each op to the
right code path. Office ops are exposed through the **agent/JSON CLI** (the
TUI dashboard drives the PDF path). Page-layer ops (`rotate`, `split`,
`reorder`, `delete-pages`, `watermark`, `pagenum`) are PDF-only and return a
clear JSON error on office input.

| Operation | TUI | Agent mode |
|---|---|---|
| Merge PDFs | ✓ | `--json --merge a.pdf b.pdf` |
| Merge DOCX (concatenated) | agent | `--json --merge a.docx b.docx` |
| Split page ranges (`even` / `odd` keywords too) | ✓ | `--json --split in.pdf --pages 1-3,5` |
| Compress (PDF orphan drop + Flate; office re-zip) | ✓ | `--json --compress in.pdf\|in.docx\|in.xlsx [--level 0-9]` |
| Rotate pages | ✓ | `--json --rotate in.pdf --pages 1,3-5 --degrees 90` |
| Reorder pages | ✓ | `--json --reorder in.pdf --order 3,1,2` |
| Delete pages | ✓ | `--json --delete-pages in.pdf --pages 2,4-5` |
| Document info | ✓ | `--json --info in.pdf\|in.docx\|in.xlsx` |
| Text watermark (all pages) | ✓ | `--json --watermark in.pdf --text DRAFT` |
| Page numbers | ✓ | `--json --pagenum in.pdf` |
| Edit metadata | ✓ | `--json --set-metadata in.pdf\|in.docx --meta "Title=Q3"` |
| Extract text | ✓ | `--json --extract-text in.pdf\|in.docx\|in.xlsx` |
| Extract images | ✓ | `--json --extract-images in.pdf\|in.docx\|in.xlsx` |
| Scrub metadata (PDF /Info + XMP; office core props) | ✓ | `--json --scrub in.pdf\|in.docx\|in.xlsx` |
| Export bookmarks (TOC) / office outline | ✓ | `--json --toc in.pdf\|in.docx\|in.xlsx` |
| Convert text → docx/xlsx/html/txt | ✓ | `--json --to-docx in.pdf` (or `--to-xlsx` / `--to-html` / `--to-txt`) |
| Convert office → csv / txt / html / pdf | agent | `--json --to-csv in.xlsx` (or `--to-txt` / `--to-html` / `--to-pdf`) |
| Rearrange / keep / drop xlsx sheets | agent | `--json --sheets in.xlsx --order 3,1,2` (or `--keep` / `--drop`) |
| Assemble images → PDF | agent | `--json --from-images a.png b.jpg` |
| Encrypt (AES-128) | agent | `--json --encrypt in.pdf --password pw [--owner-password pw]` |
| Decrypt | agent | `--json --decrypt in.pdf --password pw` |
| Repair (PDF xref recovery; office re-zip) | agent | `--json --repair damaged.pdf\|in.docx` |
| Batch one op over a directory | agent | `--json --batch dir --op compress\|repair\|scrub\|pagenum [--out-dir d]` |
| Generate sample PDF/DOCX/XLSX | `[a]` key | `engine::generate_sample{,_docx,_xlsx}` (tests/demo) |

*TUI column: `✓` = the TUI dashboard runs that op (PDF files). Mixed rows
show the office variants too — those route through the JSON CLI.*

Every write op first archives the source into `originals/` (deduplicated) and
lands its result in `output/` — mistakes are always recoverable. `[f]`
add-file accepts paths from the workspace **or** the trusted read roots
(Downloads / Desktop / Documents); writes still stay pinned to the workspace.

See [`PRD.md`](./PRD.md) for the full feature roadmap (compress, rotate,
reorder, delete, extract text/images, watermark, encryption, batch mode…).

## Quickstart

```bash
cargo run --release
```

TUI keys:

```
[a]      queue a freshly generated sample PDF
[f]      add real PDFs from disk (type paths, `;`-separated; Downloads /
         Desktop / Documents are trusted read roots)
[←][→]   focus between File Queue / Operations
[↑][↓]   move cursor
[enter]  run the selected operation (runs in the background — a live
         spinner banner tracks it, keyboard stays locked to quit keys)
[q]/esc  quit (asked to confirm when the queue has work in it)
```

While an operation runs, results appear in the status log as they finish.
Every write op archives its source to `originals/` and writes results to
`output/`.

Agent mode (exactly one JSON document on stdout, status in the exit code):

```bash
# merge three files
localpdf-tui --json --merge a.pdf b.pdf c.pdf --output merged.pdf
# → {"status":"success","operation":"merge","output_file":"...\\merged.pdf","pages":9}

# split pages 1-3 and 5 (or use the keywords: --pages even / --pages odd)
localpdf-tui --json --split big.pdf --pages 1-3,5 --output part.pdf
# → {"status":"success","operation":"split","output_file":"...\\part.pdf","pages":4}

# strip /Info + XMP metadata so a shared copy leaks nothing
localpdf-tui --json --scrub big.pdf --output shared.pdf
# → {"status":"success","operation":"scrub","output_file":"...\\shared.pdf","pages":42,"removed":["Info"]}

# flatten the bookmark tree to JSON
localpdf-tui --json --toc big.pdf
# → {"status":"success","operation":"toc","pages":42,"entries":[{"title":"Intro","page":1},…]}

# export the text layer offline: docx / xlsx / html / txt
localpdf-tui --json --to-txt big.pdf
# → {"status":"success","operation":"convert","target":"txt","output_file":"...\\big.txt","characters":41230}

# rotate page 2 by 90°
localpdf-tui --json --rotate big.pdf --pages 2 --degrees 90
# → {"status":"success","operation":"rotate","output_file":"...\\rotated.pdf","pages":1}

# document facts, no file written
localpdf-tui --json --info big.pdf
# → {"status":"success","operation":"info","source_file":"...","pages":42,"file_size_bytes":183221,"object_count":310,"encrypted":false,"title":"Q3 Report","creator":"…"}

# pull the text out of pages 1-3 (no file written: text comes back in the JSON)
localpdf-tui --json --extract-text big.pdf --pages 1-3
# → {"status":"success","operation":"extract-text","source_file":"...","pages":3,"characters":1204,"text":"…"}

# stamp every page with a diagonal DRAFT
localpdf-tui --json --watermark big.pdf --text DRAFT --output big-draft.pdf
# → {"status":"success","operation":"watermark","output_file":"...\\big-draft.pdf","pages":42}

# lock a file behind a user + owner password (AES-128)
localpdf-tui --json --encrypt big.pdf --password s3cret --owner-password ow --output locked.pdf
# → {"status":"success","operation":"encrypt","pages":42,"encrypted":true,"algorithm":"AES-128"}

# remove the lock again (wrong passwords are refused with status "error")
localpdf-tui --json --decrypt locked.pdf --password s3cret --output open.pdf

# rescue a truncated/corrupt file: lenient load, xref recovery, clean re-save
localpdf-tui --json --repair damaged.pdf
# → {"status":"success","operation":"repair","pages":42,"recovered":true,"recovery_kind":"reconstructed"}

# run one op over a whole directory (sorted order, per-file results)
localpdf-tui --json --batch D:\pdfs --op compress --out-dir D:\pdfs-slim
# → {"status":"success","operation":"batch","processed":12,"results":[{"file":"a.pdf","status":"success",…},…]}

# on failure the only shape is:
# → {"status":"error","operation":"split","error":"page 4 is beyond the end of a 3-page document"}
```

All file access is pinned to a sandbox:

```bash
localpdf-tui --json --workspace C:\pdfs --merge in.pdf --output out.pdf
# .. and symlinks that escape the workspace → PathEscape JSON error, exit 1
```

Exit codes: `0` success · `1` operation error · `2` bootstrap error.

## Architecture

```
src/
├── main.rs    CLI + mode routing (TUI vs agent)
├── engine.rs  sandboxed I/O + lopdf object-closure merge/split
├── error.rs   AppError/AppResult — the only error type
├── tui.rs     terminal lifecycle, panic-safe restore, event loop
└── ui.rs      pure render fn: App state → widgets (no allocation in draw)
```

**Engine design note:** merge/split are object-closure copies between
`lopdf::Document`s. Only objects reachable from the kept pages are copied
with renumbered references; dangling references in damaged inputs become
`Null` placeholders so outputs are always self-consistent. Split skips
`/Parent` traversal on purpose — following it would pull every sibling page
into the output.

**Security model:** every path is treated as untrusted. `resolve()`
canonicalizes inputs; `resolve_destination()` canonicalizes the parent dir of
anything we create. Both then enforce containment under the workspace root —
`../` traversal and symlink escapes die as `PathEscape`.

## Development

```bash
cargo build
cargo test   # engine unit tests + headless TUI key-event tests
```

Rust 1.85+ (lopdf uses edition 2024 features).
