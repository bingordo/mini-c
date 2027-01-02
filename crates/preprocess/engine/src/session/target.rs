//! Target triples and target-dependent C ABI facts.
//!
//! Preprocessor target metadata, formerly the standalone rcc_target crate.
//! Kept with the session that owns the target configuration.

/// Target triple (LLVM/Clang spelling).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct TargetTriple(pub String);

impl TargetTriple {
    /// Build a target triple from a raw string.
    #[must_use]
    pub fn new(raw: impl Into<String>) -> Self {
        Self(raw.into())
    }

    /// Return the raw triple string.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for TargetTriple {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<&str> for TargetTriple {
    fn from(value: &str) -> Self {
        Self::new(value)
    }
}

impl From<String> for TargetTriple {
    fn from(value: String) -> Self {
        Self::new(value)
    }
}

pub use mini_c_syntax::target::DataModel;

/// Target byte order.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub enum Endianness {
    /// Least-significant byte first.
    Little,
    /// Most-significant byte first.
    Big,
}

/// Target architecture.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub enum Arch {
    /// x86-64 / AMD64.
    X86_64,
    /// AArch64.
    Aarch64,
    /// 32-bit x86.
    I386,
    /// 64-bit RISC-V integer ISA profile.
    RiscV64(RiscVIsa),
    /// 32-bit WebAssembly.
    Wasm32,
}

/// Supported freestanding RV64 ISA profiles.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub enum RiscVIsa {
    /// Base RV64 integer instruction set.
    I,
    /// Base integer ISA with multiplication only.
    IZmmul,
    /// Base integer ISA with multiplication and division.
    IM,
    /// Base integer ISA with address-generation instructions.
    IZba,
}

/// Target operating system.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub enum Os {
    /// Linux.
    Linux,
    /// Apple Darwin / macOS.
    Darwin,
    /// Microsoft Windows.
    Windows,
    /// Bare-metal or unknown OS.
    None,
}

/// Target ABI/environment component.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub enum Environment {
    /// GNU userspace ABI.
    Gnu,
    /// Microsoft Visual C++ ABI.
    Msvc,
    /// No specific environment component.
    Unknown,
}

/// Target facts used by preprocessing and include lookup.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TargetInfo {
    /// Normalized LLVM target triple.
    pub triple: TargetTriple,
    /// Target architecture.
    pub arch: Arch,
    /// Target operating system.
    pub os: Os,
    /// Target environment / ABI component.
    pub env: Environment,
    /// C data model.
    pub data_model: DataModel,
    /// Target byte order.
    pub endianness: Endianness,
}

/// Error returned by target triple parsing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TargetError {
    triple: String,
    reason: &'static str,
}

impl TargetError {
    fn new(triple: &str, reason: &'static str) -> Self {
        Self { triple: triple.to_owned(), reason }
    }
}

impl std::fmt::Display for TargetError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "unsupported target triple `{}`: {}", self.triple, self.reason)
    }
}

impl std::error::Error for TargetError {}

impl TargetInfo {
    /// Default Mini-C preprocessing target: Linux x86-64 SysV / LP64.
    #[must_use]
    pub fn baseline() -> Self {
        Self::new("x86_64-unknown-linux-gnu", Arch::X86_64, Os::Linux, Environment::Gnu, DataModel::Lp64)
    }

    /// Construct target info from a target triple.
    pub fn from_triple(triple: &TargetTriple) -> Result<Self, TargetError> {
        let parsed = ParsedTriple::parse(triple.as_str())?;
        let (env, model) = match (parsed.arch, parsed.os, parsed.env) {
            (Arch::X86_64 | Arch::Aarch64, Os::Linux, Environment::Gnu | Environment::Unknown) =>
                (Environment::Gnu, DataModel::Lp64),
            (Arch::X86_64, Os::Darwin, Environment::Unknown) =>
                (Environment::Unknown, DataModel::Lp64),
            (Arch::X86_64, Os::Windows, Environment::Msvc) =>
                (Environment::Msvc, DataModel::Llp64),
            (Arch::RiscV64(_), Os::None, Environment::Unknown) =>
                (Environment::Unknown, DataModel::Lp64),
            (Arch::Wasm32, Os::None, Environment::Unknown) =>
                (Environment::Unknown, DataModel::Ilp32),
            _ => return Err(TargetError::new(triple.as_str(), "combination is not supported yet")),
        };
        Ok(Self::new(triple.as_str(), parsed.arch, parsed.os, env, model))
    }

    /// Select a supported Mini-C driver target by its established spelling.
    pub fn from_driver_name(name: &str) -> Result<Self, TargetError> {
        let triple = match name {
            "x86_64" | "aarch64" => format!("{name}-unknown-linux-gnu"),
            "rv64i" | "rv64izmmul" | "rv64im" | "rv64izba" => format!("{name}-unknown-none"),
            "wasm32" => "wasm32-unknown-unknown".into(),
            _ => return Err(TargetError::new(name, "unsupported Mini-C preprocessing target")),
        };
        Self::from_triple(&TargetTriple::new(triple))
    }

