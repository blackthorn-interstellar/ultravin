//! vpic-import — deterministically extract the vPIC schema, stored procedures,
//! and a manifest from a NHTSA `.plain` dump so upstream changes stay diffable.
//!
//! It splits the dump into one file per object (tables/views/types/functions),
//! groups sequences/constraints, strips volatile `pg_dump` TOC/OID comments (so
//! month-to-month diffs show only real changes), counts `COPY` rows without
//! materializing the data, and writes a `manifest.json` pinning the dump sha256
//! plus per-table row counts. Output is a pure function of the input bytes.

use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};

use clap::Parser;
use serde::Serialize;
use sha2::{Digest, Sha256};

mod artifact;
mod stalecache;
use artifact::ArtifactBuilder;

#[derive(Parser)]
#[command(
    name = "vpic-import",
    about = "Deterministically extract vPIC schema, stored procedures, and manifest from a NHTSA .plain dump"
)]
struct Cli {
    /// Path to the dump: a `vPICList_lite_YYYY_MM.plain.zip` or an unpacked `.sql`.
    #[arg(long)]
    dump: PathBuf,
    /// Month label (YYYY_MM) recorded in the manifest and the source URL.
    #[arg(long)]
    month: String,
    /// Output directory for the committed text (schema/, procs/, manifest.json).
    #[arg(long, default_value = "vpic")]
    out: PathBuf,
    /// Path for the embedded rkyv artifact (a gitignored build product).
    #[arg(long, default_value = "crates/ultravin/data/vpic.rkyv")]
    emit_artifact: PathBuf,
    /// Opt-in: diff the dump's `wmiyearvalidchars` cache against the recompute
    /// from its own pattern rows and write the JSON report here (see
    /// [`stalecache`]). Off by default — it holds the cache's 8.8M rows in memory
    /// and recomputes every (wmi, year) cell (~10 s on the 2026_08 dump).
    #[arg(long)]
    stale_cache_report: Option<PathBuf>,
}

#[derive(Serialize)]
struct Manifest {
    month: String,
    source_url: String,
    dump_file: String,
    dump_sha256: String,
    /// Size of the source zip. Lets a refresh probe spot a re-issued dump from
    /// a HEAD request's Content-Length, with no download and no stored state.
    dump_bytes: u64,
    builder_version: String,
    table_count: usize,
    function_count: usize,
    total_rows: u64,
    tables: BTreeMap<String, u64>,
    functions: Vec<String>,
    artifact_blake3: String,
    artifact_bytes: usize,
}

/// Parse a `pg_dump` TOC header: `-- [Data for ]Name: <n>; Type: <t>; Schema:..`.
fn parse_header(line: &str) -> Option<(String, String)> {
    let rest = line.strip_prefix("-- ")?;
    let rest = rest.strip_prefix("Data for ").unwrap_or(rest);
    let rest = rest.strip_prefix("Name: ")?;
    let (name, after) = rest.split_once("; Type: ")?;
    let (typ, _) = after.split_once(';')?;
    Some((name.trim().to_string(), typ.trim().to_string()))
}

/// Volatile or structural comment lines we drop for clean diffs.
fn is_noise(line: &str) -> bool {
    line == "--"
        || line.starts_with("-- TOC entry")
        || line.starts_with("-- Dependencies")
        || line.starts_with("-- Dumped ")
        || line.starts_with("-- Started on")
        || line.starts_with("-- Completed on")
        || line.starts_with("\\restrict ")
        || line.starts_with("\\unrestrict ")
}

/// Object name -> filesystem-safe basename (strip function args, quotes, case).
fn obj_basename(name: &str) -> String {
    let base = name.split('(').next().unwrap_or(name);
    base.trim()
        .trim_matches('"')
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect::<String>()
        .to_ascii_lowercase()
}

/// Which table of the opt-in staleness scan the current COPY block belongs to.
#[derive(Clone, Copy)]
enum Feeding {
    Cache,
    Exceptions,
}

