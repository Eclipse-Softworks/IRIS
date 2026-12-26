def main():
    m = {}
    for i in range(200000):
        key = f"k_{i % 20000}"
        m[key] = m.get(key, 0) + 1
    total = 0
    for i in range(20000):
        total += m.get(f"k_{i}", 0)
    print(total)
    print(len(m))


if __name__ == "__main__":
    main()