    /// Construct target info for the host compiler process.
    #[must_use]
    pub fn host() -> Self {
        Self::from_triple(&TargetTriple::new(host_triple())).unwrap_or_else(|_| Self::baseline())
    }

    fn new(triple: &str, arch: Arch, os: Os, env: Environment, data_model: DataModel) -> Self {
        Self {
            triple: TargetTriple::new(triple),
            arch,
            os,
            env,
            data_model,
            endianness: Endianness::Little,
        }
    }
}

struct ParsedTriple {
    arch: Arch,
    os: Os,
    env: Environment,
}

impl ParsedTriple {
    fn parse(raw: &str) -> Result<Self, TargetError> {
        let parts = raw.split('-').filter(|part| !part.is_empty()).collect::<Vec<_>>();
        if parts.len() < 2 {
            return Err(TargetError::new(raw, "expected at least arch-os"));
        }
        let arch = parse_arch(parts[0]).ok_or_else(|| TargetError::new(raw, "unknown arch"))?;
        let (os_part, env_part) = match parts.as_slice() {
            [_, os] => (*os, None),
            [_, maybe_vendor, maybe_os] if parse_os(maybe_vendor).is_some() => {
                (*maybe_vendor, Some(*maybe_os))
            }
            [_, _, os] => (*os, None),
            [_, _, os, env, ..] => (*os, Some(*env)),
            _ => return Err(TargetError::new(raw, "malformed triple")),
        };
        let os = parse_os(os_part).ok_or_else(|| TargetError::new(raw, "unknown os"))?;
        let env = env_part.and_then(parse_env).unwrap_or(Environment::Unknown);
        Ok(Self { arch, os, env })
    }
}

fn parse_arch(raw: &str) -> Option<Arch> {
    match raw {
        "x86_64" | "amd64" => Some(Arch::X86_64),
        "aarch64" | "arm64" => Some(Arch::Aarch64),
        "i386" | "i486" | "i586" | "i686" => Some(Arch::I386),
        "rv64i" => Some(Arch::RiscV64(RiscVIsa::I)),
        "rv64izmmul" => Some(Arch::RiscV64(RiscVIsa::IZmmul)),
        "rv64im" => Some(Arch::RiscV64(RiscVIsa::IM)),
        "rv64izba" => Some(Arch::RiscV64(RiscVIsa::IZba)),
        "wasm32" => Some(Arch::Wasm32),
        _ => None,
    }
}

fn parse_os(raw: &str) -> Option<Os> {
    match raw {
        "linux" => Some(Os::Linux),
        "darwin" | "macos" => Some(Os::Darwin),
        "windows" | "win32" => Some(Os::Windows),
        "none" | "unknown" => Some(Os::None),
        _ => None,
    }
}

fn parse_env(raw: &str) -> Option<Environment> {
    match raw {
        "gnu" | "gnueabi" | "gnueabihf" => Some(Environment::Gnu),
        "msvc" => Some(Environment::Msvc),
        "unknown" => Some(Environment::Unknown),
        _ => None,
    }
}

fn host_triple() -> &'static str {
    match (std::env::consts::ARCH, std::env::consts::OS) {
        ("x86_64", "linux") => "x86_64-unknown-linux-gnu",
        ("aarch64", "linux") => "aarch64-unknown-linux-gnu",
        ("x86_64", "macos") => "x86_64-apple-darwin",
        ("x86_64", "windows") => "x86_64-pc-windows-msvc",
        _ => "x86_64-unknown-linux-gnu",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn linux_x86_64_is_lp64() {
        let info = TargetInfo::from_triple(&TargetTriple::new("x86_64-unknown-linux-gnu")).unwrap();
        assert_eq!(info.data_model.pointer_bits(), 64);
        assert_eq!(info.data_model, DataModel::Lp64);
        assert_eq!(info.data_model.long_bits(), 64);
    }

    #[test]
    fn windows_x86_64_is_llp64() {
        let info = TargetInfo::from_triple(&TargetTriple::new("x86_64-pc-windows-msvc")).unwrap();
        assert_eq!(info.data_model.pointer_bits(), 64);
        assert_eq!(info.data_model, DataModel::Llp64);
        assert_eq!(info.data_model.long_bits(), 32);
    }

    #[test]
    fn aarch64_linux_is_supported() {
        let info =
            TargetInfo::from_triple(&TargetTriple::new("aarch64-unknown-linux-gnu")).unwrap();
        assert_eq!(info.arch, Arch::Aarch64);
        assert_eq!(info.os, Os::Linux);
        assert_eq!(info.data_model, DataModel::Lp64);
    }

    #[test]
    fn malformed_or_unsupported_triple_is_error() {
        assert!(TargetInfo::from_triple(&TargetTriple::new("not-a-real-target")).is_err());
        assert!(TargetInfo::from_triple(&TargetTriple::new("i386-unknown-linux-gnu")).is_err());
    }
}
