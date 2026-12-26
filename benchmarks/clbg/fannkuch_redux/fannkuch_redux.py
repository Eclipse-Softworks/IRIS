def main():
    n = 10
    p = list(range(n))
    perm = [0] * n
    count = [0] * n

    r = n
    perm_count = 0
    max_flips = 0
    checksum = 0

    while True:
        while r != 1:
            count[r - 1] = r
            r -= 1
        perm[:] = p

        flips = 0
        k = perm[0]
        while k != 0:
            lo = 0
            hi = k
            while lo < hi:
                perm[lo], perm[hi] = perm[hi], perm[lo]
                lo += 1
                hi -= 1
            flips += 1
            k = perm[0]

        if flips > max_flips:
            max_flips = flips
        checksum += flips if (perm_count & 1) == 0 else -flips

        while True:
            if r == n:
                print(checksum)
                print(max_flips)
                return
            p0 = p[0]
            for i in range(r):
                p[i] = p[i + 1]
            p[r] = p0
            count[r] -= 1
            if count[r] > 0:
                break
            r += 1
        perm_count += 1


if __name__ == "__main__":
    main()
