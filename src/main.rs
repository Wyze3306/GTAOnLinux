mod audio;
mod display;
mod launch;
mod measure;
mod paths;
mod storage_wait;

use std::{env, path::Path, process::ExitCode};

const HELP: &str = "\
gtaonlinux bind
gtaonlinux play [--series-s] [--headless] [--auto-start] [--wait-for-storage]
gtaonlinux snapshot <running-session-directory>
gtaonlinux measure <frametime.csv> <first-present> <last-present>

Configure the game, runtime and cache in ~/.config/gtaonlinux/paths.conf.
Set GTAONLINUX_CONFIG to select a different configuration file.
The inclusive present numbers start at 1 and must span whole capture intervals.";

fn cli() -> Result<(), String> {
    let args: Vec<_> = env::args_os().skip(1).collect();
    match args.first().and_then(|arg| arg.to_str()) {
        None | Some("--help" | "-h") => println!("{HELP}"),
        Some("snapshot") if args.len() == 2 => {
            println!("{}", display::snapshot(Path::new(&args[1]))?.display());
        }
        Some("measure") if args.len() == 4 => {
            let number = |i: usize| {
                args[i]
                    .to_str()
                    .and_then(|s| s.parse::<u64>().ok())
                    .ok_or_else(|| "Present numbers must be unsigned integers.".to_owned())
            };
            println!(
                "{}",
                measure::measure(Path::new(&args[1]), number(2)?, number(3)?)?
            );
        }
        Some("bind") if args.len() == 1 => launch::run(launch::Mode::Bind)?,
        Some("play") => {
            let mut headless = false;
            let mut auto_start = false;
            let mut series_s = false;
            let mut wait_for_storage = false;
            for arg in &args[1..] {
                match arg.to_str() {
                    Some("--headless") if !headless => headless = true,
                    Some("--auto-start") if !auto_start => auto_start = true,
                    Some("--series-s") if !series_s => series_s = true,
                    Some("--wait-for-storage") if !wait_for_storage => wait_for_storage = true,
                    _ => return Err(format!("Unexpected play option {arg:?}.\n{HELP}")),
                }
            }
            launch::run(launch::Mode::Play {
                headless,
                auto_start,
                series_s,
                wait_for_storage,
            })?;
        }
        _ => return Err(HELP.into()),
    }
    Ok(())
}

fn main() -> ExitCode {
    match cli() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}
