use std::fs::File;
use std::io::{BufRead, BufReader, Seek};
use std::path::Path;

mod samples;

// AnyXboxX a4453083ad, third_party/victory/crates/victory-gpu/src/frametime.rs.
const HEADER: &str = concat!(
    "t_ms,frame,frames,fps,ms_per_frame,frame_ms_max,frame_ms_avg,",
    "cpu_prepare_ms,gpu_ms,gpu_pct,copies_ms,copies_mb,textures_ms,textures_mb,",
    "copyback_ms,copyback_mb,draws,dropped,making,indirect,heap_passes,heap_ms,",
    "texture_refresh_ms,card_passes,card_compares,card_sent_mb,card_ranges,",
    "card_pieces,card_fetched,card_fetched_mb,card_waits,card_wait_ms,",
    "twins_into_depth,twins_into_colour,depth_planes,ram_mb,cpu_pct"
);

/// Measures complete capture intervals. The inclusive bounds count successful
/// presents from one. The CSV's `frame` token counts frames begun by the title.
pub fn measure(path: &Path, first_frame: u64, last_frame: u64) -> Result<String, String> {
    let file =
        File::open(path).map_err(|error| format!("Could not open {} ({error})", path.display()))?;
    let mut reader = BufReader::new(file);
    let sampled = samples::detected(&mut reader)?;
    reader.rewind().map_err(|error| error.to_string())?;
    if sampled {
        samples::measure(reader, first_frame, last_frame)
    } else {
        summarize(reader, first_frame, last_frame)
    }
}

// The writer rounds times to three decimal places in milliseconds.
fn microseconds(value: &str) -> Option<u64> {
    let (whole, fraction) = value.split_once('.')?;
    if fraction.len() != 3 || !fraction.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    whole
        .parse::<u64>()
        .ok()?
        .checked_mul(1000)?
        .checked_add(fraction.parse().ok()?)
}

