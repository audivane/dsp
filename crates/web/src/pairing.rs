//! Pairing codes: six digits, ten minutes, single use, at most three live.
//! Five wrong tries in a row burn every live code.

use std::time::{Duration, Instant};

pub const CODE_TTL: Duration = Duration::from_secs(600);
pub const MAX_LIVE: usize = 3;
pub const MAX_WRONG: u32 = 5;

/// Random bytes from the OS.
pub fn random_bytes<const N: usize>() -> [u8; N] {
    let mut b = [0u8; N];
    getrandom::fill(&mut b).expect("the OS random source works");
    b
}

/// A uniform six-digit code.
fn random_code() -> String {
    // The largest multiple of a million below 2^32, for no modulo bias.
    const LIMIT: u32 = 4_294_000_000;
    loop {
        let n = u32::from_le_bytes(random_bytes::<4>());
        if n < LIMIT {
            return format!("{:06}", n % 1_000_000);
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Attempt {
    Paired,
    Invalid,
    Locked,
}

#[derive(Default)]
pub struct Pairing {
    codes: Vec<(String, Instant)>,
    wrong: u32,
    locked: bool,
}

/// Compare without stopping at the first difference.
fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

impl Pairing {
    fn expire(&mut self, now: Instant) {
        self.codes.retain(|(_, until)| *until > now);
    }

    /// A new code. The oldest goes when three are live. Resets the count of
    /// wrong tries and the lock.
    pub fn mint(&mut self, now: Instant) -> String {
        self.expire(now);
        while self.codes.len() >= MAX_LIVE {
            self.codes.remove(0);
        }
        let code = loop {
            let c = random_code();
            if !self.codes.iter().any(|(k, _)| *k == c) {
                break c;
            }
        };
        self.codes.push((code.clone(), now + CODE_TTL));
        self.wrong = 0;
        self.locked = false;
        code
    }

    /// Try a code from the browser (spaces ignored).
    pub fn attempt(&mut self, code: &str, now: Instant) -> Attempt {
        self.expire(now);
        if self.locked {
            return Attempt::Locked;
        }
        let code: String = code.chars().filter(|c| !c.is_whitespace()).collect();
        let hit = self
            .codes
            .iter()
            .position(|(k, _)| same(k.as_bytes(), code.as_bytes()));
        if let Some(i) = hit {
            self.codes.remove(i);
            self.wrong = 0;
            return Attempt::Paired;
        }
        self.wrong += 1;
        if self.wrong >= MAX_WRONG {
            self.codes.clear();
            self.locked = true;
            return Attempt::Locked;
        }
        Attempt::Invalid
    }

    /// Withdraw a live code (a closed pairing dialog).
    pub fn cancel(&mut self, code: &str) {
        self.codes.retain(|(k, _)| k != code);
    }

    /// Seconds left on a live code.
    pub fn expires_in(&self, code: &str, now: Instant) -> Option<u64> {
        self.codes
            .iter()
            .find(|(k, _)| k == code)
            .map(|(_, until)| until.saturating_duration_since(now).as_secs())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_code_is_six_digits_and_works_once() {
        let mut p = Pairing::default();
        let t = Instant::now();
        let code = p.mint(t);
        assert_eq!(code.len(), 6);
        assert!(code.bytes().all(|b| b.is_ascii_digit()));
        assert_eq!(p.expires_in(&code, t), Some(600));
        let spaced = format!("{} {}", &code[..3], &code[3..]);
        assert_eq!(p.attempt(&spaced, t), Attempt::Paired);
        assert_eq!(p.attempt(&code, t), Attempt::Invalid);
    }

    #[test]
    fn a_code_expires_after_ten_minutes() {
        let mut p = Pairing::default();
        let t = Instant::now();
        let code = p.mint(t);
        assert_eq!(p.attempt(&code, t + CODE_TTL), Attempt::Invalid);
        let code = p.mint(t);
        assert_eq!(
            p.attempt(&code, t + CODE_TTL - Duration::from_secs(1)),
            Attempt::Paired
        );
    }

    #[test]
    fn at_most_three_codes_are_live() {
        let mut p = Pairing::default();
        let t = Instant::now();
        let first = p.mint(t);
        let rest: Vec<String> = (0..3).map(|_| p.mint(t)).collect();
        assert_eq!(p.expires_in(&first, t), None);
        for c in &rest {
            assert!(p.expires_in(c, t).is_some());
        }
        p.cancel(&rest[0]);
        assert_eq!(p.attempt(&rest[0], t), Attempt::Invalid);
        assert_eq!(p.attempt(&rest[1], t), Attempt::Paired);
    }

    fn wrong_code(p: &Pairing) -> String {
        (0..1_000_000)
            .map(|n| format!("{n:06}"))
            .find(|c| !p.codes.iter().any(|(k, _)| k == c))
            .unwrap()
    }

    #[test]
    fn five_wrong_tries_burn_every_code_until_a_new_one() {
        let mut p = Pairing::default();
        let t = Instant::now();
        let a = p.mint(t);
        let b = p.mint(t);
        let bad = wrong_code(&p);
        for _ in 0..4 {
            assert_eq!(p.attempt(&bad, t), Attempt::Invalid);
        }
        assert_eq!(p.attempt(&bad, t), Attempt::Locked);
        assert_eq!(p.attempt(&a, t), Attempt::Locked);
        assert_eq!(p.attempt(&b, t), Attempt::Locked);
        // A new code lifts the lock; the burned ones stay dead.
        let c = p.mint(t);
        assert_eq!(p.attempt(&a, t), Attempt::Invalid);
        assert_eq!(p.attempt(&c, t), Attempt::Paired);
    }

    #[test]
    fn a_success_resets_the_count() {
        let mut p = Pairing::default();
        let t = Instant::now();
        let a = p.mint(t);
        let b = p.mint(t);
        let bad = wrong_code(&p);
        for _ in 0..4 {
            assert_eq!(p.attempt(&bad, t), Attempt::Invalid);
        }
        assert_eq!(p.attempt(&a, t), Attempt::Paired);
        for _ in 0..4 {
            assert_eq!(p.attempt(&bad, t), Attempt::Invalid);
        }
        assert_eq!(p.attempt(&b, t), Attempt::Paired);
    }
}
