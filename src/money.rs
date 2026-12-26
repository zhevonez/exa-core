use core::fmt;

/// Дефолтное число знаков после запятой (2 = копейки/центы, `Money(100)` == `1.00`).
pub const DEFAULT_DECIMALS: u8 = 2;

/// Максимально поддерживаемое число десятичных знаков для `i64` (10^18 < i64::MAX).
pub const MAX_DECIMALS: u8 = 18;

/// Точный денежный тип в минорных единицах (`i64`) без `f32`/`f64` и ошибок округления.
///
/// Все арифметические операции строго проверяют переполнение (`checked_*`), а вычисления
/// комиссий/процентов выполняются в `i128` без потери точности.
///
/// При `DEFAULT_DECIMALS = 2`: `Money(100)` соответствует `1.00`, `Money(1250)` — `12.50`.
#[repr(transparent)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct Money(pub i64);

impl Money {
    pub const ZERO: Self = Self(0);
    pub const MIN: Self = Self(i64::MIN);
    pub const MAX: Self = Self(i64::MAX);

    #[must_use]
    pub const fn from_minor(minor: i64) -> Self {
        Self(minor)
    }

    #[must_use]
    pub const fn minor(self) -> i64 {
        self.0
    }

    /// Создаёт сумму из целой части с масштабом `decimals` (например, `from_major(15, 2) == Money(1500)`).
    #[must_use]
    pub const fn from_major(major: i64, decimals: u8) -> Option<Self> {
        let Some(scale) = pow10_i64(decimals) else {
            return None;
        };
        match major.checked_mul(scale) {
            Some(v) => Some(Self(v)),
            None => None,
        }
    }

    #[must_use]
    pub const fn is_zero(self) -> bool {
        self.0 == 0
    }

    #[must_use]
    pub const fn is_positive(self) -> bool {
        self.0 > 0
    }

    #[must_use]
    pub const fn is_negative(self) -> bool {
        self.0 < 0
    }

    #[must_use]
    pub const fn is_non_negative(self) -> bool {
        self.0 >= 0
    }

    #[must_use]
    pub const fn checked_add(self, rhs: Self) -> Option<Self> {
        match self.0.checked_add(rhs.0) {
            Some(v) => Some(Self(v)),
            None => None,
        }
    }

    #[must_use]
    pub const fn checked_sub(self, rhs: Self) -> Option<Self> {
        match self.0.checked_sub(rhs.0) {
            Some(v) => Some(Self(v)),
            None => None,
        }
    }

    #[must_use]
    pub const fn checked_mul(self, factor: i64) -> Option<Self> {
        match self.0.checked_mul(factor) {
            Some(v) => Some(Self(v)),
            None => None,
        }
    }

    #[must_use]
    pub const fn checked_div(self, divisor: i64) -> Option<Self> {
        match self.0.checked_div(divisor) {
            Some(v) => Some(Self(v)),
            None => None,
        }
    }

    #[must_use]
    pub const fn checked_neg(self) -> Option<Self> {
        match self.0.checked_neg() {
            Some(v) => Some(Self(v)),
            None => None,
        }
    }

    #[must_use]
    pub const fn checked_abs(self) -> Option<Self> {
        match self.0.checked_abs() {
            Some(v) => Some(Self(v)),
            None => None,
        }
    }

    #[must_use]
    pub const fn saturating_add(self, rhs: Self) -> Self {
        Self(self.0.saturating_add(rhs.0))
    }

    #[must_use]
    pub const fn saturating_sub(self, rhs: Self) -> Self {
        Self(self.0.saturating_sub(rhs.0))
    }

    /// Вычисляет долю в базисных пунктах (`100 bps = 1%`, `250 bps = 2.5%`, `10_000 bps = 100%`)
    /// с округлением к нулю, строго через `i128`.
    #[must_use]
    pub const fn checked_bps_floor(self, bps: i64) -> Option<Self> {
        let Some(prod) = (self.0 as i128).checked_mul(bps as i128) else {
            return None;
        };
        let res = prod / 10_000;
        if res < i64::MIN as i128 || res > i64::MAX as i128 {
            None
        } else {
            Some(Self(res as i64))
        }
    }

    /// Вычисляет неотрицательную комиссию в базисных пунктах (`fee_bps <= 10_000`)
    /// с округлением вверх (защита от обхода налога дроблением переводов).
    #[must_use]
    pub const fn checked_bps_ceil(self, fee_bps: u32) -> Option<Self> {
        if self.0 < 0 || fee_bps > 10_000 {
            return None;
        }
        if self.0 == 0 || fee_bps == 0 {
            return Some(Self::ZERO);
        }
        let gross = self.0 as i128;
        let fee = (gross * (fee_bps as i128) + 9_999) / 10_000;
        if fee > i64::MAX as i128 {
            None
        } else {
            Some(Self(fee as i64))
        }
    }

