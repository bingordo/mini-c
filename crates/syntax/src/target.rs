//! C scalar-width profiles shared by preprocessing and semantic checking.
//!
//! These describe integer and pointer storage, not a complete target ABI
//! (alignment, floating formats, calling conventions and typedef ranks may
//! require additional architecture-specific facts).

#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub enum DataModel {
    /// 32-bit int, long and pointer.
    Ilp32,
    /// 32-bit int, 64-bit long and pointer.
    Lp64,
    /// 32-bit int and long, 64-bit pointer.
    Llp64,
}

impl DataModel {
    pub const fn int_bits(self) -> u16 {
        32
    }

    pub const fn long_bits(self) -> u16 {
        match self {
            Self::Ilp32 | Self::Llp64 => 32,
            Self::Lp64 => 64,
        }
    }

    pub const fn pointer_bits(self) -> u16 {
        match self {
            Self::Ilp32 => 32,
            Self::Lp64 | Self::Llp64 => 64,
        }
    }
}

pub const CHAR_BITS: u16 = 8;
pub const SHORT_BITS: u16 = 16;
pub const LONG_LONG_BITS: u16 = 64;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn standard_data_models() {
        for (model, int, long, pointer) in [
            (DataModel::Ilp32, 32, 32, 32),
            (DataModel::Lp64, 32, 64, 64),
            (DataModel::Llp64, 32, 32, 64),
        ] {
            assert_eq!((model.int_bits(), model.long_bits(), model.pointer_bits()),
                (int, long, pointer));
        }
    }
}
