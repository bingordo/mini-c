//! Optional external preprocessing. The syntax and semantic crates do not depend on this crate.
//! Commands are invoked directly, never through a shell.
pub mod driver_options;
pub mod source_map;
pub mod preprocessed_tokens;
pub mod token_origins;
pub mod diagnostic_render;
#[cfg(feature = "internal-rcc")]
pub mod internal_rcc;

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

#[derive(Debug, Clone)]
pub struct Config {
    pub executable: OsString,
    pub args: Vec<OsString>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            executable: OsString::from("cc"),
            args: vec![OsString::from("-E")],
        }
    }
}

#[derive(Debug)]
pub enum Error {
    Io(std::io::Error),
    Failed { code: Option<i32>, stderr: String },
    InvalidUtf8(std::string::FromUtf8Error),
    Internal(String),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(e) => write!(f, "cannot execute preprocessor: {e}"),
            Self::Failed { code, stderr } => {
                write!(f, "preprocessor failed (exit {code:?}): {stderr}")
            }
            Self::InvalidUtf8(e) => write!(f, "preprocessor output is not UTF-8: {e}"),
            Self::Internal(e) => write!(f, "internal C preprocessor: {e}"),
        }
    }
}
impl std::error::Error for Error {}

/// Preprocess a file. This is an explicit driver operation, not a parser side effect.
pub fn file(path: &Path, config: &Config) -> Result<String, Error> {
    if config.executable == std::ffi::OsStr::new("internal") {
        #[cfg(feature = "internal-rcc")]
        return internal_rcc::file(path, &config.args).map_err(Error::Internal);
        #[cfg(not(feature = "internal-rcc"))]
        return Err(Error::Internal(
            "internal mode requires building with --features mini-c-preprocess/internal-rcc"
                .to_owned(),
        ));
    }
    // GCC's driver does not accept '--' as a file-option separator. Prefix
    // any relative path beginning with '-' so it cannot be interpreted as a
    // compiler option, without changing its directory for quoted includes.
    let safe_path: PathBuf = if path.is_relative()
        && path.as_os_str().to_string_lossy().starts_with('-')
    {
        Path::new(".").join(path)
    } else {
        path.to_path_buf()
    };
    let output = Command::new(&config.executable)
        .args(&config.args)
        .arg(&safe_path)
        .stdin(Stdio::null())
        .output()
        .map_err(Error::Io)?;
    if !output.status.success() {
        return Err(Error::Failed {
            code: output.status.code(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        });
    }
    // GCC-compatible input charset, matching the internal preprocessor:
    // external CPP output (for example GCC -E passing a legacy-encoded
    // literal byte through) decodes with the same byte-preserving escape
    // policy instead of rejecting non-UTF-8 output.
    Ok(mini_c_syntax::source_charset::decode_source_bytes(&output.stdout).into_owned())
}

/// Request original token spellings when the selected preprocessor supports them.
pub fn file_with_origins(path: &Path, config: &Config) -> Result<(String, token_origins::TokenOrigins), Error> {
    #[cfg(feature = "internal-rcc")]
    if config.executable == std::ffi::OsStr::new("internal") {
        return internal_rcc::file_with_origins(path, &config.args).map_err(Error::Internal);
    }
    file(path, config).map(|text| (text, token_origins::TokenOrigins::default()))
}

/// Collect source warning policy from internal CPP events or directive lines
/// preserved in external preprocessor output.
pub fn file_with_warning_policy(path: &Path, config: &Config)
    -> Result<(String, token_origins::TokenOrigins, mini_c_syntax::diag::SourceWarningPolicy), Error>
{
    #[cfg(feature = "internal-rcc")]
    if config.executable == std::ffi::OsStr::new("internal") {
        return internal_rcc::file_with_warning_policy(path, &config.args).map_err(Error::Internal);
    }
    file_with_origins(path, config).map(|(text, origins)| {
        let policy = mini_c_syntax::diag::SourceWarningPolicy::from_preprocessed(&text);
        (text, origins, policy)
    })
}

/// For already-preprocessed input, bypass all subprocesses and preserve the bytes.
pub fn already_preprocessed(source: &str) -> &str {
    source
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn bypass_preserves_input() {
        assert_eq!(
            already_preprocessed("# 1 \"a.c\"\nint x;"),
            "# 1 \"a.c\"\nint x;"
        );
    }
    #[test]
    fn preprocessing_includes_macros_and_conditional_code() {
        use std::time::{SystemTime, UNIX_EPOCH};
        let nonce = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("mini c preprocess {} {nonce}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let header = dir.join("header with spaces.h");
        let input = dir.join("source with spaces.c");
        std::fs::write(&header, "#define VALUE 17\n").unwrap();
        std::fs::write(&input, "#include \"header with spaces.h\"\n#if VALUE == 17\nint result = VALUE;\n#endif\n").unwrap();
        let result = file(&input, &Config::default());
        let _ = std::fs::remove_dir_all(&dir);
        let output = match result {
            Err(Error::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => return,
            other => other.unwrap(),
        };
        assert!(output.contains("int result = 17;"), "{output}");
        let map = source_map::SourceMap::from_preprocessed(&output, input.to_str().unwrap());
        let origin = map.origin(output.find("int result").unwrap());
        assert_eq!(origin.line, 3);
        assert!(origin.file.ends_with("source with spaces.c"));
        let mut parser = mini_c_syntax::parser::Parser::new(&output);
        use mini_c_syntax::stream::ItemSource;
        assert!(parser.next_item().unwrap().is_some());
        assert!(parser.next_item().unwrap().is_none());
    }

    #[test]
    fn preprocessing_reports_nonzero_exit_and_stderr() {
        use std::time::{SystemTime, UNIX_EPOCH};
        let nonce = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let path = std::env::temp_dir().join(format!("mini-c-missing-{}-{nonce}.c", std::process::id()));
        std::fs::write(&path, "#error mini_c_expected_failure\n").unwrap();
        let result = file(&path, &Config::default());
        let _ = std::fs::remove_file(&path);
        match result {
            Err(Error::Failed { code, stderr }) => {
                assert_ne!(code, Some(0));
                assert!(stderr.contains("mini_c_expected_failure"), "{stderr}");
            }
            Err(Error::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => {},
            other => panic!("expected failed preprocessing, got {other:?}"),
        }
    }

    #[test]
    fn dangerous_input_filename_is_not_a_driver_option() {
        let nonce = format!("{}-{}", std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
                .unwrap().as_nanos());
        let dir = std::env::temp_dir().join(format!("mini-c-hyphen-input-{nonce}"));
        std::fs::create_dir_all(&dir).unwrap();
        // GCC treats a leading - as an option unless it is prefixed "./".
        // Use a path relative to the current directory for the real call
        // (no process-global chdir or test-thread interference).
        let path = dir.join("-E.c");
        std::fs::write(&path, "int value=17;\n").unwrap();
        let output = file(&path, &Config::default());
        let _ = std::fs::remove_dir_all(&dir);
        let result = match output {
            Err(Error::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => return,
            other => other.unwrap(),
        };
        assert!(result.contains("int value=17;"), "{result}");
    }

    #[test]
    fn gcc_and_clang_expand_same_supported_macro_fixture() {
        use std::time::{SystemTime, UNIX_EPOCH};
        let nonce = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("mini-c-cpp-compare-{}-{nonce}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let header = dir.join("config.h");
        let input = dir.join("unit.c");
        std::fs::write(&header, "#define HEADER_VALUE 23\n").unwrap();
        std::fs::write(&input, "#include \"config.h\"\n#if defined(EXTRA) && LOCAL == 17 && !defined(OLD)\nint result = HEADER_VALUE+LOCAL;\n#else\n#error wrong_macro_state\n#endif\n").unwrap();
        let args = vec![
            OsString::from("-E"),
            OsString::from(format!("-I{}", dir.display())),
            OsString::from("-DEXTRA=1"),
            OsString::from("-DLOCAL=17"),
            OsString::from("-DOLD=1"),
            OsString::from("-UOLD"),
        ];
        let gcc = file(&input, &Config {
            executable: OsString::from("cc"), args: args.clone(),
        });
        let clang = file(&input, &Config {
            executable: OsString::from("clang"), args,
        });
        let _ = std::fs::remove_dir_all(dir);
        let gcc = match gcc {
            Err(Error::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => return,
            other => other.unwrap(),
        };
        let clang = match clang {
            Err(Error::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => return,
            other => other.unwrap(),
        };
        use mini_c_syntax::lexer::scan;
        let gcc_tokens: Vec<_> = scan(&gcc).unwrap().iter().map(|t| t.text).collect();
        let clang_tokens: Vec<_> = scan(&clang).unwrap().iter().map(|t| t.text).collect();
        assert_eq!(gcc_tokens, clang_tokens);
        assert_eq!(gcc_tokens, ["int", "result", "=", "23", "+", "17", ";"]);
    }

    #[test]
    fn macro_value_metacharacters_are_not_executed_by_a_shell() {
        use std::time::{SystemTime, UNIX_EPOCH};
        let nonce = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("mini-c-cpp-no-shell-{}-{nonce}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("test.c");
        let marker = dir.join("unexpected-shell-execution");
        std::fs::write(&src, "int value = VALUE;\n").unwrap();
        let macro_arg = format!("-DVALUE=17;touch {}", marker.display());
        let output = file(&src, &Config {
            executable: OsString::from("cc"),
            args: vec![OsString::from("-E"), OsString::from(macro_arg)],
        });
        let unexpected = marker.exists();
        let _ = std::fs::remove_dir_all(dir);
        assert!(!unexpected, "preprocessor arguments must never be shell-evaluated");
        // GCC may reject the malformed macro or expand its literal text,
        // but cannot run a shell command from that option.
        assert!(output.is_ok() || matches!(output, Err(Error::Failed { .. })));
    }

    #[test]
    fn missing_executable_is_an_error() {
        let config = Config {
            executable: OsString::from("mini-c-preprocessor-does-not-exist-982734"),
            args: vec![],
        };
        assert!(matches!(file(Path::new("x.c"), &config), Err(Error::Io(_))));
    }
}
