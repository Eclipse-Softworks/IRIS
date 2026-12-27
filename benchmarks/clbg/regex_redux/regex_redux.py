# Benchmark Game: Regex-Redux (nine searches and five replacements in 500,000 letters of DNA, made by the program)
import re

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
    n = 50000
    out = bytearray()
    repeat_fasta(out, b">ONE Homo sapiens alu\n", ALU, 2 * n)
    seed = random_fasta(out, 42, b">TWO IUB ambiguity codes\n", IUB, IUB_P, 3 * n)
    random_fasta(out, seed, b">THREE Homo sapiens frequency\n", HOMO, HOMO_P, 5 * n)
    text = out.decode()
    before = len(text)
    text = re.sub(">[^\n]*\n|\n", "", text)
    clean = len(text)
    for pattern in [
        "agggtaaa|tttaccct",
        "[cgt]gggtaaa|tttaccc[acg]",
        "a[act]ggtaaa|tttacc[agt]t",
        "ag[act]gtaaa|tttac[agt]ct",
        "agg[act]taaa|ttta[agt]cct",
        "aggg[acg]aaa|ttt[cgt]ccc",
        "agggt[cgt]aa|tt[acg]accct",
        "agggta[cgt]a|t[acg]taccct",
        "agggtaa[cgt]|[acg]ttaccct",
    ]:
        print(len(re.findall(pattern, text)))
    for pattern, by in [
        (r"tHa[Nt]", "<4>"),
        (r"aND|caN|Ha[DS]|WaS", "<3>"),
        (r"a[NSt]|BY", "<2>"),
        (r"<[^>]*>", "|"),
        (r"\|[^|][^|]*\|", "-"),
    ]:
        text = re.sub(pattern, by, text)
    print(before, clean, len(text))


if __name__ == "__main__":
    main()
