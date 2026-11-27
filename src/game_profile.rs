//! Optional NVIDIA settings for the pinned Vice-Tay runtime with an 8 GiB card.

const NVIDIA_8GB: &[(&str, &str)] = &[
    ("VICTORY_TEXTURE_NO_WAIT", "1"),
    ("VICTORY_RELAY", "2"),
    ("VICTORY_WIDE_BACK", "1"),
    ("VICTORY_CARD_REHASH_RUNS", "1"),
    ("VICTORY_JOIN_COPIES", "1"),
    ("VICTORY_INDIRECT_WINDOW", "1"),
    ("VICTORY_RELAY_COPY", "1"),
    ("VICTORY_CARD_STEPS", "2"),
    ("VICTORY_TITLE_PRIORITIES", "0"),
    ("VICTORY_SHOW_AFTER", "1"),
    ("VICTORY_AMBIENT", "0.8"),
    ("VICTORY_MAP_THREADS", "1"),
    ("VICTORY_PIPELINE_WORKERS", "3"),
    ("VICTORY_CARD_RESERVE_BUDGETS", "1"),
    ("VICTORY_CARD_BUFFERS_MIN_KB", "64"),
    ("VICTORY_CARD_BUFFERS_MB", "512"),
    ("VICTORY_CARD_WINDOWS_MB", "512"),
    ("VICTORY_TEXTURE_ROOM_PERCENT", "85"),
    ("VICTORY_TEXTURE_MAX_SIZE", "1024"),
    ("VICTORY_THIN", "1"),
    ("VICTORY_JOIN_PARTS", "8"),
    ("VICTORY_UPLOAD_AHEAD", "1"),
    ("VICTORY_INDIRECT_BATCH", "2"),
];

/// Upstream sizes the thin, under and landing pools by logical CPU count.
pub(crate) fn nvidia_8gb(
    logical_cpus: usize,
) -> impl Iterator<Item = (&'static str, &'static str)> {
    let (thin, under, land) = match logical_cpus {
        0..=15 => ("8", "6", "4"),
        16..=23 => ("12", "8", "6"),
        _ => ("12", "8", "8"),
    };
    NVIDIA_8GB.iter().copied().chain([
        ("VICTORY_THIN_THREADS", thin),
        ("VICTORY_UNDER_THREADS", under),
        ("VICTORY_LAND_THREADS", land),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[test]
    fn worker_counts_match_the_upstream_tiers() {
        for (cpus, expected) in [
            (12, ["8", "6", "4"]),
            (15, ["8", "6", "4"]),
            (16, ["12", "8", "6"]),
            (23, ["12", "8", "6"]),
            (24, ["12", "8", "8"]),
        ] {
            let env: BTreeMap<_, _> = nvidia_8gb(cpus).collect();
            assert_eq!(
                [
                    env["VICTORY_THIN_THREADS"],
                    env["VICTORY_UNDER_THREADS"],
                    env["VICTORY_LAND_THREADS"],
                ],
                expected
            );
        }
    }

    #[test]
    fn the_small_card_profile_has_one_value_per_setting() {
        let env: BTreeMap<_, _> = nvidia_8gb(12).collect();
        assert_eq!(env.len(), nvidia_8gb(12).count());
        for budget in ["VICTORY_CARD_WINDOWS_MB", "VICTORY_CARD_BUFFERS_MB"] {
            assert_eq!(env[budget], "512");
        }
        assert_eq!(env["VICTORY_CARD_BUFFERS_MIN_KB"], "64");
        assert_eq!(env["VICTORY_TEXTURE_ROOM_PERCENT"], "85");
        assert_eq!(env["VICTORY_TEXTURE_MAX_SIZE"], "1024");
        assert_eq!(env["VICTORY_AMBIENT"], "0.8");
    }
}