    /// Разделяет неотрицательную сумму на `(net_amount, fee_amount)` при ставке `fee_bps`
    /// (`100 bps = 1%`, максимум `10_000`). Гарантирует инвариант `net + fee == self`.
    #[must_use]
    pub const fn checked_split_fee(self, fee_bps: u32) -> Option<(Self, Self)> {
        let Some(fee) = self.checked_bps_ceil(fee_bps) else {
            return None;
        };
        let Some(net) = self.checked_sub(fee) else {
            return None;
        };
        Some((net, fee))
    }

    /// Парсит десятичную строку с дефолтным масштабом [`DEFAULT_DECIMALS`] (`"12.5"` -> `Money(1250)`).
    #[must_use]
    pub fn parse(input: &str) -> Option<Self> {
        Self::parse_decimal(input, DEFAULT_DECIMALS)
    }

    /// Точный парсер десятичной строки без `f64`.
    ///
    /// - Поддерживает опциональный знак `-` или `+`.
    /// - Допускает отсутствие дробной части (`"100"` -> `10000` при `decimals = 2`) или короткую дробную
    ///   часть (`"12.5"` -> `1250` при `decimals = 2`).
    /// - Отклоняет лишние знаки после запятой (`"1.234"` при `decimals = 2` -> `None`), `NaN`, `inf` и переполнение `i64`.
    #[must_use]
    pub fn parse_decimal(input: &str, decimals: u8) -> Option<Self> {
        let scale = pow10_u128(decimals)?;
        let s = input.trim();
        if s.is_empty() {
            return None;
        }

        let (neg, body) = if let Some(rest) = s.strip_prefix('-') {
            (true, rest)
        } else if let Some(rest) = s.strip_prefix('+') {
            (false, rest)
        } else {
            (false, s)
        };

        if body.is_empty() {
            return None;
        }

        let (major_str, frac_str) = match body.split_once('.') {
            Some((m, f)) => {
                if f.contains('.') {
                    return None;
                }
                (m, Some(f))
            }
            None => (body, None),
        };

        if major_str.is_empty() || !major_str.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }

        let mut major_val: u128 = 0;
        for b in major_str.bytes() {
            major_val = major_val
                .checked_mul(10)?
                .checked_add(u128::from(b - b'0'))?;
        }

        let mut frac_val: u128 = 0;
        if let Some(frac) = frac_str {
            if frac.is_empty()
                || frac.len() > usize::from(decimals)
                || !frac.bytes().all(|b| b.is_ascii_digit())
            {
                return None;
            }
            for b in frac.bytes() {
                frac_val = frac_val
                    .checked_mul(10)?
                    .checked_add(u128::from(b - b'0'))?;
            }
            let pad = usize::from(decimals) - frac.len();
            for _ in 0..pad {
                frac_val = frac_val.checked_mul(10)?;
            }
        }

        let abs_minor = major_val.checked_mul(scale)?.checked_add(frac_val)?;
        if neg {
            let max_neg = u128::from(i64::MIN.unsigned_abs());
            if abs_minor > max_neg {
                return None;
            }
            if abs_minor == max_neg {
                Some(Self(i64::MIN))
            } else {
                Some(Self(-(abs_minor as i64)))
            }
        } else {
            if abs_minor > i64::MAX as u128 {
                return None;
            }
            Some(Self(abs_minor as i64))
        }
    }

    /// Форматирует сумму с фиксированным числом знаков `decimals` (без разделителя тысяч).
    #[must_use]
    pub fn format_fixed(self, decimals: u8) -> String {
        let dec = decimals.min(MAX_DECIMALS);
        let neg = self.0 < 0;
        let abs = self.0.unsigned_abs();
        let sign = if neg { "-" } else { "" };

        if dec == 0 {
            return format!("{sign}{abs}");
        }

        let scale = 10u64.pow(u32::from(dec));
        let major = abs / scale;
        let minor = abs % scale;
        let width = usize::from(dec);
        format!("{sign}{major}.{minor:0width$}")
    }

    /// Форматирует сумму с разделителем тысяч (например, `Money(123_456_789).format_grouped(2, ',') == "1,234,567.89"`).
    #[must_use]
    pub fn format_grouped(self, decimals: u8, thousands_sep: char) -> String {
        let dec = decimals.min(MAX_DECIMALS);
        let neg = self.0 < 0;
        let abs = self.0.unsigned_abs();

        let (major, minor_opt) = if dec == 0 {
            (abs, None)
        } else {
            let scale = 10u64.pow(u32::from(dec));
            (abs / scale, Some(abs % scale))
        };

        let major_digits = major.to_string();
        let bytes = major_digits.as_bytes();
        let mut out = String::with_capacity(bytes.len() + bytes.len() / 3 + usize::from(dec) + 2);
        if neg {
            out.push('-');
        }
        for (idx, &ch) in bytes.iter().enumerate() {
            if idx > 0 && (bytes.len() - idx) % 3 == 0 {
                out.push(thousands_sep);
            }
            out.push(ch as char);
        }
        if let Some(minor) = minor_opt {
            let width = usize::from(dec);
            out.push('.');
            let _ = fmt::Write::write_fmt(&mut out, format_args!("{minor:0width$}"));
        }
        out
    }
}

