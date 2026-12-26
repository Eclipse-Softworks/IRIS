// The product stays below 2^53 only in two halves, so it is taken apart.
function roll(d, n) {
    const high = Math.floor(d.state / 65536);
    const low = d.state % 65536;
    d.state = (((high * 1103515245) % 32768) * 65536 + low * 1103515245 + 12345) % 2147483648;
    d.rolls += 1;
    return Math.floor(d.state / 65536) % n;
}

const d = { state: 7, rolls: 0 };
let sum = 0;
for (let i = 0; i < 3000000; i++) {
    sum += roll(d, 1000);
}
console.log(sum);
console.log(d.rolls);
