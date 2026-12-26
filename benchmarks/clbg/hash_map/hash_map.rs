use std::collections::HashMap;

fn main() {
    let mut m: HashMap<String, i64> = HashMap::new();
    for i in 0..200_000_i64 {
        let key = format!("k_{}", i % 20_000);
        let next = m.get(&key).copied().unwrap_or(0) + 1;
        m.insert(key, next);
    }
    let mut total: i64 = 0;
    for i in 0..20_000_i64 {
        let key = format!("k_{i}");
        total += m.get(&key).copied().unwrap_or(0);
    }
    println!("{total}");
    println!("{}", m.len());
}