const fn pow10_i64(decimals: u8) -> Option<i64> {
    if decimals > MAX_DECIMALS {
        return None;
    }
    Some(10i64.pow(decimals as u32))
}

const fn pow10_u128(decimals: u8) -> Option<u128> {
    if decimals > MAX_DECIMALS {
        return None;
    }
    Some(10u128.pow(decimals as u32))
}

impl From<i64> for Money {
    fn from(minor: i64) -> Self {
        Self(minor)
    }
}

impl From<Money> for i64 {
    fn from(value: Money) -> Self {
        value.0
    }
}

impl fmt::Display for Money {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.format_fixed(DEFAULT_DECIMALS))
    }
}

#[cfg(any(
    feature = "config",
    feature = "storage",
    feature = "spatial",
    feature = "pdc",
    feature = "i18n",
    feature = "nbt",
    feature = "ipc",
    feature = "updater",
    feature = "app"
))]
impl serde::Serialize for Money {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.0.serialize(serializer)
    }
}

#[cfg(any(
    feature = "config",
    feature = "storage",
    feature = "spatial",
    feature = "pdc",
    feature = "i18n",
    feature = "nbt",
    feature = "ipc",
    feature = "updater",
    feature = "app"
))]
impl<'de> serde::Deserialize<'de> for Money {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        i64::deserialize(deserializer).map(Self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checked_math_prevents_overflow() {
        assert_eq!(Money::MAX.checked_add(Money(1)), None);
        assert_eq!(Money::MIN.checked_sub(Money(1)), None);
        assert_eq!(Money::MIN.checked_neg(), None);
        assert_eq!(Money::MIN.checked_abs(), None);
        assert_eq!(Money(100).checked_div(0), None);
        assert_eq!(Money(150).checked_add(Money(50)), Some(Money(200)));
        assert_eq!(Money(150).checked_sub(Money(200)), Some(Money(-50)));
    }

    #[test]
    fn parse_and_format_decimal_exact() {
        assert_eq!(Money::parse("0"), Some(Money(0)));
        assert_eq!(Money::parse("12.5"), Some(Money(1250)));
        assert_eq!(Money::parse("12.05"), Some(Money(1205)));
        assert_eq!(Money::parse("-0.05"), Some(Money(-5)));
        assert_eq!(Money::parse("+100"), Some(Money(10_000)));
        assert_eq!(Money::parse("1.234"), None);
        assert_eq!(Money::parse("NaN"), None);
        assert_eq!(Money::parse("inf"), None);
        assert_eq!(Money::parse("-"), None);
        assert_eq!(Money::parse(".5"), None);
        assert_eq!(Money::parse("12."), None);
        assert_eq!(Money::parse("-92233720368547758.08"), Some(Money::MIN));
        assert_eq!(Money::parse("92233720368547758.07"), Some(Money::MAX));
        assert_eq!(Money::parse("92233720368547758.08"), None);

        assert_eq!(Money(1250).to_string(), "12.50");
        assert_eq!(Money(-5).to_string(), "-0.05");
        assert_eq!(Money::MIN.format_fixed(2), "-92233720368547758.08");
        assert_eq!(Money(123_456_789).format_grouped(2, ','), "1,234,567.89");
        assert_eq!(Money(-100_000).format_grouped(2, ' '), "-1 000.00");
        assert_eq!(Money(12_345).format_grouped(0, ','), "12,345");
    }

    #[test]
    fn split_fee_preserves_exact_conservation() {
        // 2.5% комиссия (250 bps) с 10.00 -> fee = 0.25, net = 9.75
        assert_eq!(Money(1000).checked_split_fee(250), Some((Money(975), Money(25))));
        // Микроперевод 0.01 с комиссией 1% (100 bps) -> ceil-округление даёт fee = 0.01, net = 0.00
        assert_eq!(Money(1).checked_split_fee(100), Some((Money(0), Money(1))));
        // Для любых допустимых сумм net + fee == gross
        let (net, fee) = Money(123_456_789).checked_split_fee(333).unwrap();
        assert_eq!(net.checked_add(fee), Some(Money(123_456_789)));
        assert_eq!(Money(-100).checked_split_fee(100), None);
        assert_eq!(Money(100).checked_split_fee(10_001), None);
    }
}
