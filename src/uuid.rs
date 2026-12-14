use core::fmt;
use pumpkin_plugin_api::uuid::Uuid as WitUuid;

/// Компактный zero-allocation ключ для UUID игроков и сущностей.
///
/// Хранится как `u128` (`16` байт, `Copy`, `Eq`, `Hash`, `Ord`),
/// что позволяет использовать его в `HashMap`/`HashSet` на горячих путях
/// без аллокации `String`.
#[repr(transparent)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct ExaUuid(pub u128);

impl ExaUuid {
    pub const NIL: Self = Self(0);

    #[must_use]
    pub const fn from_u128(value: u128) -> Self {
        Self(value)
    }

    #[must_use]
    pub const fn as_u128(self) -> u128 {
        self.0
    }

    #[must_use]
    pub const fn from_parts(high: u64, low: u64) -> Self {
        Self(((high as u128) << 64) | (low as u128))
    }

    #[must_use]
    pub const fn high(self) -> u64 {
        (self.0 >> 64) as u64
    }

    #[must_use]
    pub const fn low(self) -> u64 {
        self.0 as u64
    }

    #[must_use]
    pub const fn from_wit(id: WitUuid) -> Self {
        Self::from_parts(id.high, id.low)
    }

    #[must_use]
    pub const fn to_wit(self) -> WitUuid {
        WitUuid {
            high: self.high(),
            low: self.low(),
        }
    }

    #[must_use]
    pub const fn is_nil(self) -> bool {
        self.0 == 0
    }

    /// Парсит UUID из стандартной строки с дефисами (36 байт)
    /// или компактной hex-строки без дефисов (32 байта) без аллокаций.
    #[must_use]
    pub fn parse(input: &str) -> Option<Self> {
        let bytes = input.as_bytes();
        let hyphenated = match bytes.len() {
            36 => true,
            32 => false,
            _ => return None,
        };

        let mut value: u128 = 0;
        let mut nibbles = 0usize;

        for (idx, &b) in bytes.iter().enumerate() {
            if hyphenated && matches!(idx, 8 | 13 | 18 | 23) {
                if b != b'-' {
                    return None;
                }
                continue;
            }
            let nibble = hex_nibble(b)?;
            value = (value << 4) | u128::from(nibble);
            nibbles += 1;
        }

        if nibbles == 32 {
            Some(Self(value))
        } else {
            None
        }
    }
}

const fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

impl From<WitUuid> for ExaUuid {
    fn from(value: WitUuid) -> Self {
        Self::from_wit(value)
    }
}

impl From<ExaUuid> for WitUuid {
    fn from(value: ExaUuid) -> Self {
        value.to_wit()
    }
}

impl From<u128> for ExaUuid {
    fn from(value: u128) -> Self {
        Self(value)
    }
}

impl From<ExaUuid> for u128 {
    fn from(value: ExaUuid) -> Self {
        value.0
    }
}

impl fmt::Display for ExaUuid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let high = self.high();
        let low = self.low();
        write!(
            f,
            "{:08x}-{:04x}-{:04x}-{:04x}-{:012x}",
            (high >> 32) as u32,
            ((high >> 16) & 0xffff) as u16,
            (high & 0xffff) as u16,
            (low >> 48) as u16,
            low & 0x0000_ffff_ffff_ffff,
        )
    }
}

#[cfg(any(
    feature = "config",
    feature = "storage",
    feature = "i18n",
    feature = "nbt",
    feature = "ipc",
    feature = "updater",
    feature = "app"
))]
impl serde::Serialize for ExaUuid {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

#[cfg(any(
    feature = "config",
    feature = "storage",
    feature = "i18n",
    feature = "nbt",
    feature = "ipc",
    feature = "updater",
    feature = "app"
))]
impl<'de> serde::Deserialize<'de> for ExaUuid {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct UuidVisitor;

        impl serde::de::Visitor<'_> for UuidVisitor {
            type Value = ExaUuid;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a valid UUID string")
            }

            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
                ExaUuid::parse(v).ok_or_else(|| E::custom("invalid UUID format"))
            }
        }

        deserializer.deserialize_str(UuidVisitor)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_and_display_roundtrip() {
        let s = "00112233-4455-6677-8899-aabbccddeeff";
        let id = ExaUuid::parse(s);
        assert!(id.is_some());
        if let Some(uuid) = id {
            assert_eq!(uuid.to_string(), s);
            assert_eq!(ExaUuid::parse("00112233445566778899AABBCCDDEEFF"), Some(uuid));
            let wit = uuid.to_wit();
            assert_eq!(ExaUuid::from_wit(wit), uuid);
        }
        assert_eq!(ExaUuid::parse("invalid"), None);
    }
}