fn main() {
    let size: i64 = 2000;
    let inv = 2.0 / (size as f64);
    let mut total_in: i64 = 0;
    let mut xor_sum: i64 = 0;

    for y in 0..size {
        let ci = inv * (y as f64) - 1.0;
        for x in 0..size {
            let cr = inv * (x as f64) - 1.5;
            let (mut zr, mut zi, mut tr, mut ti) = (0.0, 0.0, 0.0, 0.0);
            let mut k = 0;
            while k < 50 && (tr + ti <= 4.0) {
                zi = 2.0 * zr * zi + ci;
                zr = tr - ti + cr;
                tr = zr * zr;
                ti = zi * zi;
                k += 1;
            }
            if tr + ti <= 4.0 {
                total_in += 1;
                xor_sum += y * size + x;
            }
        }
    }
    println!("{total_in}");
    println!("{xor_sum}");
}
