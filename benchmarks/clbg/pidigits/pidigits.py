# Benchmark Game: Pidigits (the first 3,000 digits of pi, one after the other, with large whole numbers)
def main():
    n = 3000
    found = check = k = 0
    odd, num, acc, den = 1, 1, 0, 1
    last = []
    while found < n:
        k += 1
        odd += 2
        acc = (acc + 2 * num) * odd
        num *= k
        den *= odd
        if acc < num:
            continue
        digit, rest = divmod(num * 3 + acc, den)
        if rest + num >= den:
            continue
        check = (check * 31 + digit) % 1000000007
        found += 1
        last.append(str(digit))
        acc = (acc - den * digit) * 10
        num *= 10
    print("".join(last[-10:]))
    print(check)


if __name__ == "__main__":
    main()
