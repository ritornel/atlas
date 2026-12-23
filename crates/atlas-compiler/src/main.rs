#![forbid(unsafe_code)]

use std::path::PathBuf;
use std::process::ExitCode;

use atlas_compiler::bench_churn::{BenchChurnConfig, run_bench_churn};
use atlas_compiler::{CompileConfig, parse_namespace_list, run_code_links, run_compile};
use clap::{Args, Parser, Subcommand};

#[derive(Debug, Parser)]
#[command(
    name = "atlas-compiler",
    about = "Streaming full-planet Static Metadata Atlas v1 compiler"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Compile selected (or all 11 active) Static Metadata Atlas v1 namespaces.
    Compile(CompileArgs),
    /// Measure how much one month of Discogs changes: the credits of albums, and whose
    /// pages list them.
    BenchChurn(BenchChurnArgs),
    /// List the album links that rest on a shared code and are still to be read.
    CodeLinks(CodeLinksArgs),
}

#[derive(Debug, Args)]
struct CodeLinksArgs {
    /// Directory for `refused_code_links.tsv`, `code_links_to_read.tsv`, `new_links.tsv`,
    /// `verdicts.tsv` and `verdicts_unplaced.tsv`. Not the one that holds
    /// `--code-link-verdicts`.
    #[arg(long)]
    out_dir: PathBuf,

    /// Optional TSV of what readers have decided so far.
    #[arg(long)]
    code_link_verdicts: Option<PathBuf>,

    /// Path or command name for the `psql` CLI (inherits PGHOST/PGUSER/PGSSL* env vars).
    #[arg(long, default_value = "psql")]
    psql_cmd: String,
}

#[derive(Debug, Args)]
struct CompileArgs {
    /// Output archive root directory (writes v1/{gen}/manifest.json, shards, blobs, census.json).
    #[arg(long)]
    out_dir: PathBuf,

    /// Scratch directory for disk-backed super-buckets (cleaned after each namespace).
    #[arg(long)]
    work_dir: PathBuf,

    /// Generation identifier matching YYYY-MM or YYYY-MM-N.
    #[arg(long, default_value = "2026-12")]
    generation: String,

    /// Zstd compression level (1..=22).
    #[arg(long, default_value_t = 19)]
    zstd_level: i32,

    /// Path or command name for the `psql` CLI (inherits PGHOST/PGUSER/PGSSL* env vars).
    #[arg(long, default_value = "psql")]
    psql_cmd: String,

    /// Optional Discogs monthly artists XML dump (`.xml.gz`).
    #[arg(long)]
    discogs_artists_xml: Option<PathBuf>,

    /// Optional Discogs monthly releases XML dump (`.xml.gz`).
    #[arg(long)]
    discogs_releases_xml: Option<PathBuf>,

    /// Optional JSON file of derived-link overrides (`{"deny": [...], "force": [...]}`).
    #[arg(long)]
    link_overrides: Option<PathBuf>,

    /// Optional TSV of what readers decided about code-only album links.
    #[arg(long)]
    code_link_verdicts: Option<PathBuf>,

    /// Optional directory containing the 15 CC0 MusicBrainz Parquet tables.
    #[arg(long)]
    mb_parquet_dir: Option<PathBuf>,

    /// Optional directory containing `cdtoc/`, `medium_cdtoc/`, `*_gid_redirect/`,
    /// and `mbdump-cdstubs.tar.bz2`.
    #[arg(long)]
    id_inputs_dir: Option<PathBuf>,

    /// Optional Wikidata music entities TSV (`wikidata_music_entities_all.tsv`).
    #[arg(long)]
    wikidata_tsv: Option<PathBuf>,

    /// Optional Muziekweb N-Triples gzip dump (`flat_full.nt.gz`).
    #[arg(long)]
    muziekweb_nt: Option<PathBuf>,

    /// Optional AcousticBrainz 27-byte core rows archive (`ab_core_rows_27b.bin.zst`).
    #[arg(long)]
    acousticbrainz_rows: Option<PathBuf>,

    /// Optional side file that lists which album got something from which Discogs entry
    /// (needs `--discogs-releases-xml`).
    #[arg(long, env = "ATLAS_LINK_LOG", requires = "discogs_releases_xml")]
    link_log: Option<PathBuf>,

    /// Comma-separated namespace list or `"all"`.
    #[arg(long, default_value = "all")]
    namespaces: String,

    /// Emit `census.json` and exit 0 even if the publish-time 2x headroom gate fails.
    #[arg(long, default_value_t = false)]
    allow_census_fail: bool,

    /// Optional deterministic Unix timestamp (seconds) recorded in `manifest.json`
    /// and `census.json` (defaults to current wall-clock Unix time when omitted).
    #[arg(long)]
    created_at_unix: Option<i64>,
}

