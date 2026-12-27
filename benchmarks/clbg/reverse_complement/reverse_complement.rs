// Benchmark Game: Reverse-Complement (three DNA sequences of 10,000,000 letters in all, made by the program)

const ALU: &[u8] = b"GGCCGGGCGCGGTGGCTCACGCCTGTAATCCCAGCACTTTGGGAGGCCGAGGCGGGCGGATCACCTGAGGTCAGGAGTTCGAGACCAGCCTGGCCAACATGGTGAAACCCCGTCTCTACTAAAAATACAAAAATTAGCCGGGCGTGGTGGCGCGCGCCTGTAATCCCAGCTACTCGGGAGGCTGAGGCAGGAGAATCGCTTGAACCCGGGAGGCGGAGGTTGCAGTGAGCCGAGATCGCGCCACTGCACTCCAGCCTGGGCGACAGAGCGAGACTCCGTCTCAAAAA";
const IUB: &[u8] = b"acgtBDHKMNRSVWY";
const IUB_P: [f64; 15] = [
    0.27, 0.12, 0.12, 0.27, 0.02, 0.02, 0.02, 0.02, 0.02, 0.02, 0.02, 0.02, 0.02, 0.02, 0.02,
];
const HOMO: &[u8] = b"acgt";
const HOMO_P: [f64; 4] = [0.3029549426680, 0.1979883004921, 0.1975473066391, 0.3015094502008];

fn next_random(seed: &mut i64) -> f64 {
    *seed = (*seed * 3877 + 29573) % 139968;
    *seed as f64 / 139968.0
}

fn repeat_letters(source: &[u8], n: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(n);
    let mut at = 0;
    for _ in 0..n {
        out.push(source[at]);
        at += 1;
        if at == source.len() {
            at = 0;
        }
    }
    out
}

fn random_letters(seed: &mut i64, letters: &[u8], shares: &[f64], n: usize) -> Vec<u8> {
    let mut upto = Vec::new();
    let mut sum = 0.0;
    for share in shares {
        sum += share;
        upto.push(sum);
    }
    let mut out = Vec::with_capacity(n);
    for _ in 0..n {
        let r = next_random(seed);
        let mut k = 0;
        while k < letters.len() - 1 && r >= upto[k] {
            k += 1;
        }
        out.push(letters[k]);
    }
    out
}

fn reverse_complement(s: &mut [u8], other: &[u8; 256]) {
    let (mut low, mut high) = (0, s.len() - 1);
    while low < high {
        let c = other[s[low] as usize];
        s[low] = other[s[high] as usize];
        s[high] = c;
        low += 1;
        high -= 1;
    }
    if low == high {
        s[low] = other[s[low] as usize];
    }
}

fn main() {
    let n = 1_000_000;
    let mut other = [0u8; 256];
    for (from, to) in b"ACGTUMRWSYKVHDBN".iter().zip(b"TGCAAKYWSRMBDHVN") {
        other[*from as usize] = *to;
        other[*from as usize + 32] = *to;
    }
    let mut seed = 42;
    let mut one = repeat_letters(ALU, 2 * n);
    let mut two = random_letters(&mut seed, IUB, &IUB_P, 3 * n);
    let mut three = random_letters(&mut seed, HOMO, &HOMO_P, 5 * n);
    let (mut written, mut check) = (0, 0i64);
    reverse_complement(&mut one, &other);
    reverse_complement(&mut two, &other);
    reverse_complement(&mut three, &other);
    for s in [&one, &two, &three] {
        for &c in s {
            check = (check * 31 + c as i64) % 1_000_000_007;
        }
        written += s.len();
    }
    println!("{}\n{}", written, check);
}
