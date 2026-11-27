mod follow;
mod http;
mod replay;
#[cfg(test)]
mod tests;
mod trace;

use std::{env, io, path::PathBuf, process::ExitCode};

const USAGE: &str = "gta-storage-warm MOUNT [--trace FILE]\ngta-storage-warm --follow SOCKET TRACE [--piece-bytes N]";

fn run() -> io::Result<()> {
    let mut args = env::args_os().skip(1);
    let usage = || io::Error::new(io::ErrorKind::InvalidInput, USAGE);
    let first = args.next().ok_or_else(usage)?;
    if first == "--help" || first == "-h" {
        println!("{USAGE}");
        return Ok(());
    }
    if first == "--follow" {
        let socket = PathBuf::from(args.next().ok_or_else(usage)?);
        let trace = PathBuf::from(args.next().ok_or_else(usage)?);
        let piece_bytes = match args.next() {
            None => None,
            Some(flag) if flag == "--piece-bytes" => {
                let size = args.next().and_then(|s| s.to_str()?.parse::<u64>().ok());
                Some(size.filter(|n| *n > 0).ok_or_else(usage)?)
            }
            _ => return Err(usage()),
        };
        if args.next().is_some() {
            return Err(usage());
        }
        follow::run(&socket, &trace, piece_bytes)
    } else {
        let trace = match args.next() {
            None => None,
            Some(flag) if flag == "--trace" => Some(PathBuf::from(args.next().ok_or_else(usage)?)),
            _ => return Err(usage()),
        };
        if args.next().is_some() {
            return Err(usage());
        }
        replay::run(&PathBuf::from(first), trace.as_deref())
    }
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("{e}");
            ExitCode::FAILURE
        }
    }
}
