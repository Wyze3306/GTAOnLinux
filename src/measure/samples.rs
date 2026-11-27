use std::io::BufRead;

/// A sample-enabled runtime writes its first timestamp batch immediately after
/// its first summary. A very short orderly session can consist of one tail.
pub(super) fn detected(reader: &mut impl BufRead) -> Result<bool, String> {
    let mut saw_summary = false;
    for line in reader.lines() {
        let line = line.map_err(|error| error.to_string())?;
        if line.starts_with("# present_us,") || line.starts_with("# present_end,") {
            return Ok(true);
        }
        if line.as_bytes().first().is_some_and(u8::is_ascii_digit) {
            if saw_summary {
                break;
            }
            saw_summary = true;
        }
    }
    Ok(false)
}

#[derive(Default)]
struct Capture {
    last: u64,
    last_time: Option<u64>,
    summary_due: Option<u64>,
    tail: bool,
    ended: bool,
    header: bool,
}

#[derive(Default)]
struct Stats {
    gaps: Vec<u64>,
    above: [usize; 4],
}

const LIMITS_US: [u64; 4] = [16_666, 33_333, 50_000, 100_000];

fn integer(s: &str) -> Result<u64, String> {
    s.parse().map_err(|_| format!("Invalid integer {s:?}"))
}

fn sample_range(
    mut reader: impl BufRead,
    first: u64,
    last: u64,
) -> Result<(Capture, Stats), String> {
    if first == 0 || last <= first {
        return Err("Select at least two consecutive successful presents, starting at 1.".into());
    }
    let mut capture = Capture::default();
    let mut stats = Stats::default();
    let mut line = String::new();
    loop {
        line.clear();
        if reader.read_line(&mut line).map_err(|e| e.to_string())? == 0 || !line.ends_with('\n') {
            break; // A live writer may have only written part of the final line.
        }
        let line = line.trim_end();
        if let Some(group) = line.strip_prefix("# present_us,") {
            if !capture.header || capture.ended || capture.tail {
                return Err("Unexpected present batch.".into());
            }
            let mut values = group.split(',');
            let kind = values.next().unwrap_or_default();
            let start = integer(values.next().ok_or("Missing first present")?)?;
            if start
                != capture
                    .last
                    .checked_add(1)
                    .ok_or("Present count overflow")?
            {
                return Err(format!("Missing or repeated present before {start}."));
            }
            let before = capture.last;
            for v in values {
                let t = integer(v)?;
                let id = capture
                    .last
                    .checked_add(1)
                    .ok_or("Present count overflow")?;
                if let Some(prev) = capture.last_time {
                    let difference = t.checked_sub(prev).ok_or("Present time moved backward")?;
                    if first < id && id <= last {
                        stats.gaps.push(difference);
                        for (limit, n) in LIMITS_US.iter().zip(&mut stats.above) {
                            *n += usize::from(difference > *limit);
                        }
                    }
                } else if t != 0 {
                    return Err("The first present must set the clock origin to zero.".into());
                }
                capture.last_time = Some(t);
                capture.last = id;
            }
            let n = capture.last - before;
            if n == 0 {
                return Err("Empty present batch.".into());
            }
            match kind {
                "full" if capture.summary_due == Some(n) => capture.summary_due = None,
                "tail" if capture.summary_due.is_none() => {
                    capture.tail = true;
                }
                _ => return Err("Present batch does not match its CSV summary.".into()),
            }
        } else if let Some(n) = line.strip_prefix("# present_end,") {
            if !capture.header
                || capture.ended
                || capture.summary_due.is_some()
                || integer(n)? != capture.last
            {
                return Err("Invalid end of present stream.".into());
            }
            capture.ended = true;
        } else if line.is_empty() || line.starts_with('#') {
            continue;
        } else if !capture.header {
            if line != super::HEADER {
                return Err("Expected the VIctory frametime.csv header.".into());
            }
            capture.header = true;
        } else {
            if capture.summary_due.is_some() || capture.ended || capture.tail {
                return Err("Missing samples for a CSV summary.".into());
            }
            if line.split(',').count() != super::HEADER.split(',').count() {
                return Err("Incomplete CSV summary before present timestamps.".into());
            }
            let n = line
                .split(',')
                .nth(2)
                .and_then(|s| s.strip_suffix(".000"))
                .ok_or("Invalid summary count")?;
            let n = integer(n)?;
            if n == 0 {
                return Err("Empty CSV summary.".into());
            }
            capture.summary_due = Some(n);
        }
    }
    if capture.last < last {
        return Err(format!(
            "Only {} complete sample records are available.",
            capture.last
        ));
    }
    Ok((capture, stats))
}

