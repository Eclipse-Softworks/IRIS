// Benchmark Game: K-Nucleotide (how often short pieces occur in a DNA sequence of 1,000,000 letters)
use std::collections::HashMap;

const HOMO_P: [f64; 4] = [0.3029549426680, 0.1979883004921, 0.1975473066391, 0.3015094502008];

fn next_random(seed: &mut i64) -> f64 {
    *seed = (*seed * 3877 + 29573) % 139968;
    *seed as f64 / 139968.0
}

fn count(codes: &[u8], size: usize) -> HashMap<u64, i64> {
    let mut counts = HashMap::new();
    let mask = (1u64 << (2 * size)) - 1;
    let mut key = 0;
    for (i, &code) in codes.iter().enumerate() {
        key = (key * 4 + code as u64) & mask;
        if i >= size - 1 {
            *counts.entry(key).or_insert(0) += 1;
        }
    }
    counts
}

fn main() {
    let n = 1_000_000;
    let mut upto = Vec::new();
    let mut sum = 0.0;
    for share in HOMO_P {
        sum += share;
        upto.push(sum);
    }
    let mut seed = 42;
    let mut codes = Vec::with_capacity(n);
    for _ in 0..n {
        let r = next_random(&mut seed);
        let mut k = 0;
        while k < 3 && r >= upto[k] {
            k += 1;
        }
        codes.push(k as u8);
    }
    for size in 1..=2 {
        let counts = count(&codes, size);
        let mut check = 0;
        for key in 0..1u64 << (2 * size) {
            check = (check * 31 + counts.get(&key).copied().unwrap_or(0)) % 1_000_000_007;
        }
        println!("{check}");
    }
    for piece in ["GGT", "GGTA", "GGTATT", "GGTATTTTAATT", "GGTATTTTAATTTATAGT"] {
        let key = piece.bytes().fold(0, |key, c| key * 4 + b"ACGT".iter().position(|&l| l == c).unwrap() as u64);
        let counts = count(&codes, piece.len());
        println!("{} {}", counts.get(&key).copied().unwrap_or(0), counts.len());
    }
}
