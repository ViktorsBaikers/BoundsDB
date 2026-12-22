//! A signed integer of any size, in limbs of nine decimal digits.

use std::cmp::Ordering;
use std::fmt;

const BASE: u64 = 1_000_000_000;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Big {
    negative: bool,
    /// Least significant first, without a leading zero limb.
    limbs: Vec<u32>,
}

fn trim(mut limbs: Vec<u32>) -> Vec<u32> {
    while limbs.last() == Some(&0) {
        limbs.pop();
    }
    limbs
}

fn magnitudes(a: &[u32], b: &[u32]) -> Ordering {
    a.len()
        .cmp(&b.len())
        .then_with(|| a.iter().rev().cmp(b.iter().rev()))
}

fn sum(a: &[u32], b: &[u32]) -> Vec<u32> {
    let mut out = Vec::new();
    let mut carry = 0;
    for i in 0..a.len().max(b.len()) {
        let limb = |x: &[u32]| u64::from(x.get(i).copied().unwrap_or(0));
        let total = limb(a) + limb(b) + carry;
        out.push((total % BASE) as u32);
        carry = total / BASE;
    }
    out.push(carry as u32);
    trim(out)
}

/// `a - b` for `a` at least `b`.
fn difference(a: &[u32], b: &[u32]) -> Vec<u32> {
    let mut out = Vec::new();
    let mut borrow = 0;
    for (i, &limb) in a.iter().enumerate() {
        let take = i64::from(b.get(i).copied().unwrap_or(0)) + borrow;
        let mut left = i64::from(limb) - take;
        borrow = i64::from(left < 0);
        if left < 0 {
            left += BASE as i64;
        }
        out.push(left as u32);
    }
    trim(out)
}

impl Big {
    fn make(negative: bool, limbs: Vec<u32>) -> Big {
        let negative = negative && !limbs.is_empty();
        Big { negative, limbs }
    }

    /// A decimal integer with an optional `-`.
    pub fn parse(text: &str) -> Option<Big> {
        let (negative, digits) = match text.strip_prefix('-') {
            Some(rest) => (true, rest),
            None => (false, text),
        };
        if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let digits = digits.as_bytes();
        let limbs = digits.rchunks(9).map(|chunk| {
            chunk
                .iter()
                .fold(0, |n, &digit| n * 10 + u32::from(digit - b'0'))
        });
        Some(Big::make(negative, trim(limbs.collect())))
    }

    pub fn from_i128(value: i128) -> Big {
        Big::parse(&value.to_string()).expect("an integer")
    }

    /// `10^digits`.
    pub fn ten_to(digits: u8) -> Big {
        let text = format!("1{}", "0".repeat(usize::from(digits)));
        Big::parse(&text).expect("an integer")
    }

    pub fn is_negative(&self) -> bool {
        self.negative
    }

    pub fn negated(&self) -> Big {
        Big::make(!self.negative, self.limbs.clone())
    }

    pub fn magnitude(&self) -> Big {
        Big::make(false, self.limbs.clone())
    }

    pub fn add(&self, other: &Big) -> Big {
        if self.negative == other.negative {
            return Big::make(self.negative, sum(&self.limbs, &other.limbs));
        }
        match magnitudes(&self.limbs, &other.limbs) {
            Ordering::Less => Big::make(other.negative, difference(&other.limbs, &self.limbs)),
            _ => Big::make(self.negative, difference(&self.limbs, &other.limbs)),
        }
    }

    pub fn sub(&self, other: &Big) -> Big {
        self.add(&other.negated())
    }

    pub fn mul(&self, other: &Big) -> Big {
        let mut out = vec![0u64; self.limbs.len() + other.limbs.len() + 1];
        for (i, &a) in self.limbs.iter().enumerate() {
            let mut carry = 0;
            for (j, &b) in other.limbs.iter().enumerate() {
                let total = out[i + j] + u64::from(a) * u64::from(b) + carry;
                out[i + j] = total % BASE;
                carry = total / BASE;
            }
            let mut at = i + other.limbs.len();
            while carry > 0 {
                let total = out[at] + carry;
                out[at] = total % BASE;
                carry = total / BASE;
                at += 1;
            }
        }
        let limbs = out.into_iter().map(|limb| limb as u32).collect();
        Big::make(self.negative != other.negative, trim(limbs))
    }

    /// The digits of the number with a point `scale` places from the right.
    pub fn decimal(&self, scale: u8) -> String {
        let scale = usize::from(scale);
        let mut digits = self.magnitude().to_string();
        if digits.len() <= scale {
            digits = "0".repeat(scale + 1 - digits.len()) + &digits;
        }
        if scale > 0 {
            digits.insert(digits.len() - scale, '.');
        }
        let sign = if self.negative { "-" } else { "" };
        format!("{sign}{digits}")
    }
}

impl Ord for Big {
    fn cmp(&self, other: &Big) -> Ordering {
        match (self.negative, other.negative) {
            (false, false) => magnitudes(&self.limbs, &other.limbs),
            (true, true) => magnitudes(&other.limbs, &self.limbs),
            (false, true) => Ordering::Greater,
            (true, false) => Ordering::Less,
        }
    }
}

impl PartialOrd for Big {
    fn partial_cmp(&self, other: &Big) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl fmt::Display for Big {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.negative {
            f.write_str("-")?;
        }
        let mut limbs = self.limbs.iter().rev();
        match limbs.next() {
            Some(first) => write!(f, "{first}")?,
            None => f.write_str("0")?,
        }
        limbs.try_for_each(|limb| write!(f, "{limb:09}"))
    }
}
