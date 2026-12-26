def make_tree(depth):
    if depth <= 0:
        return None
    return (make_tree(depth - 1), make_tree(depth - 1))


def check_tree(node):
    if node is None:
        return 1
    return 1 + check_tree(node[0]) + check_tree(node[1])


def main():
    min_depth = 4
    max_depth = 15
    stretch_depth = max_depth + 1

    stretch = make_tree(stretch_depth)
    stretch_chk = check_tree(stretch)
    del stretch

    long_lived = make_tree(max_depth)
    total_chk = 0

    for depth in range(min_depth, max_depth + 1, 2):
        iterations = 1 << (max_depth - depth + min_depth)
        check = 0
        for _ in range(iterations):
            t = make_tree(depth)
            check += check_tree(t)
        total_chk += check

    long_chk = check_tree(long_lived)
    print(stretch_chk)
    print(total_chk)
    print(long_chk)


if __name__ == "__main__":
    main()