#[derive(Debug, Args)]
struct BenchChurnArgs {
    /// Older monthly Discogs releases XML dump (`.xml.gz`).
    #[arg(long)]
    old_xml: PathBuf,

    /// Newer monthly Discogs releases XML dump (`.xml.gz`).
    #[arg(long)]
    new_xml: PathBuf,

    /// Optional local TSV/CSV file of `crosswalk.artist_mb_discogs` rows.
    #[arg(long)]
    crosswalk: Option<PathBuf>,

    /// Optional local Wikidata TSV (`wikidata_music_entities_all.tsv` or 2-col `mbid\tdc_id`).
    #[arg(long)]
    wikidata: Option<PathBuf>,

    /// Link log of a build (`compile --link-log`), which says what MusicBrainz has too.
    #[arg(long)]
    link_log: PathBuf,

    /// Output JSON path for the churn report.
    #[arg(long)]
    out: PathBuf,

    /// Optional scratch directory for disk buckets (defaults to temp dir).
    #[arg(long)]
    work_dir: Option<PathBuf>,

    /// Optional `psql` command (only used if `--use-pg` is passed without `--crosswalk`).
    #[arg(long, default_value = "psql")]
    psql_cmd: String,

    /// Load `crosswalk.artist_mb_discogs` from PostgreSQL when `--crosswalk` is omitted.
    #[arg(long, default_value_t = false)]
    use_pg: bool,

    /// Number of disk partition buckets (power of two in `1..=256`).
    #[arg(long, default_value_t = 64)]
    n_buckets: usize,

    /// Zstd compression level for shard wire-size sampling (1..=22).
    #[arg(long, default_value_t = 19)]
    zstd_level: i32,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let res = match cli.command {
        Command::Compile(args) => run_compile_cmd(args),
        Command::BenchChurn(args) => run_churn_cmd(args),
        Command::CodeLinks(args) => run_code_links_cmd(args),
    };
    match res {
        Ok(()) => ExitCode::SUCCESS,
        Err(msg) => {
            eprintln!("error: {msg}");
            ExitCode::FAILURE
        }
    }
}

fn run_compile_cmd(args: CompileArgs) -> Result<(), String> {
    let namespaces = parse_namespace_list(&args.namespaces).map_err(|e| e.to_string())?;
    let cfg = CompileConfig {
        out_dir: args.out_dir,
        work_dir: args.work_dir,
        generation: args.generation,
        zstd_level: args.zstd_level,
        psql_cmd: args.psql_cmd,
        discogs_artists_xml: args.discogs_artists_xml,
        discogs_releases_xml: args.discogs_releases_xml,
        link_overrides: args.link_overrides,
        code_link_verdicts: args.code_link_verdicts,
        mb_parquet_dir: args.mb_parquet_dir,
        id_inputs_dir: args.id_inputs_dir,
        wikidata_tsv: args.wikidata_tsv,
        muziekweb_nt: args.muziekweb_nt,
        acousticbrainz_rows: args.acousticbrainz_rows,
        link_log: args.link_log,
        namespaces,
        allow_census_fail: args.allow_census_fail,
        created_at_unix: args.created_at_unix,
    };

    let report = run_compile(&cfg).map_err(|e| e.to_string())?;
    let summary = serde_json::to_string_pretty(&report).map_err(|e| e.to_string())?;
    println!("{summary}");
    Ok(())
}

fn run_code_links_cmd(args: CodeLinksArgs) -> Result<(), String> {
    let verdicts = args.code_link_verdicts.as_deref();
    let telemetry =
        run_code_links(&args.psql_cmd, verdicts, &args.out_dir).map_err(|e| e.to_string())?;
    let summary = serde_json::to_string_pretty(&telemetry).map_err(|e| e.to_string())?;
    println!("{summary}");
    Ok(())
}

fn run_churn_cmd(args: BenchChurnArgs) -> Result<(), String> {
    let work_dir = args
        .work_dir
        .unwrap_or_else(|| std::env::temp_dir().join("atlas_bench_churn"));
    let cfg = BenchChurnConfig {
        old_xml: args.old_xml,
        new_xml: args.new_xml,
        crosswalk: args.crosswalk,
        wikidata: args.wikidata,
        link_log: args.link_log,
        out: args.out,
        work_dir,
        psql_cmd: args.psql_cmd,
        use_pg: args.use_pg,
        n_buckets: args.n_buckets,
        zstd_level: args.zstd_level,
    };
    let report = run_bench_churn(&cfg).map_err(|e| e.to_string())?;
    let summary = serde_json::to_string_pretty(&report).map_err(|e| e.to_string())?;
    println!("{summary}");
    Ok(())
}
