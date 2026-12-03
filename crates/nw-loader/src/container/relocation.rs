//! Pure arithmetic for the checked eager-linking profile. This does not resolve
//! symbols, grant write authority or establish process readiness.
//! See docs/CHECKED_LINKING_PLAN.md for formulas and profile limits.

/// A resolved ordinary symbol value. TLS offsets are deliberately excluded.
/// Construction is not proof of binding; the binding planner owns that check.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Value {
    Address(u64),
    Absolute(u64),
}
impl Value {
    fn bits(self) -> u64 {
        match self {
            Self::Address(value) | Self::Absolute(value) => value,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    UnsupportedKind,
    MissingSymbol,
    UnexpectedSymbol,
    InvalidNone,
    Overflow,
}

/// Compute an eight-byte little-endian patch, or no patch for canonical NONE.
/// O(1), no allocation or memory access. `bias` applies only to RELATIVE:
/// ordinary Address values must already include their defining module's bias.
/// ABS64/JUMP_SLOT use S+A, GLOB_DAT ignores A, RELATIVE uses B+A. TLS and narrow
/// kinds reject. The caller separately validates symbol indexes, target extents,
/// permissions and overlapping destinations before any patch can be applied.
pub fn calculate(
    kind: u32,
    bias: u64,
    symbol: Option<Value>,
    addend: i64,
) -> Result<Option<[u8; 8]>, Error> {
    let value = match kind {
        0 => {
            if symbol.is_some() || addend != 0 {
                return Err(Error::InvalidNone);
            }
            return Ok(None);
        }
        1 | 7 => symbol
            .ok_or(Error::MissingSymbol)?
            .bits()
            .checked_add_signed(addend)
            .ok_or(Error::Overflow)?,
        6 => symbol.ok_or(Error::MissingSymbol)?.bits(),
        8 => {
            if symbol.is_some() {
                return Err(Error::UnexpectedSymbol);
            }
            bias.checked_add_signed(addend).ok_or(Error::Overflow)?
        }
        _ => return Err(Error::UnsupportedKind),
    };
    Ok(Some(value.to_le_bytes()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn results_match_wide_integer_oracle_at_signed_boundaries() {
        let bases = [0, 1, 7, i64::MAX as u64, 1 << 63, u64::MAX - 1, u64::MAX];
        let addends = [i64::MIN, -9, -1, 0, 1, 9, i64::MAX];
        for base in bases {
            for addend in addends {
                let expected = u64::try_from(i128::from(base) + i128::from(addend))
                    .map(|n| Some(n.to_le_bytes()))
                    .map_err(|_| Error::Overflow);
                for kind in [1, 7] {
                    for symbol in [Value::Address(base), Value::Absolute(base)] {
                        assert_eq!(calculate(kind, 0x1234, Some(symbol), addend), expected);
                    }
                }
                assert_eq!(calculate(8, base, None, addend), expected);
            }
        }
    }

    #[test]
    fn global_data_ignores_addend_and_absolute_zero_stays_defined() {
        for value in [0, 1, u64::MAX] {
            for addend in [i64::MIN, 0, i64::MAX] {
                assert_eq!(
                    calculate(6, 0x8000, Some(Value::Absolute(value)), addend),
                    Ok(Some(value.to_le_bytes()))
                );
            }
        }
        assert_eq!(
            calculate(1, 0x8000, Some(Value::Absolute(0)), 1),
            Ok(Some(1u64.to_le_bytes()))
        );
    }

    #[test]
    fn unsupported_and_inconsistent_inputs_never_produce_a_patch() {
        assert_eq!(calculate(0, 99, None, 0), Ok(None));
        assert_eq!(calculate(0, 0, None, 1), Err(Error::InvalidNone));
        assert_eq!(
            calculate(0, 0, Some(Value::Address(0)), 0),
            Err(Error::InvalidNone)
        );
        for kind in [1, 6, 7] {
            assert_eq!(calculate(kind, 0, None, 0), Err(Error::MissingSymbol));
        }
        assert_eq!(
            calculate(8, 0, Some(Value::Absolute(0)), 0),
            Err(Error::UnexpectedSymbol)
        );
        for kind in [2, 5, 10, 11, 16, 17, 18, 19, 34, 36, 37, u32::MAX] {
            assert_eq!(
                calculate(kind, 0, Some(Value::Address(0)), 0),
                Err(Error::UnsupportedKind)
            );
        }
    }
}
