// Benchmark Game: Pidigits (the first 3,000 digits of pi, one after the other, with large whole numbers)
// Rust's library has no large whole numbers: the few steps that are needed are written out,
// with nine decimal digits to a group, the lowest group first.
use std::cmp::Ordering;

const GROUP: i64 = 1_000_000_000;

// Drops empty groups at the top. A number below zero has a highest group below zero.
fn tidy(a: &mut Vec<i64>) {
    while let Some(&top) = a.last() {
        if top != 0 && !(top == -1 && a.len() > 1) {
            break;
        }
        a.pop();
        if top != 0 {
            *a.last_mut().unwrap() -= GROUP;
        }
    }
}

// a = a * by + b * times
fn change(a: &mut Vec<i64>, by: i64, b: &[i64], times: i64) {
    let mut carry = 0;
    let mut i = 0;
    while i < a.len() || i < b.len() || carry != 0 {
        if i == a.len() {
            a.push(0);
        }
        let part = a[i] * by + b.get(i).copied().unwrap_or(0) * times + carry;
        if i >= b.len() && i == a.len() - 1 && part > -GROUP && part < GROUP {
            a[i] = part;
            break;
        }
        carry = part.div_euclid(GROUP);
        a[i] = part.rem_euclid(GROUP);
        i += 1;
    }
    tidy(a);
}

// b is not below zero
fn compare(a: &[i64], b: &[i64]) -> Ordering {
    if a.last().is_some_and(|&top| top < 0) {
        return Ordering::Less;
    }
    a.len().cmp(&b.len()).then_with(|| a.iter().rev().cmp(b.iter().rev()))
}

fn main() {
    let n = 3000;
    let (mut num, mut acc, mut den) = (vec![1], Vec::new(), vec![1]);
    let (mut k, mut odd, mut check, mut found) = (0, 1, 0, 0);
    let mut last = String::new();
    while found < n {
        k += 1;
        odd += 2;
        change(&mut acc, odd, &num, 2 * odd);
        change(&mut num, k, &[], 0);
        change(&mut den, odd, &[], 0);
        if compare(&acc, &num) == Ordering::Less {
            continue;
        }
        let mut rest = acc.clone();
        change(&mut rest, 1, &num, 3);
        let mut digit = 0;
        while compare(&rest, &den) != Ordering::Less {
            change(&mut rest, 1, &den, -1);
            digit += 1;
        }
        change(&mut rest, 1, &num, 1);
        if compare(&rest, &den) != Ordering::Less {
            continue;
        }
        check = (check * 31 + digit) % 1_000_000_007;
        found += 1;
        if found > n - 10 {
            last += &digit.to_string();
        }
        change(&mut acc, 10, &den, -10 * digit);
        change(&mut num, 10, &[], 0);
    }
    println!("{last}\n{check}");
}
