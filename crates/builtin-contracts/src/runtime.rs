//! Hosted runtime builtin contracts. Frontends must establish builtin identity
//! before selecting a contract; a matching ordinary linker symbol is not proof.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuntimeBuiltinId {
    Abort,
    Exit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuntimeParameter {
    SignedInt,
}

/// Both supported functions return void and never return normally.
/// They are effectful runtime calls, not pure IR operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RuntimeBuiltinSpec {
    pub id: RuntimeBuiltinId,
    pub source_name: &'static str,
    pub library_symbol: &'static str,
    pub parameters: &'static [RuntimeParameter],
}

impl RuntimeBuiltinId {
    pub const fn contract(self) -> RuntimeBuiltinSpec {
        match self {
            Self::Abort => RuntimeBuiltinSpec {
                id: self,
                source_name: "__builtin_abort",
                library_symbol: "abort",
                parameters: &[],
            },
            Self::Exit => RuntimeBuiltinSpec {
                id: self,
                source_name: "__builtin_exit",
                library_symbol: "exit",
                parameters: &[RuntimeParameter::SignedInt],
            },
        }
    }
}

/// GNU source spelling recognition, not a linker-symbol rewrite.
pub fn lookup_runtime_builtin(name: &str) -> Option<RuntimeBuiltinSpec> {
    match name {
        "__builtin_abort" => Some(RuntimeBuiltinId::Abort.contract()),
        "__builtin_exit" => Some(RuntimeBuiltinId::Exit.contract()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hosted_termination_contracts() {
        let abort = lookup_runtime_builtin("__builtin_abort").unwrap();
        assert_eq!(abort.id, RuntimeBuiltinId::Abort);
        assert_eq!(abort.library_symbol, "abort");
        assert!(abort.parameters.is_empty());
        let exit = lookup_runtime_builtin("__builtin_exit").unwrap();
        assert_eq!(exit.id, RuntimeBuiltinId::Exit);
        assert_eq!(exit.library_symbol, "exit");
        assert_eq!(exit.parameters, &[RuntimeParameter::SignedInt]);
        for name in ["abort", "exit", "__builtin_trap", "__builtin__Exit", "__builtin_fake"] {
            assert!(lookup_runtime_builtin(name).is_none());
        }
    }
}
