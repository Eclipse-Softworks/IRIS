//! Calls of C functions whose arguments are not all whole numbers, as
//! `ffi_dispatch_mixed` in `src/runtime/iris_runtime.c` makes them.

/// The most arguments that a call can pass. More than a function takes do no
/// harm: the caller owns the stack.
pub(super) const MOST_ARGS: usize = 24;

/// What a call gives back, as `iris_ffi_call_cell` numbers it.
pub(super) const NOTHING: i64 = 0;
pub(super) const I64: i64 = 1;
const I32: i64 = 2;
pub(super) const F64: i64 = 3;
const F32: i64 = 4;
const BOOL: i64 = 5;

/// Calls `f` with whole arguments: `None` when there are too many.
///
/// # Safety
/// `f` must be a C function that takes these arguments and gives an `R`, which
/// comes back in a register of its kind.
pub(super) unsafe fn call<R>(f: *const u8, args: &[i64]) -> Option<R> {
    if args.len() > MOST_ARGS {
        return None;
    }
    raw::<R>(f, args, 0)
}

/// Calls `f` with `slots`, eight bytes for each argument. Bit i of `reals` says
/// that argument i is a `double` or `float` (then in the low half of its slot).
/// The result comes back as the bits of its slot, or `None` when these arguments
/// cannot be passed.
///
/// # Safety
/// `f` must be a C function that takes these arguments and gives this back.
pub(super) unsafe fn call_mixed(
    f: *const u8,
    slots: &[i64],
    reals: i64,
    gives: i64,
) -> Option<i64> {
    if slots.len() > MOST_ARGS || !(NOTHING..=BOOL).contains(&gives) {
        return None;
    }
    let reals = reals & ((1 << slots.len()) - 1);
    Some(match gives {
        F64 => raw::<f64>(f, slots, reals)?.to_bits() as i64,
        F32 => f64::from(raw::<f32>(f, slots, reals)?).to_bits() as i64,
        _ => {
            let whole = raw::<i64>(f, slots, reals)?;
            match gives {
                NOTHING => 0,
                // The rest of the register is undefined for these two.
                I32 => i64::from(whole as i32),
                BOOL => i64::from(whole & 0xFF != 0),
                _ => whole,
            }
        }
    })
}

/// The place of an argument decides its register: the first four are in the whole
/// or the real register of that place, all others on the stack in slots of eight
/// bytes. More arguments than the function takes do no harm.
#[cfg(windows)]
unsafe fn raw<R>(f: *const u8, slots: &[i64], reals: i64) -> Option<R> {
    type I = i64;
    type D = f64;
    let mut a = [0i64; MOST_ARGS];
    a[..slots.len()].copy_from_slice(slots);
    let d = a.map(|bits| f64::from_bits(bits as u64));
    macro_rules! call {
        ($t0:ty, $t1:ty, $t2:ty, $t3:ty; $v0:ident, $v1:ident, $v2:ident, $v3:ident) => {{
            type F<R> = extern "C" fn(
                $t0,
                $t1,
                $t2,
                $t3,
                I,
                I,
                I,
                I,
                I,
                I,
                I,
                I,
                I,
                I,
                I,
                I,
                I,
                I,
                I,
                I,
                I,
                I,
                I,
                I,
            ) -> R;
            let f: F<R> = std::mem::transmute(f);
            f(
                $v0[0], $v1[1], $v2[2], $v3[3], a[4], a[5], a[6], a[7], a[8], a[9], a[10], a[11],
                a[12], a[13], a[14], a[15], a[16], a[17], a[18], a[19], a[20], a[21], a[22], a[23],
            )
        }};
    }
    Some(match reals & 15 {
        0 => call!(I, I, I, I; a, a, a, a),
        1 => call!(D, I, I, I; d, a, a, a),
        2 => call!(I, D, I, I; a, d, a, a),
        3 => call!(D, D, I, I; d, d, a, a),
        4 => call!(I, I, D, I; a, a, d, a),
        5 => call!(D, I, D, I; d, a, d, a),
        6 => call!(I, D, D, I; a, d, d, a),
        7 => call!(D, D, D, I; d, d, d, a),
        8 => call!(I, I, I, D; a, a, a, d),
        9 => call!(D, I, I, D; d, a, a, d),
        10 => call!(I, D, I, D; a, d, a, d),
        11 => call!(D, D, I, D; d, d, a, d),
        12 => call!(I, I, D, D; a, a, d, d),
        13 => call!(D, I, D, D; d, a, d, d),
        14 => call!(I, D, D, D; a, d, d, d),
        _ => call!(D, D, D, D; d, d, d, d),
    })
}

/// Whole and real arguments are counted apart, so their order does not matter as
/// long as all fit into registers. Whole ones alone may go on to the stack.
#[cfg(not(windows))]
unsafe fn raw<R>(f: *const u8, slots: &[i64], reals: i64) -> Option<R> {
    type I = i64;
    type D = f64;
    if reals == 0 && slots.len() > 6 {
        type F<R> = extern "C" fn(
            I,
            I,
            I,
            I,
            I,
            I,
            I,
            I,
            I,
            I,
            I,
            I,
            I,
            I,
            I,
            I,
            I,
            I,
            I,
            I,
            I,
            I,
            I,
            I,
        ) -> R;
        let mut a = [0i64; MOST_ARGS];
        a[..slots.len()].copy_from_slice(slots);
        let f: F<R> = std::mem::transmute(f);
        return Some(f(
            a[0], a[1], a[2], a[3], a[4], a[5], a[6], a[7], a[8], a[9], a[10], a[11], a[12], a[13],
            a[14], a[15], a[16], a[17], a[18], a[19], a[20], a[21], a[22], a[23],
        ));
    }
    const MOST: usize = if cfg!(target_arch = "aarch64") { 8 } else { 6 };
    let mut whole = [0i64; 8];
    let mut real = [0f64; 8];
    let (mut nw, mut nr) = (0, 0);
    for (i, slot) in slots.iter().enumerate() {
        if (reals >> i) & 1 == 1 {
            *real.get_mut(nr)? = f64::from_bits(*slot as u64);
            nr += 1;
        } else {
            *whole[..MOST].get_mut(nw)? = *slot;
            nw += 1;
        }
    }
    let (w, r) = (whole, real);
    #[cfg(target_arch = "aarch64")]
    {
        type F<R> = extern "C" fn(I, I, I, I, I, I, I, I, D, D, D, D, D, D, D, D) -> R;
        let f: F<R> = std::mem::transmute(f);
        Some(f(
            w[0], w[1], w[2], w[3], w[4], w[5], w[6], w[7], r[0], r[1], r[2], r[3], r[4], r[5],
            r[6], r[7],
        ))
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        type F<R> = extern "C" fn(I, I, I, I, I, I, D, D, D, D, D, D, D, D) -> R;
        let f: F<R> = std::mem::transmute(f);
        Some(f(
            w[0], w[1], w[2], w[3], w[4], w[5], r[0], r[1], r[2], r[3], r[4], r[5], r[6], r[7],
        ))
    }
}
