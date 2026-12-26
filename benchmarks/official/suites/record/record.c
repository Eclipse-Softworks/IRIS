#include <stdint.h>
#include <stdio.h>

typedef struct {
    int64_t state;
    int64_t rolls;
} Dice;

int64_t roll(Dice *d, int64_t n) {
    d->state = (d->state * 1103515245 + 12345) % 2147483648;
    d->rolls = d->rolls + 1;
    return (d->state / 65536) % n;
}

int main(void) {
    Dice d = {7, 0};
    int64_t sum = 0;
    for (int64_t i = 0; i < 3000000; i++) {
        sum += roll(&d, 1000);
    }
    printf("%lld\n%lld\n", (long long)sum, (long long)d.rolls);
    return 0;
}
