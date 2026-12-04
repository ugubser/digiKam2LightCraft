#![forbid(unsafe_code)]
#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::todo,
    clippy::unimplemented,
    clippy::unreachable
)]

use std::path::PathBuf;

use anyhow::{Context, Result, ensure};
use clap::{Args, Parser, Subcommand};
use digikam2lightcraft::{
    adapter::{self, Faces, MetadataSource, Options},
    bundle, control, import_live, inventory, io, lightroom, migrate,
    model::RootMapping,
    reconcile, relink,
    source::Source,
};

#[derive(Parser)]
#[command(
    version,
    about = "Preserve, inspect and replay digiKam metadata into LightCraft"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}
#[derive(Subcommand)]
enum Command {
    /// Inventory active records and missing paths. Never modifies the source.
    Inspect {
        #[command(flatten)]
        source: SourceArgs,
        #[arg(long)]
        output: Option<PathBuf>,
    },
    /// Make a durable target-independent snapshot of database metadata and XMP sidecars.
    Extract {
        #[command(flatten)]
        source: SourceArgs,
        #[arg(long)]
        bundle: PathBuf,
        #[arg(long)]
        sample: Option<usize>,
        #[arg(long)]
        no_sidecars: bool,
    },
    /// Create or safely refresh a managed LightCraft library, referencing originals in place.
    Import {
        #[arg(long)]
        bundle: PathBuf,
        #[arg(long)]
        library: PathBuf,
        #[arg(long, value_enum, default_value = "named")]
        faces: Faces,
        #[arg(long, value_enum, default_value = "database")]
        metadata_source: MetadataSource,
        #[arg(long,value_parser=parse_root)]
        root: Vec<RootMapping>,
        #[arg(long)]
        limit: Option<usize>,
    },
    /// Find missing originals and uncatalogued media, excluding trash and resource forks.
    Inventory {
        #[arg(long)]
        bundle: PathBuf,
        #[arg(long)]
        output: Option<PathBuf>,
    },
    /// Reconcile migration identities and detect subsequent LightCraft changes.
    Verify {
        #[arg(long)]
        bundle: PathBuf,
        #[arg(long)]
        library: PathBuf,
    },
    /// Compare the library open in a running LightCraft with the digiKam database: which photos
    /// digiKam no longer has, and why. Reads both; with --apply, marks the result as albums in
    /// one album folder for review (nothing is removed, no file is touched).
    Reconcile {
        #[command(flatten)]
        source: SourceArgs,
        /// LightCraft's control address (`lightcraft --control 7980`).
        #[arg(long, default_value = "127.0.0.1:7980")]
        control: String,
        /// Create the review albums. Without it, only report.
        #[arg(long)]
        apply: bool,
        /// Name of the album folder the review albums go in (must not exist yet).
        #[arg(long, default_value = "digiKam reconcile")]
        album_folder: String,
        /// Write the full result (every photo id per category) to this new .json file.
        #[arg(long)]
        output: Option<PathBuf>,
    },
    /// Add the digiKam photos captured since a date that the library open in a running LightCraft
    /// doesn't have yet, with digiKam's database metadata, through LightCraft's own commands.
    /// Without --apply, only report what would be imported.
    ImportNew {
        #[command(flatten)]
        source: SourceArgs,
        /// Capture date to start from, YYYY-MM-DD (inclusive).
        #[arg(long)]
        since: String,
        /// LightCraft's control address (`lightcraft --control 7980`).
        #[arg(long, default_value = "127.0.0.1:7980")]
        control: String,
        /// Leave out a JPEG next to a raw of the same name (RAW+JPEG pairs), as Lightroom does.
        #[arg(long)]
        skip_raw_companions: bool,
        /// Don't turn digiKam's groups into stacks: photos stay side by side, as LightCraft's
        /// own import leaves a raw and its JPEG.
        #[arg(long)]
        no_stacks: bool,
        /// Import. Without it, only report.
        #[arg(long)]
        apply: bool,
        /// Write the full result to this new .json file.
        #[arg(long)]
        output: Option<PathBuf>,
    },
    /// Stage 1: create a new LightCraft library and import a Lightroom Classic catalog (.lrcat)
    /// or catalog backup (.zip) into it with LightCraft's own importer, in the running app.
    ImportLightroom {
        /// The .lrcat, or a Lightroom backup .zip.
        #[arg(long)]
        catalog: PathBuf,
        /// Name of the new library (its folder name).
        #[arg(long)]
        name: String,
        /// Folder the new library is created in.
        #[arg(long)]
        location: PathBuf,
        /// LightCraft's control address (`lightcraft --control 7980`).
        #[arg(long, default_value = "127.0.0.1:7980")]
        control: String,
    },
    /// Stage 2: point missing photos at the same relative path under another folder (a drive
    /// now mounted under another name), where their file is. Without --apply, only report.
    RelinkPrefix {
        /// The folder the library has the photos in, e.g. /Volumes/OldName/Photos.
        #[arg(long)]
        from: String,
        /// Where that folder is now, e.g. /Volumes/NewName/Photos.
        #[arg(long)]
        to: String,
        /// LightCraft's control address (`lightcraft --control 7980`).
        #[arg(long, default_value = "127.0.0.1:7980")]
        control: String,
        /// Relink. Without it, only report.
        #[arg(long)]
        apply: bool,
        /// Write the full plan to this new .json file.
        #[arg(long)]
        output: Option<PathBuf>,
    },
    /// Describe native mappings, approximations, archived data and upgrade policy.
    Capabilities,
}
#[derive(Args)]
struct SourceArgs {
    /// digiKam core SQLite database (digikam4.db), from a stable backup without an active WAL.
    #[arg(long)]
    database: PathBuf,
    /// Explicit source root id to local directory mapping, repeatable: --root '1=/Photos'.
    #[arg(long,required=true,value_parser=parse_root)]
    root: Vec<RootMapping>,
}
fn parse_root(raw: &str) -> std::result::Result<RootMapping, String> {
    let (id, path) = raw
        .split_once('=')
        .ok_or("use --root ID=/absolute/photo/root")?;
    let id = id
        .parse::<i64>()
        .map_err(|_| "root id must be an integer")?;
    if path.is_empty() {
        return Err("root path is empty".to_string());
    }
    Ok(RootMapping {
        id,
        path: PathBuf::from(path),
    })
}
fn run() -> Result<()> {
    let cli = Cli::parse();
    let result = match cli.command {
        Command::Inspect { source, output } => {
            let source = Source::open(&source.database, source.root)?;
            let report = bundle::inspect(&source)?;
            if let Some(path) = output {
                let mut protected = source
                    .roots
                    .iter()
                    .map(|r| r.path.clone())
                    .collect::<Vec<_>>();
                protected.push(
                    source
                        .path
                        .parent()
                        .context("source database parent")?
                        .to_path_buf(),
                );
                io::new_report(&path, &report, &protected)?;
            }
            report
        }
        Command::Extract {
            source,
            bundle,
            sample,
            no_sidecars,
        } => {
            let source = Source::open(&source.database, source.root)?;
            serde_json::to_value(bundle::extract(&source, &bundle, sample, !no_sidecars)?)?
        }
        Command::Import {
            bundle,
            library,
            faces,
            metadata_source,
            root,
            limit,
        } => {
            ensure!(limit != Some(0), "limit must be positive");
            serde_json::to_value(migrate::import(
                &bundle,
                &library,
                Options {
                    faces,
                    metadata_source,
                    roots: root,
                },
                limit,
            )?)?
        }
        Command::Inventory { bundle, output } => {
            let report = inventory::inspect(&bundle)?;
            if let Some(path) = output {
                let manifest: digikam2lightcraft::model::Manifest = serde_json::from_slice(
                    &io::read_bounded(&bundle.join("manifest.json"), 4 * 1024 * 1024)?,
                )?;
                let mut protected = manifest
                    .roots
                    .into_iter()
                    .map(|r| r.path)
                    .collect::<Vec<_>>();
                protected.push(
                    manifest
                        .source_db
                        .parent()
                        .context("source database parent")?
                        .to_path_buf(),
                );
                protected.push(bundle);
                io::new_report(&path, &report, &protected)?;
            }
            report
        }
        Command::Verify { bundle, library } => migrate::verify(&bundle, &library)?,
        Command::Reconcile {
            source,
            control,
            apply,
            album_folder,
            output,
        } => {
            let source = Source::open(&source.database, source.root)?;
            let roots: Vec<PathBuf> = source.roots.iter().map(|r| r.path.clone()).collect();
            let index = reconcile::DigikamIndex::new(&source.image_locations(), &roots);
            let mut client = control::Client::new(&control, std::time::Duration::from_secs(1800));
            let photos = reconcile::library_photos(&mut client, &roots, &mut |step| {
                eprintln!("digikam2lightcraft: {step}");
            })?;
            let plan = reconcile::plan(&photos, &index);
            let counts: serde_json::Map<String, serde_json::Value> = plan
                .photos
                .iter()
                .map(|(category, ids)| (category.album_name().to_string(), ids.len().into()))
                .collect();
            let examples: serde_json::Map<String, serde_json::Value> = plan
                .examples
                .iter()
                .filter(|(_, paths)| !paths.is_empty())
                .map(|(category, paths)| {
                    (category.album_name().to_string(), serde_json::json!(paths))
                })
                .collect();
            if let Some(path) = output {
                let mut protected = roots.clone();
                protected.push(
                    source
                        .path
                        .parent()
                        .context("source database parent")?
                        .to_path_buf(),
                );
                io::new_report(
                    &path,
                    &serde_json::json!({"photos": photos, "plan": plan}),
                    &protected,
                )?;
            }
            let albums = if apply {
                let made = reconcile::apply(&mut client, &plan, &album_folder)?;
                serde_json::json!(
                    made.iter()
                        .map(|(category, id)| (
                            category.album_name().to_string(),
                            serde_json::json!(id)
                        ))
                        .collect::<serde_json::Map<_, _>>()
                )
            } else {
                serde_json::Value::Null
            };
            serde_json::json!({
                "libraryPhotos": photos.len(),
                "digikamActive": index.active_count(),
                "counts": counts,
                "examples": examples,
                "applied": apply,
                "albums": albums,
            })
        }
        Command::ImportNew {
            source,
            since,
            control,
            skip_raw_companions,
            no_stacks,
            apply,
            output,
        } => {
            ensure!(
                since.len() == 10
                    && since.as_bytes().get(4) == Some(&b'-')
                    && since.as_bytes().get(7) == Some(&b'-'),
                "--since expects YYYY-MM-DD"
            );
            let source = Source::open(&source.database, source.root)?;
            let options = Options {
                faces: Faces::None,
                metadata_source: MetadataSource::Database,
                roots: source.roots.clone(),
            };
            let (candidates, skipped) =
                import_live::candidates(&source, &since, &options, skip_raw_companions)?;
            let mut client = control::Client::new(&control, std::time::Duration::from_secs(1800));
            let report = import_live::run(
                &mut client,
                &candidates,
                skipped.len(),
                !no_stacks,
                apply,
                &mut |step| {
                    eprintln!("digikam2lightcraft: {step}");
                },
            )?;
            let value = serde_json::to_value(&report)?;
            if let Some(path) = output {
                let mut protected: Vec<PathBuf> =
                    source.roots.iter().map(|r| r.path.clone()).collect();
                protected.push(
                    source
                        .path
                        .parent()
                        .context("source database parent")?
                        .to_path_buf(),
                );
                io::new_report(
                    &path,
                    &serde_json::json!({"report": value, "rawCompanionsSkipped": skipped}),
                    &protected,
                )?;
            }
            value
        }
        Command::ImportLightroom {
            catalog,
            name,
            location,
            control,
        } => {
            let mut client = control::Client::new(&control, std::time::Duration::from_secs(1800));
            lightroom::import_into_new_library(
                &mut client,
                &catalog,
                &name,
                &location,
                &mut |step| {
                    eprintln!("digikam2lightcraft: {step}");
                },
            )?
        }
        Command::RelinkPrefix {
            from,
            to,
            control,
            apply,
            output,
        } => {
            relink::check_prefixes(&from, &to)?;
            let mut client = control::Client::new(&control, std::time::Duration::from_secs(1800));
            eprintln!("digikam2lightcraft: checking which originals are missing");
            let missing = relink::missing(&mut client)?;
            let plan = relink::plan(&missing, &from, &to, &|p| std::path::Path::new(p).is_file());
            if let Some(path) = output {
                io::new_report(&path, &plan, &[PathBuf::from(&to)])?;
            }
            let relinked = if apply {
                relink::apply(&mut client, &plan)?
            } else {
                serde_json::Value::Null
            };
            serde_json::json!({
                "missing": missing.len(),
                "found": plan.found.len(),
                "notAtNewPlace": plan.not_at_new_place.len(),
                "notAtNewPlaceExamples": plan.not_at_new_place.iter().take(5).collect::<Vec<_>>(),
                "elsewhere": plan.elsewhere,
                "applied": apply,
                "result": relinked.get("missing").map(|_| serde_json::json!({
                    "relinked": relinked["found"].as_array().map_or(0, Vec::len),
                    "stillMissing": relinked["missing"],
                })),
            })
        }
        Command::Capabilities => adapter::capabilities(),
    };
    let stdout = std::io::stdout();
    let mut writer = stdout.lock();
    serde_json::to_writer_pretty(&mut writer, &result).context("write command result")?;
    use std::io::Write;
    writeln!(writer)?;
    Ok(())
}
fn main() -> std::process::ExitCode {
    match run() {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("digikam2lightcraft: {error:#}");
            std::process::ExitCode::FAILURE
        }
    }
}
