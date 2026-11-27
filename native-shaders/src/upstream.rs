use std::borrow::Cow;
use std::fs::File;
use std::io::Read;
use std::path::Path;
use std::sync::{Mutex, OnceLock};

use anyhow::ensure;
use victory_game::sgd5;
use victory_pipeline::{CacheKey, Converter};
use victory_shader::emit::{self, HostShader, StaticSampler, UserData};
use victory_shader::resource::RootIndexedView;
use victory_shader::{Container, HwStage, RootType};

include!("scanner_upstream.rs");
include!("cache_upstream.rs");

pub fn open_input(path: &Path) -> anyhow::Result<(File, usize)> {
    let file = File::open(path)?;
    let meta = file.metadata()?;
    ensure!(meta.is_file(), "expected a regular input file");
    ensure!(
        meta.len() <= MAX_FILE,
        "input exceeds the upstream {MAX_FILE}-byte scan limit"
    );
    Ok((file, usize::try_from(meta.len())?))
}

pub fn read_through(file: &mut File, bytes: &mut Vec<u8>, end: usize) -> anyhow::Result<()> {
    let extra = end.checked_sub(bytes.len()).expect("prefix grows");
    bytes.try_reserve_exact(extra)?;
    file.by_ref().take(extra as u64).read_to_end(bytes)?;
    ensure!(bytes.len() == end, "input was truncated while reading");
    Ok(())
}

pub fn read_input(path: &Path) -> anyhow::Result<Vec<u8>> {
    let (mut file, length) = open_input(path)?;
    let mut bytes = Vec::new();
    read_through(&mut file, &mut bytes, length)?;
    ensure!(file.read(&mut [0])? == 0, "input grew while reading");
    Ok(bytes)
}

pub fn offset(source: &Source<'_>) -> (usize, bool) {
    match source {
        Source::Raw { offset, .. } => (*offset, false),
        Source::Packed(record) => (record.offset, true),
    }
}

fn raw_length(bytes: &[u8]) -> Option<usize> {
    Some(u32::from_le_bytes(bytes.get(24..28)?.try_into().ok()?) as usize)
}

pub fn container_bytes<'a>(source: &'a Source<'_>) -> Option<Cow<'a, [u8]>> {
    match source {
        // The scanner points raw entries at the remainder of the archive.
        // D3D12 submits a bounded bytecode buffer, independent of the next entry.
        Source::Raw { data, .. } => Some(Cow::Borrowed(data.get(..raw_length(data)?)?)),
        Source::Packed(_) => source.bytes(),
    }
}

pub fn is_standalone(bytes: &[u8]) -> bool {
    Container::parse(bytes).is_ok() && raw_length(bytes) == Some(bytes.len())
}

pub fn translator_source() -> &'static str {
    SOURCE
}

pub fn settings_key() -> [u8; 32] {
    build()
}

pub fn encoded(
    build: &[u8; 32],
    container: &[u8],
) -> anyhow::Result<(CacheKey, impl FnOnce() -> anyhow::Result<Vec<u8>>)> {
    let converter = Translate {
        translate: |bytes: &[u8]| emit::translate(bytes).map_err(|e| e.to_string()),
        source: SOURCE,
        made: Mutex::new(None),
    };
    let mut input = Vec::new();
    input.try_reserve_exact(32 + container.len())?;
    input.extend_from_slice(build);
    input.extend_from_slice(container);
    let key = CacheKey::new(&converter, &input);
    Ok((key, move || converter.convert(&input)))
}

pub fn is_current_entry(bytes: &[u8]) -> bool {
    decode(bytes).is_some_and(|(_, source)| source == SOURCE.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_raw_keys_exclude_following_archive_bytes() {
        let mut header = [0; 32];
        header[..4].copy_from_slice(b"DXBC");
        header[24..28].copy_from_slice(&32_u32.to_le_bytes());
        let archive = [b"header:".as_slice(), &header, &header, b"tail"].concat();
        let records = sources(&archive);
        assert_eq!(records.len(), 2);
        for source in &records {
            assert_eq!(container_bytes(source).unwrap().as_ref(), header.as_slice());
        }
        assert!(is_standalone(&header));
        assert!(!is_standalone(&archive[7..]));
    }
}
