class Dice:
    __slots__ = ("state", "rolls")

    def __init__(self, state):
        self.state = state
        self.rolls = 0


def roll(d, n):
    d.state = (d.state * 1103515245 + 12345) % 2147483648
    d.rolls += 1
    return (d.state // 65536) % n


def main():
    d = Dice(7)
    total = 0
    for _ in range(3000000):
        total += roll(d, 1000)
    print(total)
    print(d.rolls)


main()
