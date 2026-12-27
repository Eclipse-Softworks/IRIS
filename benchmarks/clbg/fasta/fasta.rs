// Benchmark Game: Fasta (N = 1,000,000; three DNA sequences of 10,000,000 letters in all)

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

fn repeat_fasta(out: &mut Vec<u8>, header: &str, source: &[u8], n: i64) {
    out.extend_from_slice(header.as_bytes());
    let mut at = 0;
    for i in 0..n {
        out.push(source[at]);
        at += 1;
        if at == source.len() {
            at = 0;
        }
        if i % 60 == 59 || i == n - 1 {
            out.push(b'\n');
        }
    }
}

fn random_fasta(out: &mut Vec<u8>, seed: &mut i64, header: &str, letters: &[u8], shares: &[f64], n: i64) {
    out.extend_from_slice(header.as_bytes());
    let mut upto = Vec::new();
    let mut sum = 0.0;
    for share in shares {
        sum += share;
        upto.push(sum);
    }
    for i in 0..n {
        let r = next_random(seed);
        let mut k = 0;
        while k < letters.len() - 1 && r >= upto[k] {
            k += 1;
        }
        out.push(letters[k]);
        if i % 60 == 59 || i == n - 1 {
            out.push(b'\n');
        }
    }
}

fn main() {
    let n = 1_000_000;
    let mut seed = 42;
    let mut out = Vec::with_capacity(11 * n as usize);
    repeat_fasta(&mut out, ">ONE Homo sapiens alu\n", ALU, 2 * n);
    random_fasta(&mut out, &mut seed, ">TWO IUB ambiguity codes\n", IUB, &IUB_P, 3 * n);
    random_fasta(&mut out, &mut seed, ">THREE Homo sapiens frequency\n", HOMO, &HOMO_P, 5 * n);
    let mut check = 0i64;
    for &c in &out {
        check = (check * 31 + c as i64) % 1_000_000_007;
    }
    println!("{}\n{}", out.len(), check);
}
