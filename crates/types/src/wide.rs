/// An exact signed 256-bit integer. The field order gives the numeric order.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct Wide {
    high: i128,
    low: u128,
}

impl Wide {
    pub fn from_i128(value: i128) -> Wide {
        Wide {
            high: if value < 0 { -1 } else { 0 },
            low: value as u128,
        }
    }

    /// Always exact: the magnitude is at most 2^254.
    pub fn product(a: i128, b: i128) -> Wide {
        let (x, y) = (a.unsigned_abs(), b.unsigned_abs());
        let mask = u128::from(u64::MAX);
        let (xh, xl, yh, yl) = (x >> 64, x & mask, y >> 64, y & mask);
        let (ll, lh, hl) = (xl * yl, xl * yh, xh * yl);
        let middle = (ll >> 64) + (lh & mask) + (hl & mask);
        let low = (middle << 64) | (ll & mask);
        let high = xh * yh + (lh >> 64) + (hl >> 64) + (middle >> 64);
        let magnitude = Wide {
            high: high as i128,
            low,
        };
        if (a < 0) == (b < 0) {
            magnitude
        } else {
            magnitude.negated()
        }
    }

    fn negated(self) -> Wide {
        let low = (!self.low).wrapping_add(1);
        let high = (!self.high).wrapping_add(i128::from(low == 0));
        Wide { high, low }
    }

    pub fn checked_add(self, other: Wide) -> Option<Wide> {
        let (low, carry) = self.low.overflowing_add(other.low);
        let high = i128::checked_add(self.high, other.high)?.checked_add(i128::from(carry))?;
        Some(Wide { high, low })
    }

    pub fn checked_sub(self, other: Wide) -> Option<Wide> {
        self.checked_add(other.negated())
    }

    pub fn to_i128(self) -> Option<i128> {
        let low = self.low as i128;
        (self.high == if low < 0 { -1 } else { 0 }).then_some(low)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_past_128_bits() {
        let max = i128::MAX;
        for (a, b) in [
            (max, max),
            (i128::MIN, max),
            (-7, 3),
            (i128::MIN, i128::MIN),
        ] {
            let product = Wide::product(a, b);
            assert_eq!(product, Wide::product(b, a));
            assert_eq!(product.to_i128(), a.checked_mul(b), "{a} {b}");
        }
        let twice = Wide::from_i128(max)
            .checked_add(Wide::from_i128(max))
            .unwrap();
        assert_eq!(twice.to_i128(), None);
        let back = twice.checked_sub(Wide::from_i128(max)).unwrap();
        assert_eq!(back.to_i128(), Some(max));
        assert!(Wide::from_i128(-1) < Wide::from_i128(0) && back < twice);
        assert_eq!(
            Wide::product(max, max).checked_sub(Wide::product(max, max)),
            Some(Wide::default())
        );
    }
}
