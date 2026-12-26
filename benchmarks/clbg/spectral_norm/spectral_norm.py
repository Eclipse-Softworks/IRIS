import math


def eval_a(i, j):
    ij = i + j
    return 1.0 / ((ij * (ij + 1)) // 2 + i + 1)


def mul_av(n, v, av):
    for i in range(n):
        s = 0.0
        for j in range(n):
            s += eval_a(i, j) * v[j]
        av[i] = s


def mul_atv(n, v, atv):
    for i in range(n):
        s = 0.0
        for j in range(n):
            s += eval_a(j, i) * v[j]
        atv[i] = s


def main():
    n = 2000
    u = [1.0] * n
    v = [0.0] * n
    tmp = [0.0] * n
    for _ in range(10):
        mul_av(n, u, tmp)
        mul_atv(n, tmp, v)
        mul_av(n, v, tmp)
        mul_atv(n, tmp, u)
    vbv = sum(u[i] * v[i] for i in range(n))
    vv = sum(v[i] * v[i] for i in range(n))
    norm = math.sqrt(vbv / vv)
    print(int(norm * 1000000000.0))


if __name__ == "__main__":
    main()
