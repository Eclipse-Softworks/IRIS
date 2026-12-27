# Benchmark Game: K-Nucleotide (how often short pieces occur in a DNA sequence of 1,000,000 letters)
HOMO_P = [0.3029549426680, 0.1979883004921, 0.1975473066391, 0.3015094502008]


def count(codes, size):
    counts = {}
    mask = (1 << (2 * size)) - 1
    key = 0
    for i, code in enumerate(codes):
        key = (key * 4 + code) & mask
        if i >= size - 1:
            counts[key] = counts.get(key, 0) + 1
    return counts


def main():
    n = 1000000
    upto, total = [], 0.0
    for share in HOMO_P:
        total += share
        upto.append(total)
    seed = 42
    codes = bytearray()
    for _ in range(n):
        seed = (seed * 3877 + 29573) % 139968
        r = seed / 139968.0
        k = 0
        while k < 3 and r >= upto[k]:
            k += 1
        codes.append(k)
    for size in (1, 2):
        counts = count(codes, size)
        check = 0
        for key in range(1 << (2 * size)):
            check = (check * 31 + counts.get(key, 0)) % 1000000007
        print(check)
    for piece in ("GGT", "GGTA", "GGTATT", "GGTATTTTAATT", "GGTATTTTAATTTATAGT"):
        key = 0
        for c in piece:
            key = key * 4 + "ACGT".index(c)
        counts = count(codes, len(piece))
        print(counts.get(key, 0), len(counts))


if __name__ == "__main__":
    main()
