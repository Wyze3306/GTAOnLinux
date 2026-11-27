mod profile;
mod store;
mod upstream;

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io::ErrorKind;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use anyhow::{Context, Result, ensure};
use clap::{Parser, Subcommand};
use profile::Settings;
use victory_pipeline::Cache;

#[derive(Parser)]
#[command(
    about = "Precompile VIctory shader containers on a Linux CPU with a measured host profile."
)]
struct Cli {
    #[command(subcommand)]
    action: Action,
}

#[derive(Subcommand)]
enum Action {
    /// Verify a measured profile against Wine, using a container or a witness from an archive.
    #[command(group(clap::ArgGroup::new("input").required(true).args(["container", "archive"])))]
    Calibrate {
        #[arg(long, value_name = "WAVE,NULL_SLOT,RAW_BASE,RDNA_MASK")]
        host_settings: Settings,
        #[arg(long, requires = "reference")]
        container: Option<PathBuf>,
        /// The original two-character cache shard and 62-character entry name are required.
        #[arg(long, requires = "container")]
        reference: Option<PathBuf>,
        /// Search this archive for a shader already translated in the reference cache.
        #[arg(long, requires = "cache_dir")]
        archive: Option<PathBuf>,
        /// The existing Wine shader cache directory containing the two-character shards.
        #[arg(long, requires = "archive")]
        cache_dir: Option<PathBuf>,
        #[arg(long)]
        profile: PathBuf,
    },
    /// Fill a VIctory cache from standalone containers or archives containing SGD5 records.
    Compile {
        #[arg(long)]
        profile: PathBuf,
        /// The runtime's shader entry directory, such as cache/shaders.
        #[arg(long)]
        cache_dir: PathBuf,
        /// Maximum workers, limited to the CPU slots available to this process.
        #[arg(long, default_value = "2")]
        jobs: NonZeroUsize,
        #[arg(required = true, value_name = "FILE")]
        files: Vec<PathBuf>,
    },
}

#[derive(Default)]
struct Totals {
    records: usize,
    written: usize,
    existing: usize,
    duplicates: usize,
    failed: usize,
    file_errors: usize,
    failure_reasons: BTreeMap<String, usize>,
}

enum Outcome {
    Written,
    Existing,
    Duplicate,
}

fn record(
    source: &upstream::Source<'_>,
    build: &[u8; 32],
    cache: &Cache,
    seen: &Mutex<HashSet<String>>,
) -> Result<Outcome> {
    let bytes = upstream::container_bytes(source).context("cannot read shader container")?;
    let (key, convert) = upstream::encoded(build, &bytes)?;
    if !seen.lock().expect("shader set lock").insert(key.to_hex()) {
        return Ok(Outcome::Duplicate);
    }
    let path = cache.path_for(&key);
    match fs::read(&path) {
        Ok(existing) => {
            ensure!(
                upstream::is_current_entry(&existing),
                "invalid or stale existing entry preserved at {}",
                path.display()
            );
            return Ok(Outcome::Existing);
        }
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    }
    let encoded = convert()?;
    Ok(if store::publish(&path, &encoded)? {
        Outcome::Written
    } else {
        Outcome::Existing
    })
}

