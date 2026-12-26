def main():
    size = 2000
    inv = 2.0 / float(size)
    total_in = 0
    xor_sum = 0
    for y in range(size):
        ci = inv * float(y) - 1.0
        for x in range(size):
            cr = inv * float(x) - 1.5
            zr = 0.0
            zi = 0.0
            tr = 0.0
            ti = 0.0
            k = 0
            while k < 50 and (tr + ti <= 4.0):
                zi = 2.0 * zr * zi + ci
                zr = tr - ti + cr
                tr = zr * zr
                ti = zi * zi
                k += 1
            if tr + ti <= 4.0:
                total_in += 1
                xor_sum += (y * size + x)
    print(total_in)
    print(xor_sum)


if __name__ == "__main__":
    main()
