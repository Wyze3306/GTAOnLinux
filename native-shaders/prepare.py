"""Stage the pinned VIctory sources and native front end outside both repositories."""

import json
import sys
from pathlib import Path


def between(source, first, following):
    if source.count(first) != 1:
        raise ValueError(f"upstream start marker changed: {first}")
    start = source.index(first)
    return source[start:source.index(following, start)]


def replace_once(source, before, after):
    if source.count(before) != 1:
        raise ValueError(f"upstream adapter anchor changed: {before}")
    return source.replace(before, after)


def write(path, content):
    if not path.exists() or path.read_bytes() != content:
        path.write_bytes(content)


def main(upstream, work):
    here = Path(__file__).resolve().parent
    work.mkdir(parents=True, exist_ok=True)
    (work / "src").mkdir(exist_ok=True)
    for file in (here / "src").glob("*.rs"):
        write(work / "src" / file.name, file.read_bytes())

    manifest = (here / "Cargo.toml.in").read_text()
    manifest = manifest.replace("@UPSTREAM@", json.dumps(str(upstream), ensure_ascii=False)[1:-1])
    write(work / "Cargo.toml", manifest.encode())
    write(work / "Cargo.lock", (here / "Cargo.lock").read_bytes())

    gpu = upstream / "crates/victory-gpu"
    fingerprint = (gpu / "build.rs").read_text()
    # Cargo would otherwise fingerprint this front end. Keep the official hash
    # implementation, path sorting, file list, and line-ending normalization.
    fingerprint = replace_once(fingerprint, '"CARGO_MANIFEST_DIR"', '"VICTORY_GPU_DIRECTORY"')
    write(work / "build.rs", fingerprint.encode())

    scanner = (upstream / "apps/victory/src/shader.rs").read_text()
    write(work / "src/scanner_upstream.rs", between(
        scanner, "pub(crate) const MAX_FILE:", "#[derive(Default)]"
    ).encode())
    gpu_cache = (gpu / "src/shader_cache.rs").read_text()
    settings = between(gpu_cache, "fn build() ->", "/// What tells one set")
    # This CPU process already has a verified measurement of the last view slot.
    settings = replace_once(settings, "crate::descriptor::host::probe_view_limit();",
                            'assert_ne!(victory_shader::emit::view_heap_limit(), 0);')
    parts = [
        between(gpu_cache, "const FORMAT:", "use victory_pipeline"),
        between(gpu_cache, "const SOURCE:", "/// Whether a run translates"),
        settings,
        between(gpu_cache, "struct Translate<'", "/// `refresh`:"),
        between(gpu_cache, "const MAGIC:", "#[cfg(test)]"),
    ]
    write(work / "src/cache_upstream.rs", "\n".join(parts).encode())


if __name__ == "__main__":
    main(Path(sys.argv[1]).resolve(strict=True), Path(sys.argv[2]))
