enum Tree {
    Leaf,
    Node(Box<Tree>, Box<Tree>),
}

fn make_tree(depth: i64) -> Tree {
    if depth <= 0 {
        Tree::Leaf
    } else {
        Tree::Node(Box::new(make_tree(depth - 1)), Box::new(make_tree(depth - 1)))
    }
}

fn check_tree(t: &Tree) -> i64 {
    match t {
        Tree::Leaf => 1,
        Tree::Node(l, r) => 1 + check_tree(l) + check_tree(r),
    }
}

fn main() {
    let min_depth: i64 = 4;
    let max_depth: i64 = 15;
    let stretch_depth = max_depth + 1;

    let stretch = make_tree(stretch_depth);
    let stretch_chk = check_tree(&stretch);
    drop(stretch);

    let long_lived = make_tree(max_depth);
    let mut total_chk: i64 = 0;

    let mut depth = min_depth;
    while depth <= max_depth {
        let iterations = 1_i64 << (max_depth - depth + min_depth);
        let mut check = 0;
        for _ in 0..iterations {
            let t = make_tree(depth);
            check += check_tree(&t);
        }
        total_chk += check;
        depth += 2;
    }

    let long_chk = check_tree(&long_lived);
    println!("{stretch_chk}");
    println!("{total_chk}");
    println!("{long_chk}");
}
