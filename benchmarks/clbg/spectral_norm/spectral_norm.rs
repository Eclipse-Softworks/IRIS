#[inline(always)]
fn eval_a(i: i64, j: i64) -> f64 {
    let ij = i + j;
    1.0 / ((ij * (ij + 1)) / 2 + i + 1) as f64
}

fn mul_av(v: &[f64], av: &mut [f64]) {
    let n = v.len() as i64;
    for i in 0..n {
        let mut sum = 0.0;
        for j in 0..n {
            sum += eval_a(i, j) * v[j as usize];
        }
        av[i as usize] = sum;
    }
}

fn mul_atv(v: &[f64], atv: &mut [f64]) {
    let n = v.len() as i64;
    for i in 0..n {
        let mut sum = 0.0;
        for j in 0..n {
            sum += eval_a(j, i) * v[j as usize];
        }
        atv[i as usize] = sum;
    }
}

fn mul_atav(v: &[f64], tmp: &mut [f64], out: &mut [f64]) {
    mul_av(v, tmp);
    mul_atv(tmp, out);
}

fn main() {
    let n = 2000usize;
    let mut u = vec![1.0_f64; n];
    let mut v = vec![0.0_f64; n];
    let mut tmp = vec![0.0_f64; n];
    for _ in 0..10 {
        mul_atav(&u, &mut tmp, &mut v);
        mul_atav(&v, &mut tmp, &mut u);
    }
    let (mut vbv, mut vv) = (0.0_f64, 0.0_f64);
    for i in 0..n {
        vbv += u[i] * v[i];
        vv += v[i] * v[i];
    }
    let norm = (vbv / vv).sqrt();
    println!("{}", (norm * 1_000_000_000.0) as i64);
}
