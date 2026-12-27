# Benchmark Game: Reverse-Complement (three DNA sequences of 10,000,000 letters in all, made by the program)
ALU = (
    b"GGCCGGGCGCGGTGGCTCACGCCTGTAATCCCAGCACTTTGGGAGGCCGAGGCGGGCGGATCACCTGAGGTCAGGAGTTCGAGACCAGCCTGGCCAACATGGTGAAACCCCGTCTCTACTAAAAATACAAAAATTAGCCGGGCGTGGTGGCGCGCGCCTGTAATCCCAGCTACTCGGGAGGCTGAGGCAGGAGAATCGCTTGAACCCGGGAGGCGGAGGTTGCAGTGAGCCGAGATCGCGCCACTGCACTCCAGCCTGGGCGACAGAGCGAGACTCCGTCTCAAAAA"
)
IUB = b"acgtBDHKMNRSVWY"
IUB_P = [0.27, 0.12, 0.12, 0.27, 0.02, 0.02, 0.02, 0.02, 0.02, 0.02, 0.02, 0.02, 0.02, 0.02, 0.02]
HOMO = b"acgt"
HOMO_P = [0.3029549426680, 0.1979883004921, 0.1975473066391, 0.3015094502008]


def repeat_letters(source, n):
    out = bytearray()
    at, size = 0, len(source)
    for _ in range(n):
        out.append(source[at])
        at += 1
        if at == size:
            at = 0
    return out


def random_letters(seed, letters, shares, n):
    upto, total = [], 0.0
    for share in shares:
        total += share
        upto.append(total)
    last = len(letters) - 1
    out = bytearray()
    for _ in range(n):
        seed = (seed * 3877 + 29573) % 139968
        r = seed / 139968.0
        k = 0
        while k < last and r >= upto[k]:
            k += 1
        out.append(letters[k])
    return seed, out


def reverse_complement(s, other):
    low, high = 0, len(s) - 1
    while low < high:
        s[low], s[high] = other[s[high]], other[s[low]]
        low += 1
        high -= 1
    if low == high:
        s[low] = other[s[low]]


def main():
    n = 1000000
    other = bytearray(256)
    for a, b in zip(b"ACGTUMRWSYKVHDBN", b"TGCAAKYWSRMBDHVN"):
        other[a] = other[a + 32] = b
    one = repeat_letters(ALU, 2 * n)
    seed, two = random_letters(42, IUB, IUB_P, 3 * n)
    _, three = random_letters(seed, HOMO, HOMO_P, 5 * n)
    written = check = 0
    for s in (one, two, three):
        reverse_complement(s, other)
    for s in (one, two, three):
        for c in s:
            check = (check * 31 + c) % 1000000007
        written += len(s)
    print(written)
    print(check)


if __name__ == "__main__":
    main()
