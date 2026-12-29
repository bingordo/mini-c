//! Minimal process boundary for the upstream preprocessing-only corpus.
/// Exit 1 denotes a preprocessing diagnostic; exit 2 denotes a harness failure.
use std::{ffi::OsString, io::{self, Read}, path::Path, process::ExitCode};

fn main() -> ExitCode {
    let mut args = std::env::args_os().skip(1);
    let Some(mode) = args.next() else { return ExitCode::from(2); };
    if mode == "--tokens" {
        let mut text = String::new();
        if let Err(error) = io::stdin().read_to_string(&mut text) {
            eprintln!("{error}");
            return ExitCode::from(2);
        }
        match mini_c_syntax::lexer::scan(&text) {
            Ok(tokens) => {
                for token in tokens {
                    println!("{:?}", token.text);
                }
                ExitCode::SUCCESS
            }
            Err(error) => {
                eprintln!("{error:?}");
                ExitCode::from(2)
            }
        }
    } else if mode == "--preprocess" {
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
    } else {
        ExitCode::from(2)
    }
}
