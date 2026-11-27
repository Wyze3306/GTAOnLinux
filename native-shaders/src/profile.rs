use std::collections::HashSet;
use std::fs;
use std::io::ErrorKind;
use std::path::Path;
use std::str::FromStr;

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use victory_pipeline::Cache;
use victory_shader::emit;

use crate::{store, upstream};

const REVISION: &str = env!("GTA_NATIVE_REVISION");

#[derive(Clone, Copy, Debug)]
pub struct Settings(pub [u32; 4]);

impl FromStr for Settings {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        let values: Vec<_> = s
            .split(',')
            .map(str::parse::<u32>)
            .collect::<Result<_, _>>()?;
        let values: [u32; 4] = values.try_into().map_err(|_| {
            anyhow::anyhow!("expected four decimal integers: WAVE,NULL_SLOT,RAW_BASE,RDNA_MASK")
        })?;
        Ok(Self(values))
    }
}

impl Settings {
    fn apply(self) -> Result<[u8; 32]> {
        let [wave, null_slot, raw_base, rdna] = self.0;
        ensure!(
            wave > 0 && null_slot > 0,
            "wave width and last view slot must both be measured"
        );
        ensure!(rdna & !emit::rdna::ALL == 0, "unknown RDNA mask bits");
        emit::set_host_max_wave(wave);
        emit::set_thread_max_wave(Some(wave));
        emit::set_view_heap_limit(null_slot);
        emit::set_raw_views(raw_base);
        emit::set_host_rdna(rdna != 0);
        ensure!(
            emit::host_settings() == self.0,
            "host settings read back as {:?}; check the measured VICTORY_RDNA_FLOAT mask",
            emit::host_settings()
        );
        Ok(upstream::settings_key())
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Calibration {
    format: u32,
    revision: String,
    translator_source: String,
    host_settings: [u32; 4],
    build_key: String,
    emitter_settings: String,
    container_blake3: String,
    reference_key: String,
    reference_blake3: String,
}

fn emitter_settings() -> String {
    blake3::hash(&emit::translation_fingerprint()).to_string()
}

fn check_reference_name(path: &Path, key: &str) -> Result<()> {
    let shard = path
        .parent()
        .and_then(|p| p.file_name())
        .and_then(|s| s.to_str());
    let name = path.file_name().and_then(|s| s.to_str());
    ensure!(
        shard == Some(&key[..2]) && name == Some(&key[2..]),
        "measured settings or input differ from the reference cache key; expected {}/{}",
        &key[..2],
        &key[2..]
    );
    Ok(())
}

pub fn calibrate(
    settings: Settings,
    container: &Path,
    reference: &Path,
    profile: &Path,
) -> Result<()> {
    let build = settings.apply()?;
    let input = upstream::read_input(container)
        .with_context(|| format!("reading {}", container.display()))?;
    ensure!(
        upstream::is_standalone(&input),
        "expected one complete standalone DXBC container"
    );
    let (key, convert) = upstream::encoded(&build, &input)?;
    let key = key.to_hex();
    check_reference_name(reference, &key)?;
    let expected =
        fs::read(reference).with_context(|| format!("reading {}", reference.display()))?;
    let actual = convert().context("translating reference container")?;
    save(settings, build, &input, &key, &expected, &actual, profile)
}

pub fn calibrate_archive(
    settings: Settings,
    archive: &Path,
    cache_dir: &Path,
    profile: &Path,
) -> Result<()> {
    let build = settings.apply()?;
    let mut shards = HashSet::new();
    let entries = fs::read_dir(cache_dir)
        .with_context(|| format!("reading reference cache {}", cache_dir.display()))?;
    for entry in entries {
        let name = entry?.file_name();
        if let Some(name) = name
            .to_str()
            .filter(|s| s.len() == 2 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        {
            shards.insert(name.to_owned());
        }
    }
    ensure!(
        !shards.is_empty(),
        "no reference cache shards in {}",
        cache_dir.display()
    );
    let cache = Cache::open(cache_dir)?;
    let (mut file, length) =
        upstream::open_input(archive).with_context(|| format!("opening {}", archive.display()))?;
    let mut data = Vec::new();
    let mut end = length.min(1 << 20);
    let mut offsets = HashSet::new();
    let mut unreadable = 0;
    let mut seen = HashSet::new();
    loop {
        upstream::read_through(&mut file, &mut data, end)
            .with_context(|| format!("reading {}", archive.display()))?;
        for record in upstream::sources(&data) {
            if !offsets.insert(upstream::offset(&record)) {
                continue;
            }
            let Some(input) = upstream::container_bytes(&record) else {
                unreadable += 1;
                continue;
            };
            let (key, convert) = upstream::encoded(&build, &input)?;
            if !seen.insert(key) {
                continue;
            }
            let hex = key.to_hex();
            if !shards.contains(&hex[..2]) {
                continue;
            }
            let path = cache.path_for(&key);
            let expected = match fs::read(&path) {
                Ok(bytes) => bytes,
                Err(e) if e.kind() == ErrorKind::NotFound => continue,
                Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
            };
            let actual = convert()
                .with_context(|| format!("translating archive witness {}", record.label()))?;
            save(settings, build, &input, &hex, &expected, &actual, profile)?;
            println!(
                "Witness: {}{}. Examined {} records, {} unreadable, read {end} of {length} archive bytes.",
                archive.display(),
                record.label(),
                offsets.len(),
                unreadable
            );
            return Ok(());
        }
        if end == length {
            break;
        }
        // Retry records crossing the previous boundary. Complete offsets are already known.
        end = end.saturating_mul(2).min(length);
    }
    bail!(
        "no matching Wine cache entry in {} records ({} distinct keys, {} unreadable) from {}",
        offsets.len(),
        seen.len(),
        unreadable,
        archive.display()
    )
}

fn save(
    settings: Settings,
    build: [u8; 32],
    input: &[u8],
    key: &str,
    expected: &[u8],
    actual: &[u8],
    profile: &Path,
) -> Result<()> {
    ensure!(
        actual == expected,
        "native VSH2 differs from the Wine reference for {key}"
    );
    let calibration = Calibration {
        format: 1,
        revision: REVISION.to_owned(),
        translator_source: upstream::translator_source().to_owned(),
        host_settings: settings.0,
        build_key: blake3::Hash::from_bytes(build).to_string(),
        emitter_settings: emitter_settings(),
        container_blake3: blake3::hash(input).to_string(),
        reference_key: key.to_owned(),
        reference_blake3: blake3::hash(expected).to_string(),
    };
    store::publish(profile, toml::to_string(&calibration)?.as_bytes())?;
    println!(
        "Profile verified: {} bytes match Wine cache key {key}.",
        actual.len()
    );
    Ok(())
}

pub fn load(path: &Path) -> Result<(Settings, [u8; 32])> {
    let text = fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    let calibration: Calibration = toml::from_str(&text).context("reading calibrated profile")?;
    ensure!(
        calibration.format == 1
            && calibration.revision == REVISION
            && calibration.translator_source == upstream::translator_source(),
        "profile belongs to a different runtime revision or translator; calibrate again"
    );
    for hash in [
        &calibration.container_blake3,
        &calibration.reference_key,
        &calibration.reference_blake3,
    ] {
        blake3::Hash::from_hex(hash).context("invalid calibration reference digest")?;
    }
    let settings = Settings(calibration.host_settings);
    let build = settings.apply()?;
    ensure!(
        calibration.build_key == blake3::Hash::from_bytes(build).to_string()
            && calibration.emitter_settings == emitter_settings(),
        "translator settings differ from calibration; restore the environment or calibrate again"
    );
    Ok((settings, build))
}