fn summarize(mut reader: impl BufRead, first: u64, last: u64) -> Result<String, String> {
    if first == 0 || last < first {
        return Err(
            "Use an inclusive present range starting at 1 with the end at or after the start."
                .into(),
        );
    }
    let column_count = HEADER.split(',').count();
    let mut has_header = false;
    let mut line_number = 0;
    let mut line = String::new();
    let mut previous = None;
    let mut captured = 0_u64;
    let mut selected_rows = 0_u64;
    let mut duration_us = 0_u128;
    let mut worst_us = 0_u64;

    loop {
        line.clear();
        if reader
            .read_line(&mut line)
            .map_err(|error| format!("Could not read the capture ({error})"))?
            == 0
        {
            break;
        }
        line_number += 1;
        // The writer flushes a newline after each complete record.
        if !line.ends_with('\n') {
            return Err(format!("Incomplete CSV record on line {line_number}."));
        }
        let record = line.trim_end_matches(['\n', '\r']);
        if record.is_empty() || (!has_header && record.starts_with('#')) {
            continue;
        }
        if !has_header {
            if record != HEADER {
                return Err(format!(
                    "Expected the VIctory frametime.csv header on line {line_number}."
                ));
            }
            has_header = true;
            continue;
        }

        let fields: Vec<_> = record.split(',').collect();
        let invalid = |field: &str| format!("Invalid {field} on line {line_number}.");
        if fields.len() != column_count {
            return Err(invalid("number of columns"));
        }
        let time = fields[0].parse::<u128>().map_err(|_| invalid("t_ms"))?;
        let token = fields[1]
            .parse::<u64>()
            .map_err(|_| invalid("frame token"))?;
        if previous.is_some_and(|(last_time, last_token)| {
            time < last_time || token < last_token || (time, token) == (last_time, last_token)
        }) {
            return Err(format!(
                "Duplicate or out-of-order summary on line {line_number}."
            ));
        }
        previous = Some((time, token));
        let count = fields[2]
            .strip_suffix(".000")
            .and_then(|n| n.parse::<u32>().ok())
            .filter(|n| *n > 0)
            .ok_or_else(|| invalid("frame count"))?;
        let per_frame_us = microseconds(fields[4])
            .filter(|us| *us > 0)
            .ok_or_else(|| invalid("ms_per_frame"))?;
        let max_us = microseconds(fields[5]).ok_or_else(|| invalid("frame_ms_max"))?;
        let end = captured
            .checked_add(u64::from(count))
            .ok_or_else(|| invalid("total present count"))?;
        let start = captured + 1;
        captured = end;
        if end < first || start > last {
            continue;
        }
        if start < first || end > last {
            return Err(format!(
                "The requested range cuts the summary covering presents {start} through {end}. Choose complete summaries."
            ));
        }
        // ms_per_frame comes from a monotonic clock. t_ms is the wall-clock
        // time at which the logging thread wrote a row.
        duration_us += u128::from(per_frame_us) * u128::from(count);
        worst_us = worst_us.max(max_us);
        selected_rows += 1;
    }
    if !has_header {
        return Err("Missing VIctory frametime.csv header.".into());
    }
    if last > captured {
        return Err(format!(
            "The capture contains {captured} successful presents. The requested range ends at {last}."
        ));
    }
    let count = last - first + 1;
    let seconds = duration_us as f64 / 1_000_000.0;
    let fps = count as f64 / seconds;
    let worst = if worst_us == 0 {
        "unavailable (no positive inter-present interval reported)".into()
    } else {
        format!("{:.3} ms", worst_us as f64 / 1000.0)
    };
    Ok(format!(
        "Successful presents {first} through {last} ({count} frames in {selected_rows} complete intervals)\n\
         Capture duration {seconds:.6} s (from rounded interval timings)\n\
         Mean presentation rate {fps:.3} FPS\n\
         Largest inter-present time reported in the selected rows {worst}\n\
         Per-frame p99 unavailable. The CSV stores only interval summaries.\n\
         Verify visible gameplay and input response against the capture for this range."
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(time: u32, token: u32, count: &str, fps: &str, ms: &str, max: &str) -> String {
        let mut fields = vec!["0.000".to_owned(); HEADER.split(',').count()];
        fields[..7].clone_from_slice(&[
            time.to_string(),
            token.to_string(),
            count.into(),
            fps.into(),
            ms.into(),
            max.into(),
            ms.into(),
        ]);
        fields.last_mut().unwrap().clear(); // The upstream CPU percentage is optional.
        fields.join(",")
    }

    fn capture(rows: &[String]) -> String {
        format!(
            "# victory frametime dump\r\n{HEADER}\r\n{}\r\n",
            rows.join("\r\n")
        )
    }

    #[test]
    fn weights_actual_present_counts_and_durations_in_the_selected_rows() {
        let csv = capture(&[
            row(1000, 8, "10.000", "10.000", "100.000", "900.000"),
            row(2000, 80, "50.000", "50.000", "20.000", "31.350"),
            row(5000, 80, "3.000", "1.000", "1000.000", "1200.125"),
        ]);
        let report = summarize(csv.as_bytes(), 11, 63).unwrap();
        for value in [
            "53 frames in 2 complete intervals",
            "4.000000 s",
            "13.250 FPS",
            "1200.125 ms",
            "Per-frame p99 unavailable",
        ] {
            assert!(report.contains(value), "{report}");
        }
        for (first, last) in [(0, 1), (63, 62), (12, 63), (11, 62), (11, 64)] {
            assert!(summarize(csv.as_bytes(), first, last).is_err());
        }
    }

    #[test]
    fn rejects_duplicate_out_of_order_and_incomplete_records() {
        let first = row(1000, 60, "60.000", "60.000", "16.667", "20.000");
        for (time, token) in [(1000, 60), (999, 61), (2000, 59)] {
            let csv = capture(&[
                first.clone(),
                row(time, token, "60.000", "60.000", "16.667", "20.000"),
            ]);
            assert!(
                summarize(csv.as_bytes(), 1, 120)
                    .unwrap_err()
                    .contains("out-of-order")
            );
        }
        let csv = capture(&[first]);
        assert!(
            summarize(csv.trim_end().as_bytes(), 1, 60)
                .unwrap_err()
                .contains("Incomplete")
        );
    }

    #[test]
    fn rejects_invalid_counts_and_times_and_preserves_missing_maximum() {
        for (count, ms, max) in [
            ("2.500", "500.000", "510.000"),
            ("2.000", "NaN", "510.000"),
            ("2.000", "500.000", "-1.000"),
        ] {
            let csv = capture(&[row(1000, 2, count, "2.000", ms, max)]);
            assert!(summarize(csv.as_bytes(), 1, 2).is_err());
        }
        let csv = capture(&[row(1000, 1, "1.000", "1.000", "1000.000", "0.000")]);
        assert!(
            summarize(csv.as_bytes(), 1, 1)
                .unwrap()
                .contains("no positive inter-present interval reported")
        );
    }
}