/// Table name from a `COPY vpic.<table> (...) FROM stdin;` line.
fn copy_table(line: &str) -> Option<String> {
    let rest = line.strip_prefix("COPY ")?;
    let tok = rest.split([' ', '(']).next()?;
    Some(tok.trim().trim_start_matches("vpic.").to_string())
}

fn sha256_file(path: &Path) -> Result<String, Box<dyn Error>> {
    let mut f = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 1 << 16];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

/// Trim leading/trailing blank lines and return `None` if nothing remains.
fn trim_block(lines: &[String]) -> Option<String> {
    let start = lines.iter().position(|l| !l.trim().is_empty())?;
    let end = lines.iter().rposition(|l| !l.trim().is_empty())?;
    Some(lines[start..=end].join("\n"))
}

fn write_file(path: &Path, body: &str) -> Result<(), Box<dyn Error>> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut f = File::create(path)?;
    f.write_all(body.as_bytes())?;
    f.write_all(b"\n")?;
    Ok(())
}

struct Importer {
    out: PathBuf,
    tables: BTreeMap<String, u64>,
    functions: BTreeSet<String>,
    sequences: Vec<String>,
    constraints: Vec<String>,
    misc: Vec<String>,
}

impl Importer {
    /// Route a finished object's body to the right committed file/bucket.
    fn finalize(&mut self, typ: &str, base: &str, body: &[String]) -> Result<(), Box<dyn Error>> {
        let Some(text) = trim_block(body) else {
            return Ok(());
        };
        let upper = typ.to_ascii_uppercase();
        if upper.starts_with("FUNCTION") || upper.starts_with("PROCEDURE") {
            self.functions.insert(base.to_string());
            write_file(&self.out.join("procs").join(format!("{base}.sql")), &text)?;
        } else if upper == "TABLE" {
            write_file(
                &self.out.join("schema/tables").join(format!("{base}.sql")),
                &text,
            )?;
        } else if upper == "VIEW" {
            write_file(
                &self.out.join("schema/views").join(format!("{base}.sql")),
                &text,
            )?;
        } else if upper == "TYPE" {
            write_file(
                &self.out.join("schema/types").join(format!("{base}.sql")),
                &text,
            )?;
        } else if upper == "TABLE DATA" {
            // data handled by the COPY counter; nothing to write
        } else if upper.contains("SEQUENCE") || upper == "DEFAULT" {
            self.sequences.push(text);
        } else if upper.contains("CONSTRAINT") || upper == "INDEX" || upper == "TRIGGER" {
            self.constraints.push(text);
        } else {
            self.misc.push(text);
        }
        Ok(())
    }
}

/// Hard ceiling on decompressed SQL bytes read from a zip dump (~320 MB in
/// practice; 4 GiB leaves generous headroom while stopping deflate bombs).
const MAX_SQL_BYTES: u64 = 4 * 1024 * 1024 * 1024;

/// Artifact builder format version hashed into `artifact_blake3`. Keep decoupled
/// from `CARGO_PKG_VERSION` so stamped releases and untagged builds of the same
/// dump always produce byte-identical artifacts.
const BUILDER_VERSION: u32 = 0;

struct CappedRead<R> {
    inner: R,
    remaining: u64,
}

impl<R: Read> Read for CappedRead<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        let n_u64 = n as u64;
        if n_u64 > self.remaining {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("decompressed SQL exceeds {MAX_SQL_BYTES}-byte safety limit"),
            ));
        }
        self.remaining -= n_u64;
        Ok(n)
    }
}

fn select_zip_entry(archive: &mut zip::ZipArchive<File>) -> Result<usize, Box<dyn Error>> {
    let mut first_file = None;
    for i in 0..archive.len() {
        let entry = archive.by_index(i)?;
        if entry.is_dir() {
            continue;
        }
        let name = entry.name()?;
        if name.starts_with("__MACOSX/") {
            continue;
        }
        if name.to_ascii_lowercase().ends_with(".sql") {
            return Ok(i);
        }
        if first_file.is_none() {
            first_file = Some(i);
        }
    }
    first_file.ok_or_else(|| "zip archive contains no SQL file entry".into())
}

