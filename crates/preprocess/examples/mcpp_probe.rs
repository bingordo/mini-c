//! Minimal process boundary for the upstream preprocessing-only corpus.
/// Exit 1 denotes a preprocessing diagnostic; exit 2 denotes a harness failure.
use std::{ffi::OsString, path::Path, process::ExitCode, time::Instant};

fn main() -> ExitCode {
    let mut args = std::env::args_os().skip(1);
    let Some(mode) = args.next() else { return ExitCode::from(2); };
    if mode == "--preprocess" {
        let Some(path) = args.next() else { return ExitCode::from(2); };
        let flags: Vec<OsString> = args.collect();
        match mini_c_preprocess::internal_rcc::file(Path::new(&path), &flags) {
            Ok(output) => {
                print!("{output}");
                ExitCode::SUCCESS
            }
            Err(error) => {
                eprintln!("{error}");
                ExitCode::from(1)
            }
        }
    } else if mode == "--stream-count" {
        let Some(path) = args.next() else { return ExitCode::from(2); };
        let flags: Vec<OsString> = args.collect();
        let start = Instant::now();
        let Ok(stream) = mini_c_preprocess::internal_rcc::stream::start(Path::new(&path), &flags)
            .map_err(|error| eprintln!("{error}")) else { return ExitCode::from(2); };
        let mut count = 0u64;
        let mut first_token_us = None;
        for token in stream {
            if let Err(error) = token {
                eprintln!("{error}");
                return ExitCode::from(1);
            }
            first_token_us.get_or_insert_with(|| start.elapsed().as_micros());
            count += 1;
        }
        let first = first_token_us.map_or_else(|| "null".to_owned(), |n| n.to_string());
        println!("{{\"tokens\":{count},\"first_token_us\":{first},\"elapsed_us\":{}}}",
            start.elapsed().as_micros());
        ExitCode::SUCCESS
    } else {
        ExitCode::from(2)
    }
}