fn nearest(sorted: &[u64], percent: usize) -> u64 {
    sorted[(sorted.len().saturating_mul(percent)).div_ceil(100) - 1]
}

pub(super) fn measure(reader: impl BufRead, first: u64, last: u64) -> Result<String, String> {
    let (capture, mut stats) = sample_range(reader, first, last)?;
    stats.gaps.sort_unstable();
    let duration: u128 = stats.gaps.iter().map(|&us| u128::from(us)).sum();
    if duration == 0 {
        return Err("The selected presents span no measurable time.".into());
    }
    let seconds = duration as f64 / 1_000_000.0;
    let rate = stats.gaps.len() as f64 / seconds;
    let millis = |percent| nearest(&stats.gaps, percent) as f64 / 1000.0;
    Ok(format!(
        "Successful presents {first} through {last} ({} inter-present intervals)\n\
         Capture duration {seconds:.6} s (monotonic present timestamps)\n\
         Mean presentation rate {rate:.3} FPS\n\
         Per-frame times in ms (p50 {:.3}, p95 {:.3}, p99 {:.3}, maximum {:.3})\n\
         {} intervals over 1/60 s, {} over 1/30 s, {} over 50 ms, {} over 100 ms\n\
         {} verified timestamps. Orderly session end recorded = {}.\n\
         Verify visible gameplay and input response against the capture for this range.",
        stats.gaps.len(),
        millis(50),
        millis(95),
        millis(99),
        millis(100),
        stats.above[0],
        stats.above[1],
        stats.above[2],
        stats.above[3],
        capture.last,
        capture.ended,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    fn start() -> String {
        let header = super::super::HEADER;
        let mut fields = vec!["0.000"; header.split(',').count()];
        fields[..3].copy_from_slice(&["10", "80", "3.000"]);
        format!(
            "{header}\n{}\n# present_us,full,1,0,10000,120000\n",
            fields.join(",")
        )
    }
    fn read(s: &str, lo: u64, hi: u64) -> Result<(Capture, Stats), String> {
        sample_range(s.as_bytes(), lo, hi)
    }
    #[test]
    fn range_excludes_time_before_its_first_present() {
        let s = format!("{}# present_us,tail,4,132000\n# present_end,4\n", start());
        let (stream, stats) = read(&s, 3, 4).unwrap();
        assert!(stream.ended);
        assert_eq!(stats.gaps, [12000]);
        assert_eq!(stream.last, 4);
    }
    #[test]
    fn explicit_gaps_and_summary_disagreement_are_refused() {
        assert!(read(&start().replace("full,1", "full,2"), 1, 2).is_err());
        assert!(read(&start().replace("3.000", "2.000"), 1, 2).is_err());
        assert!(read(&start().replace("120000", "1"), 1, 2).is_err());
    }
    #[test]
    fn interrupted_tail_is_not_counted() {
        let s = format!("{}# present_us,tail,4,130000", start());
        assert_eq!(read(&s, 1, 3).unwrap().0.last, 3);
        assert!(read(&s, 1, 4).is_err());
        assert!(!read(&s, 1, 3).unwrap().0.ended);
    }
}