fn compile(
    files: &[PathBuf],
    cache_dir: &Path,
    profile: &Path,
    workers: NonZeroUsize,
) -> Result<()> {
    let (settings, build) = profile::load(profile)?;
    let cache = Cache::open(cache_dir)?;
    let workers = workers
        .get()
        .min(std::thread::available_parallelism().map_or(2, NonZeroUsize::get));
    let seen = Mutex::new(HashSet::new());
    let totals = Mutex::new(Totals::default());
    let started = Instant::now();
    for path in files {
        let data = match upstream::read_input(path) {
            Ok(data) => data,
            Err(e) => {
                eprintln!("{}: {e}", path.display());
                totals.lock().expect("totals").file_errors += 1;
                continue;
            }
        };
        let records = upstream::sources(&data);
        if records.is_empty() {
            eprintln!("{}: no recognized shader containers.", path.display());
            totals.lock().expect("totals").file_errors += 1;
            continue;
        }
        println!("{}: {} records.", path.display(), records.len());
        let next = AtomicUsize::new(0);
        std::thread::scope(|scope| -> Result<()> {
            for _ in 0..workers.min(records.len()) {
                std::thread::Builder::new()
                    .spawn_scoped(scope, || {
                        victory_shader::emit::set_thread_max_wave(Some(settings.0[0]));
                        while let Some(source) = records.get(next.fetch_add(1, Ordering::Relaxed)) {
                            let result = record(source, &build, &cache, &seen);
                            let mut totals = totals.lock().expect("totals");
                            totals.records += 1;
                            match result {
                                Ok(Outcome::Written) => totals.written += 1,
                                Ok(Outcome::Existing) => totals.existing += 1,
                                Ok(Outcome::Duplicate) => totals.duplicates += 1,
                                Err(error) => {
                                    totals.failed += 1;
                                    *totals
                                        .failure_reasons
                                        .entry(error.root_cause().to_string())
                                        .or_default() += 1;
                                    if totals.failed <= 20 {
                                        eprintln!(
                                            "{}{}: {error:#}",
                                            path.display(),
                                            source.label()
                                        );
                                    }
                                }
                            }
                            if totals.records.is_multiple_of(1000) {
                                println!(
                                    "{} records processed, {} written, {} failures, {:.0} s.",
                                    totals.records,
                                    totals.written,
                                    totals.failed,
                                    started.elapsed().as_secs_f64()
                                );
                            }
                        }
                    })
                    .context("starting translation worker")?;
            }
            Ok(())
        })?;
    }
    let t = totals.into_inner().expect("totals");
    println!(
        "Records: {}. Written: {}. Existing: {}. Duplicates: {}. Failed: {}. File errors: {}. Elapsed: {:.3} s.",
        t.records,
        t.written,
        t.existing,
        t.duplicates,
        t.failed,
        t.file_errors,
        started.elapsed().as_secs_f64()
    );
    for (reason, count) in &t.failure_reasons {
        println!("Failed for this reason: {count} — {reason}");
    }
    ensure!(
        t.failed == 0 && t.file_errors == 0,
        "precompilation incomplete"
    );
    Ok(())
}

fn main() -> Result<()> {
    match Cli::parse().action {
        Action::Calibrate {
            host_settings,
            container,
            reference,
            archive,
            cache_dir,
            profile,
        } => match (container.zip(reference), archive.zip(cache_dir)) {
            (Some((container, reference)), None) => {
                profile::calibrate(host_settings, &container, &reference, &profile)
            }
            (None, Some((archive, cache_dir))) => {
                profile::calibrate_archive(host_settings, &archive, &cache_dir, &profile)
            }
            _ => anyhow::bail!(
                "specify either --container and --reference, or --archive and --cache-dir"
            ),
        },
        Action::Compile {
            profile,
            cache_dir,
            jobs,
            files,
        } => compile(&files, &cache_dir, &profile, jobs),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn calibration_takes_one_complete_source_pair() {
        let valid = [
            "native",
            "calibrate",
            "--profile",
            "out",
            "--host-settings",
            "32,9,0,0",
        ];
        for arguments in [
            vec!["--container", "a", "--reference", "b"],
            vec!["--archive", "a", "--cache-dir", "b"],
        ] {
            assert!(Cli::try_parse_from(valid.into_iter().chain(arguments)).is_ok());
        }
        for arguments in [
            vec![],
            vec!["--archive", "a"],
            vec!["--container", "a", "--cache-dir", "b"],
            vec![
                "--container",
                "a",
                "--reference",
                "b",
                "--archive",
                "c",
                "--cache-dir",
                "d",
            ],
        ] {
            assert!(Cli::try_parse_from(valid.into_iter().chain(arguments)).is_err());
        }
    }
}
