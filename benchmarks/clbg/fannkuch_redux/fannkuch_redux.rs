fn main() {
    let n: usize = 10;
    let mut p = [0_i64; 10];
    let mut perm = [0_i64; 10];
    let mut count = [0_i64; 10];
    for i in 0..n {
        p[i] = i as i64;
    }

    let mut r = n;
    let mut perm_count: i64 = 0;
    let mut max_flips: i64 = 0;
    let mut checksum: i64 = 0;

    loop {
        while r != 1 {
            count[r - 1] = r as i64;
            r -= 1;
        }
        perm.copy_from_slice(&p);

        let mut flips = 0;
        let mut k = perm[0] as usize;
        while k != 0 {
            let mut lo = 0;
            let mut hi = k;
            while lo < hi {
                perm.swap(lo, hi);
                lo += 1;
                hi -= 1;
            }
            flips += 1;
            k = perm[0] as usize;
        }

        if flips > max_flips {
            max_flips = flips;
        }
        checksum += if perm_count % 2 == 0 { flips } else { -flips };

        loop {
            if r == n {
                println!("{checksum}");
                println!("{max_flips}");
                return;
            }
            let p0 = p[0];
            for i in 0..r {
                p[i] = p[i + 1];
            }
            p[r] = p0;
            count[r] -= 1;
            if count[r] > 0 {
                break;
            }
            r += 1;
        }
        perm_count += 1;
    }
}
