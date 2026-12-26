struct Dice {
    state: i64,
    rolls: i64,
}

fn roll(d: &mut Dice, n: i64) -> i64 {
    d.state = (d.state * 1103515245 + 12345) % 2147483648;
    d.rolls += 1;
    (d.state / 65536) % n
}

fn main() {
    let mut d = Dice { state: 7, rolls: 0 };
    let mut sum = 0;
    for _ in 0..3_000_000 {
        sum += roll(&mut d, 1000);
    }
    println!("{}\n{}", sum, d.rolls);
}
