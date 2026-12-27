# Benchmark Game: Fasta (N = 1,000,000; three DNA sequences of 10,000,000 letters in all)
ALU = (
    b"GGCCGGGCGCGGTGGCTCACGCCTGTAATCCCAGCACTTTGGGAGGCCGAGGCGGGCGGATCACCTGAGGTCAGGAGTTCGAGACCAGCCTGGCCAACATGGTGAAACCCCGTCTCTACTAAAAATACAAAAATTAGCCGGGCGTGGTGGCGCGCGCCTGTAATCCCAGCTACTCGGGAGGCTGAGGCAGGAGAATCGCTTGAACCCGGGAGGCGGAGGTTGCAGTGAGCCGAGATCGCGCCACTGCACTCCAGCCTGGGCGACAGAGCGAGACTCCGTCTCAAAAA"
)
IUB = b"acgtBDHKMNRSVWY"
IUB_P = [0.27, 0.12, 0.12, 0.27, 0.02, 0.02, 0.02, 0.02, 0.02, 0.02, 0.02, 0.02, 0.02, 0.02, 0.02]
HOMO = b"acgt"
HOMO_P = [0.3029549426680, 0.1979883004921, 0.1975473066391, 0.3015094502008]


def repeat_fasta(out, header, source, n):
    out += header
    at, size = 0, len(source)
    for i in range(n):
        out.append(source[at])
        at += 1
        if at == size:
            at = 0
        if i % 60 == 59 or i == n - 1:
            out.append(10)


def random_fasta(out, seed, header, letters, shares, n):
    out += header
    upto, total = [], 0.0
    for share in shares:
        total += share
        upto.append(total)
    last = len(letters) - 1
    for i in range(n):
        seed = (seed * 3877 + 29573) % 139968
        r = seed / 139968.0
        k = 0
        while k < last and r >= upto[k]:
            k += 1
        out.append(letters[k])
        if i % 60 == 59 or i == n - 1:
            out.append(10)
    return seed


def main():
    n = 1000000
    out = bytearray()
    repeat_fasta(out, b">ONE Homo sapiens alu\n", ALU, 2 * n)
    seed = random_fasta(out, 42, b">TWO IUB ambiguity codes\n", IUB, IUB_P, 3 * n)
    random_fasta(out, seed, b">THREE Homo sapiens frequency\n", HOMO, HOMO_P, 5 * n)
    check = 0
    for c in out:
        check = (check * 31 + c) % 1000000007
    print(len(out))
    print(check)


if __name__ == "__main__":
    main()