fn run(cli: &Cli) -> Result<(), Box<dyn Error>> {
    let dump_sha256 = sha256_file(&cli.dump)?;

    // Stream the SQL directly without buffering the whole ~320 MB dump in RAM.
    let is_zip = cli
        .dump
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("zip"));
    if is_zip {
        let mut archive = zip::ZipArchive::new(File::open(&cli.dump)?)?;
        let idx = select_zip_entry(&mut archive)?;
        let entry = archive.by_index(idx)?;
        let dump_file = entry.name()?.into_owned();
        let reader = BufReader::new(CappedRead {
            inner: entry,
            remaining: MAX_SQL_BYTES,
        });
        import_sql(cli, reader, dump_file, dump_sha256)
    } else {
        let dump_file = cli
            .dump
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("dump.sql")
            .to_string();
        let reader = BufReader::new(File::open(&cli.dump)?);
        import_sql(cli, reader, dump_file, dump_sha256)
    }
}

fn import_sql(
    cli: &Cli,
    reader: impl BufRead,
    dump_file: String,
    dump_sha256: String,
) -> Result<(), Box<dyn Error>> {
    // Clear prior output so deleted objects don't linger.
    for sub in ["schema", "procs"] {
        let p = cli.out.join(sub);
        if p.exists() {
            fs::remove_dir_all(&p)?;
        }
    }

    let mut imp = Importer {
        out: cli.out.clone(),
        tables: BTreeMap::new(),
        functions: BTreeSet::new(),
        sequences: Vec::new(),
        constraints: Vec::new(),
        misc: Vec::new(),
    };
    let mut preamble: Vec<String> = Vec::new();
    let mut cur: Option<(String, String)> = None; // (type, basename)
    let mut body: Vec<String> = Vec::new();
    let mut data_mode: Option<(String, u64)> = None; // (table, row count)
    let mut builder = ArtifactBuilder::default();
    let mut cache_rows: Option<stalecache::CacheRows> = None;
    let mut cache_exceptions: Option<stalecache::CacheExceptions> = None;
    // Which of the scan's two tables the current COPY block is, if either. A tag
    // rather than a name comparison: this runs on every one of the dump's rows.
    let mut feeding: Option<Feeding> = None;

    for line in reader.lines() {
        let line = line?;
        if let Some((table, count)) = data_mode.as_mut() {
            if line == "\\." {
                imp.tables.insert(table.clone(), *count);
                builder.end_copy();
                feeding = None;
                data_mode = None;
            } else {
                *count += 1;
                builder.feed(&line);
                match feeding {
                    Some(Feeding::Cache) => {
                        if let Some(rows) = cache_rows.as_mut() {
                            rows.feed(&line);
                        }
                    }
                    Some(Feeding::Exceptions) => {
                        if let Some(ex) = cache_exceptions.as_mut() {
                            ex.feed(&line);
                        }
                    }
                    None => {}
                }
            }
            continue;
        }
        if line.starts_with("COPY ") && line.trim_end().ends_with("FROM stdin;") {
            if let Some(table) = copy_table(&line) {
                builder.begin_copy(&table, &line);
                if cli.stale_cache_report.is_some() {
                    if table == stalecache::TABLE {
                        cache_rows = stalecache::CacheRows::from_copy_line(&line);
                        feeding = cache_rows.is_some().then_some(Feeding::Cache);
                    } else if table == stalecache::EXCEPTIONS_TABLE {
                        cache_exceptions = stalecache::CacheExceptions::from_copy_line(&line);
                        feeding = cache_exceptions.is_some().then_some(Feeding::Exceptions);
                    }
                }
                data_mode = Some((table, 0));
            }
            continue;
        }
        if let Some((name, typ)) = parse_header(&line) {
            if let Some((ptyp, pbase)) = cur.take() {
                imp.finalize(&ptyp, &pbase, &body)?;
            }
            cur = Some((typ, obj_basename(&name)));
            body = Vec::new();
            continue;
        }
        if is_noise(&line) {
            continue;
        }
        if cur.is_some() {
            body.push(line);
        } else {
            preamble.push(line);
        }
    }
    // Rows reach the builder as they stream, so a dump cut off before a block's
    // `\.` would otherwise ship a partial table behind a fresh manifest.
    if let Some((table, _)) = data_mode {
        return Err(
            format!("dump ended inside the COPY block for {table} — truncated file?").into(),
        );
    }
    if let Some((ptyp, pbase)) = cur.take() {
        imp.finalize(&ptyp, &pbase, &body)?;
    }

    // Grouped/preamble files.
    if let Some(text) = trim_block(&preamble) {
        write_file(&cli.out.join("schema/_preamble.sql"), &text)?;
    }
    for (name, parts) in [
        ("sequences.sql", &imp.sequences),
        ("constraints.sql", &imp.constraints),
        ("_misc.sql", &imp.misc),
    ] {
        if !parts.is_empty() {
            write_file(&cli.out.join("schema").join(name), &parts.join("\n\n"))?;
        }
    }

    // The cover is computed for the data month's own year, so the artifact is a
    // pure function of the dump.
    let cover_year: i32 = cli
        .month
        .split('_')
        .next()
        .and_then(|y| y.parse().ok())
        .unwrap_or(2026);
    let (artifact, artifact_blake3) = builder.build(BUILDER_VERSION, cover_year)?;
    let artifact_bytes = artifact.len();
    artifact::write_bytes(&cli.emit_artifact, &artifact)?;

    // Opt-in staleness scan. It runs against the artifact just built from *this*
    // dump, never the one embedded in this binary, so the recompute and the cache
    // always come from the same pattern rows.
    if let Some(path) = &cli.stale_cache_report {
        let rows = cache_rows.ok_or("dump has no vpic.wmiyearvalidchars COPY block")?;
        // An absent exceptions block is an empty exception list: that is what an
        // empty table means to the proc too.
        let exceptions = cache_exceptions.map(stalecache::CacheExceptions::into_wmis);
        let db = ultravin::Db::from_bytes(&artifact).map_err(|e| format!("stale-cache: {e}"))?;
        let report = rows.report(&db, &cli.month, &exceptions.unwrap_or_default());
        write_file(path, &serde_json::to_string_pretty(&report)?)?;
        eprintln!("vpic-import: stale-cache report -> {}", path.display());
    }

    let total_rows: u64 = imp.tables.values().sum();
    let manifest = Manifest {
        month: cli.month.clone(),
        source_url: format!(
            "https://vpic.nhtsa.dot.gov/Downloads/vPICList_lite_{}.plain.zip",
            cli.month
        ),
        dump_file,
        dump_sha256,
        dump_bytes: fs::metadata(&cli.dump)?.len(),
        builder_version: env!("CARGO_PKG_VERSION").to_string(),
        table_count: imp.tables.len(),
        function_count: imp.functions.len(),
        total_rows,
        tables: imp.tables.clone(),
        functions: imp.functions.iter().cloned().collect(),
        artifact_blake3,
        artifact_bytes,
    };
    let manifest_json = serde_json::to_string_pretty(&manifest)?;
    write_file(&cli.out.join("manifest.json"), &manifest_json)?;
    // The crate carries a copy beside the artifact it pins (data/manifest.json):
    // build.rs checks a downloaded artifact against its artifact_blake3, and the
    // packaged crate cannot reach vpic/. tests/test_data_pin.py keeps the two
    // byte-identical.
    if let Some(dir) = cli.emit_artifact.parent() {
        write_file(&dir.join("manifest.json"), &manifest_json)?;
    }

    eprintln!(
        "vpic-import: {} tables ({} rows), {} functions; sha256={}",
        manifest.table_count, manifest.total_rows, manifest.function_count, manifest.dump_sha256
    );
    Ok(())
}

fn main() {
    let cli = Cli::parse();
    if let Err(e) = run(&cli) {
        eprintln!("vpic-import error: {e}");
        std::process::exit(1);
    }
}
