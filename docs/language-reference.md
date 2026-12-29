# IRIS Language Reference

IRIS is a statically-typed, expression-oriented DSL designed for ML pipelines, data processing, and systems programming. It compiles to native code via LLVM IR.

---

## Table of Contents

1. [Basics](#basics)
2. [Types](#types)
3. [Bindings](#bindings)
4. [Functions](#functions)
5. [Control Flow](#control-flow)
6. [Collections](#collections)
7. [Strings](#strings)
8. [Records and Enums](#records-and-enums)
9. [Options and Results](#options-and-results)
10. [Closures](#closures)
11. [Traits and Impls](#traits-and-impls)
12. [Concurrency](#concurrency)
13. [Modules (bring)](#modules-bring)
14. [Builtins](#builtins)

---

## Basics

IRIS source files use the `.iris` extension. The entry point is a zero-argument function named `main` that returns `i64`:

```iris
def main() -> i64 {
    print("Hello, world!");
    return 0
}
```

Functions return via explicit `return expr` (conventional in entrypoints and examples), or evaluate to the value of their last tail expression when `return` and the trailing semicolon are omitted.

Statements are separated by semicolons `;` when they appear inside blocks and are not a final tail expression.

---

## Types

### Scalar types

| Type   | Description                        |
|--------|------------------------------------|
| `i64`  | 64-bit signed integer (default)    |
| `i32`  | 32-bit signed integer              |
| `f64`  | 64-bit float (double)              |
| `f32`  | 32-bit float                       |
| `bool` | Boolean (`true` / `false`)         |
| `str`  | UTF-8 string (heap-allocated)      |

### Compound types

| Type                   | Description                                  |
|------------------------|----------------------------------------------|
| `list<T>`              | Growable array                               |
| `map<str, T>`          | Hash map with string keys                    |
| `option<T>`            | Nullable wrapper (`some(v)` / `none`)        |
| `result<T, E>`         | Success/error wrapper (`ok(v)` / `err(e)`)   |
| `(T1, T2, ...)`        | Tuple                                        |
| `[T; N]`               | Fixed-size array (a value: assigning or passing one copies it) |
| `tensor<f32, [M, N]>`  | Multi-dimensional tensor                     |

### Type aliases

```iris
type Matrix = list<list<f64>>
```

---

## Bindings

```iris
val x = 42          // inferred immutable binding
var y = 0           // inferred mutable binding; can be reassigned
val z: f64 = 3.14   // with explicit type annotation
```

In tooling and docs, unannotated `val` and `var` declarations are both treated
as inferred bindings. Use an explicit annotation when the type should be part of
the source contract.

Reassigning a `var`:

```iris
var counter = 0
counter = counter + 1
```

A name lasts until the end of the block that declares it. An inner `val` or
`var` of the same name is another variable; the outer one is back when the
block ends.

A value that owns memory (`str`, lists, maps, most records) moves when it is
assigned, passed, pushed or sent: `h.name = s` leaves `s` unusable (E0382).
Write `s.clone()` to keep both.

---

## Functions

```iris
pub def add(a: i64, b: i64) -> i64 {
    return a + b
}
```

- `pub` makes a function visible when the file is brought into another file.
- Parameters have the form `name: type`.
- Return type follows `->`.
- Explicit `return expr` exits immediately and is used in entrypoints and examples; omitting it lets the final expression serve as a tail return value.
- A function returning `unit` (`-> unit`, or no `->` at all) gives back no value: its final expression, such as `println(s)` or an `if` of calls, runs for its effect, with or without a `;`.

### Async functions

```iris
bring std.http

async def page(url: str) -> str {
    when await http_fetch_async(url) { ok(r) => r.body, err(e) => "failed: " + e }
}
```

---

## Control Flow

### if / else

```iris
val label = if score > 0.5 { "positive" } else { "negative" }
```

`if` is an expression. Used as a value it needs an `else` (E0119), and both
branches must have the same type. Branches of two record types give a trait
object, when exactly one trait fits both; otherwise that is E0208. When nothing
uses the value, the branches may differ.

### while

```iris
var i = 0
while i < 10 {
    print(i);
    i = i + 1
}
```

### for (range loop)

```iris
for i in 0..10 {
    print(i);
}
```

### for (list or array)

```iris
for name in names { print(name) }      // name is a copy
for n in &mut counts { *n = *n + 1 }   // n is the element itself
```

### loop / break / continue

```iris
loop {
    val x = read_i64();
    if x == 0 { break }
}
```

### when (pattern matching)

Used with `choice` enums:

```iris
choice Direction { North, South, East, West }

val msg = when dir {
    Direction.North => "going north",
    Direction.South => "going south",
    _               => "other direction"
}
```

Also works with `option<T>`:

```iris
val result = when my_option {
    some(v) => v * 2,
    none    => 0
}
```

And `result<T, E>`:

```iris
val value = when my_result {
    ok(v)  => v,
    err(e) => { print(e); 0 }
}
```

Payloads can contain nested patterns, including literals and variants such
as `ok(some(7))` and `Op.Bin(Kind.Add, a, b)`. The first matching arm whose
guard passes wins. Here the second arm handles the remaining binary operations.

```iris
val total = when op {
    Op.Bin(Kind.Add, a, b) => a + b,
    Op.Bin(_, a, b) => a * b,
    Op.Leaf(v) => v,
}
```

A `when` must handle every value the type can have; otherwise it is E0210, and
the message names a missing one. A guard does not count, as it may be false.

Patterns:

| Pattern | Matches |
| --- | --- |
| `7`, `-1`, `"a"`, `'x'`, `true` | that value |
| `1..=9`, `0.5..=1.5` | a range |
| `LIMIT`, `lib.LIMIT` | the value of a constant |
| `n`, `_` | anything; `n` names it |
| `n @ 1..=9` | the pattern, and names the value |
| `A \| B` | either; both sides must name the same variables |
| `some(p)`, `ok(p)`, `Shape.Circle(p)` | the variant, and `p` its payload |
| `Point { x: 0, y }` | a record; fields left out are not looked at |
| `(p, q)` | a tuple |
| `[]`, `[a, b]`, `[first, ..rest]` | a list or array by its length |

A capitalised name that is no variant or constant is E0100, not a new variable:
a misspelt constant would match everything.

`if let`, `while let` and `val` take the same patterns:

```iris
if let some((name, n)) = entry { println(f"{name}: {n}") }
val (a, b) = pair
val some(first) = maybe     // stops with E0406 when `maybe` is none
```

The names of a pattern are copies of the parts. Matched with `&mut`, they are
the parts themselves, and a change stays in the value:

```iris
if let some(s) = &mut newest { s.offset = 0.5 }
when &mut state { State.Busy(n) => { *n = *n + 1 }, _ => {} }
```

A closure or a thread cannot use a name that is changed this way (E0128), and
a part with a `drop` cannot be changed and given away in the same arm (E0507).

### defer

```iris
def copy(from: str, to: str) {
    val file = open(from)
    defer close(file)
    // ...
}
```

A `defer` runs when the block it is in ends: at its last line, or by `return`,
`break`, `continue` or `?`. In a loop it runs on every pass. One that was not
reached does not run. Several run last first.

### return (early exit)

```iris
def find_first(xs: list<i64>, target: i64) -> i64 {
    var i = 0
    while i < list_len(xs) {
        if list_get(xs, i) == target { return i }
        i = i + 1
    }
    return -1
}
```

---

## Collections

### Lists

```iris
val nums = list()           // empty list<i64>
push(nums, 10);
push(nums, 20);
val n  = list_len(nums)     // 2
val v  = list_get(nums, 0)  // 10
list_set(nums, 0, 99);
val top = list_pop(nums)    // 99
```

### Maps

```iris
val m = map()
map_set(m, "key", 42);
val v = map_get(m, "key")       // some(42)
val found = map_contains(m, "key")  // true
map_remove(m, "key");
val n = map_len(m)
```

### Arrays (fixed-size)

```iris
val arr: [i64; 5] = [1, 2, 3, 4, 5]
val x = arr[2]       // load
arr[2] = 99          // store
```

### Tuples

```iris
val pair = (10, "hello")
val first  = pair.0     // 10
val second = pair.1     // "hello"
```

---

## Strings

```iris
val s = "hello"
val n = len(s)                      // 5
val t = concat(s, " world")         // "hello world"
val up = to_upper(s)               // "HELLO"
val low = to_lower(s)              // "hello"
val tr = trim("  hi  ")            // "hi"
val rep = repeat("ab", 3)          // "ababab"
val b = contains(s, "ell")         // true
val b2 = starts_with(s, "he")      // true
val b3 = ends_with(s, "lo")        // true
val num = to_str(42)               // "42"

// Slicing
val sub = slice(s, 1, 3)           // "el"

// Splitting / Joining
val parts = split("a,b,c", ",")    // list["a","b","c"]
val joined = join(parts, "-")      // "a-b-c"

// Finding (returns option<i64>)
val pos = find(s, "ll")            // some(2)
```

### String formatting

```iris
val msg = format("x={}, y={}", x, y)
```

An f-string interpolates any expression, whose own texts are written with `\"`, and a
`:` after it gives either a type to convert to or a format:

```iris
f"{x:.2f}"      // two decimals: 1.23
f"{x:8.2f}"     // the same, in a field eight characters wide
f"{n:>6}"       // to the right of six characters; `<` left, `^` centred
f"{n:06}"       // filled with zeros, after any minus sign
f"{name:<12}"   // text to the left of twelve characters
f"{n:f64}"      // a type converts, as `n to f64` does
```

A width with no alignment puts a number to the right and anything else to the
left. Widths count characters, not bytes. A format the compiler cannot read,
or anything else left after the expression, is a parse error.

---

## Records and Enums

### Records (structs)

```iris
record Point { x: f64, y: f64 }

def make_point(x: f64, y: f64) -> Point {
    return Point { x: x, y: y }
}

val p = make_point(1.0, 2.0)
val dist = sqrt(p.x * p.x + p.y * p.y)
```

A record can be generic. Its literal needs no type arguments: the values of the
fields decide them, and every field is checked against them.

```iris
record Node[T] { value: T, kids: list<Node<T>> = list() }

val tree = Node { value: 1, kids: [Node { value: 2 }] }
```

A record can contain itself inside an `option`, a `list` or a `map`, as `Node`
does. One that directly holds itself could never be finished, and is E0131.

### Enums (choice)

```iris
choice Color { Red, Green, Blue }

val c = Color.Green

val name = when c {
    Color.Red   => "red",
    Color.Green => "green",
    Color.Blue  => "blue"
}
```

---

## Options and Results

### option<T>

```iris
val a: option<i64> = some(42)
val b: option<i64> = none

val x = is_some(a)     // true
val v = unwrap(a)      // 42 (panics if none)

val safe = when a {
    some(n) => n,
    none    => 0
}
```

### result<T, E>

```iris
val r: result<i64, str> = ok(42)
val e: result<i64, str> = err("failed")

val success = is_ok(r)    // true
val value   = unwrap(r)   // 42

// ? propagation (inside a result-returning function)
def divide(a: i64, b: i64) -> result<i64, str> {
    if b == 0 { return err("division by zero") }
    return ok(a / b)
}

def half_and_double(a: i64, b: i64) -> result<i64, str> {
    val q = divide(a, b)?
    return ok(q * 2)
}
```

---

## Closures

```iris
val double = |x: i64| x * 2
val result = double(5)     // 10

// Multi-expression closure
val clamp = |x: i64, lo: i64, hi: i64| {
    if x < lo { lo } else { if x > hi { hi } else { x } }
}
```

Closures capture variables from their enclosing scope.

A function can return a closure, and the result of a call can be called
directly. A `(` that starts a new line begins a new expression instead.

```iris
def adder(n: i64) -> |i64| -> i64 {
    return |x: i64| x + n
}

val seven = adder(3)(4)    // 7
```

A closure takes exactly its parameters: `adder(3)(4, 5)` is error E0109.

A closure kept in a field, a list or program state is called where it is:
`(button.action)(1)`, `steps[0](x)`. A function is a value too, also one of a
brought file: `list_map(xs, lib.twice)`.

---

## Traits and Impls

```iris
trait Shape {
    def area(self) -> f64
}

record Circle { radius: f64 }

impl Shape for Circle {
    def area(self) -> f64 {
        return 3.14159 * self.radius * self.radius
    }
}

val c = Circle { radius: 5.0 }
val a = c.area()
```

An `impl` must have the methods of its trait, with the same parameters and
result; the compiler compares them where the `impl` is written.

Methods need no trait. Arguments can be named and have defaults, and a method
can be called as a function, `grow(&mut c, 2.0)`. `Self` is the type of the
`impl`. A method without `self` is called on the type:

```iris
impl Circle {
    def unit() -> Self { return Self { radius: 1.0 } }
    def grow(self: &mut Self, by: f64 = 1.0) { self.radius += by }
}

var c = Circle.unit()
c.grow(by = 2.0)
```

An `impl` can be for a generic type, for every `T` or for one, and a method can
have type parameters of its own:

```iris
impl Box[T] { def map[U](self: &Box<T>, f: &|T| -> U) -> Box<U> { ... } }
impl[T] Named for Box<T> { ... }
impl Box[str] { ... }
```

`dyn Trait` holds any type that implements the trait. A method that takes or
returns `Self`, other than as its receiver, cannot be called through it (E0117).

If both `left.iris` and `right.iris` declare a trait called `Measure`, use
`dyn left.Measure` or `dyn right.Measure` to select one. A local declaration
of `Measure` takes precedence. Without one, the bare name `dyn Measure` is
ambiguous (E0108) in either import order.

---

## Concurrency

### Channels

```iris
val ch = channel()
spawn {
    send(ch, 42);
}
val v = recv(ch)    // blocks until value arrives
```

### Parallel for

```iris
par for i in 0..1000 {
    heavy_work(i);
}
```

### Atomics

```iris
val counter = atomic(0)
atomic_store(counter, 100)
val v = atomic_load(counter)
atomic_add(counter, 1)
```

---

## Modules (bring)

### Stdlib modules

```iris
bring std.math
bring std.string
bring std.fs
bring std.time
bring std.testing
```

Available stdlib modules: `math`, `string`, `fmt`, `set`, `queue`, `heap`, `deque`, `bitset`, `iter`, `time`, `stochastic`, `path`, `fs`, `json`, `csv`, `http`, `kv`, `table`, `dataset`, `dataframe`, `os`, `ffi`, `crypto`, `async`, `testing`, `log`, `ml`, `nn`.

### File modules

```iris
bring "path/to/other.iris"
```

Only `pub` items can be used: `area(c)` or, with the file's name,
`other.area(c)`. A private one is E0100, or E0111 for a type. Inside the brought
file its own names come first, whatever the program calls its own.

---

## Builtins

### I/O

| Function         | Signature                  | Description                          |
|------------------|----------------------------|--------------------------------------|
| `print(v)`       | `(any) -> unit`            | Print the value's text (as `to_str` gives it) and a newline |
| `read_line()`    | `() -> str`                | Read a line from stdin               |
| `read_i64()`     | `() -> i64`                | Read a line as an integer; 0 if it is not one |
| `read_f64()`     | `() -> f64`                | Read a line as a float; 0 if it is not one    |

### Math

| Function          | Signature                          | Description              |
|-------------------|------------------------------------|--------------------------|
| `abs(x)`          | `(f64) -> f64`                     | Absolute value           |
| `sqrt(x)`         | `(f64) -> f64`                     | Square root              |
| `pow(base, exp)`  | `(f64, f64) -> f64`                | Power                    |
| `sin/cos/tan(x)`  | `(f64) -> f64`                     | Trig functions           |
| `exp(x)`          | `(f64) -> f64`                     | e^x                      |
| `log(x)`          | `(f64) -> f64`                     | Natural log              |
| `log2(x)`         | `(f64) -> f64`                     | Log base 2               |
| `floor/ceil(x)`   | `(f64) -> f64`                     | Rounding                 |
| `round(x)`        | `(f64) -> f64`                     | Round to nearest         |
| `sign(x)`         | `(f64) -> f64`                     | Sign (-1, 0, 1)          |
| `min(a, b)`       | `(f64, f64) -> f64`                | Minimum                  |
| `max(a, b)`       | `(f64, f64) -> f64`                | Maximum                  |
| `clamp(x, lo, hi)`| `(f64, f64, f64) -> f64`          | Clamp to range           |

### Strings

| Function                      | Signature                        | Description              |
|-------------------------------|----------------------------------|--------------------------|
| `len(x)`                      | `(str \| list<T> \| map<K, V>) -> i64` | Bytes of a string, elements of a list, entries of a map |
| `concat(a, b)`                | `(str, str) -> str`              | Concatenate              |
| `to_str(v)`                   | `(any) -> str`                   | The value's text (below) |
| `to_upper(s)` / `to_lower(s)` | `(str) -> str`                   | Case of ASCII letters; other characters unchanged |
| `trim(s)`                     | `(str) -> str`                   | Strip ASCII whitespace (space, `\t`, `\n`, `\r`, `\v`, `\f`) |
| `repeat(s, n)`                | `(str, i64) -> str`              | Repeat string            |
| `contains(s, sub)`            | `(str, str) -> bool`             | Substring check          |
| `starts_with(s, p)`           | `(str, str) -> bool`             | Prefix check             |
| `ends_with(s, p)`             | `(str, str) -> bool`             | Suffix check             |
| `slice(s, lo, hi)`            | `(str, i64, i64) -> str`         | Substring                |
| `find(s, sub)`                | `(str, str) -> option<i64>`      | Find index               |
| `split(s, delim)`             | `(str, str) -> list<str>`        | Split string            |
| `join(lst, delim)`            | `(list<str>, str) -> str`        | Join strings            |
| `format(fmt, ...)`            | `(str, ...) -> str`              | Format string (`{}`)    |

The text of a value is the same on both backends, whether from `to_str`,
`print`, `format` or an f-string. A string inside a container is quoted:
`[1, 2]`, `["a", "b"]`, `(1, "t")`, `some("x")`, `err("bad")`. A map's keys
are kept as text, so they are quoted and come in the order of that text:
`{"10": "ten", "2": "two"}`. A float with no fraction shows none (`1.0` is
`1`). A record, a choice and a fixed-size array have a text form, alone or
inside any container: `P { x: 1, s: "a" }`, `Mode.Busy`, `M.Pair("a", 1.5)`,
`[1, 2, 3]`. A record or choice is named as the program writes it, without the
module prefix or the generic arguments. A function and a handle (channel,
task, weak reference, atomic, mutex) have no text form: showing a value that
holds one is error E0202, which names that part.

### Lists

| Function                | Signature                        | Description              |
|-------------------------|----------------------------------|--------------------------|
| `list()`                | `() -> list<T>`                  | Create empty list        |
| `push(lst, v)`          | `(list<T>, T) -> unit`           | Append element           |
| `list_pop(lst)`         | `(list<T>) -> T`                 | Remove and return last   |
| `list_len(lst)`         | `(list<T>) -> i64`               | Length                   |
| `list_get(lst, i)`      | `(list<T>, i64) -> T`            | Get by index             |
| `list_set(lst, i, v)`   | `(list<T>, i64, T) -> unit`      | Set by index             |
| `list_sort(lst)`        | `(list<T>) -> unit`              | Sort in place, ascending; `T` a number, `bool` or `str` |
| `list_concat(a, b)`     | `(list<T>, list<T>) -> list<T>`  | Concatenate lists        |
| `list_slice(lst, lo, hi)`| `(list<T>, i64, i64) -> list<T>` | Sublist               |
| `list_contains(lst, v)` | `(list<T>, T) -> bool`           | Membership check         |

### Maps

| Function                | Signature                        | Description              |
|-------------------------|----------------------------------|--------------------------|
| `map()`                 | `() -> map<str, T>`              | Create empty map         |
| `map_set(m, k, v)`      | `(map, str, T) -> unit`          | Insert/update entry      |
| `map_get(m, k)`         | `(map, str) -> option<T>`        | Get by key               |
| `map_contains(m, k)`    | `(map, str) -> bool`             | Key exists               |
| `map_remove(m, k)`      | `(map, str) -> unit`             | Remove entry             |
| `map_len(m)`            | `(map) -> i64`                   | Number of entries        |

### Options and Results

| Function       | Description                                        |
|----------------|----------------------------------------------------|
| `some(v)`      | Wrap in `some`                                     |
| `none`         | The `none` value                                   |
| `is_some(opt)` | Returns `true` if the option holds a value         |
| `unwrap(opt)`  | Extracts the value, panics if `none`               |
| `ok(v)`        | Wrap in `ok`                                       |
| `err(e)`       | Wrap in `err`                                      |
| `is_ok(res)`   | Returns `true` if result is `ok`                   |

### Control

| Function       | Description                                        |
|----------------|----------------------------------------------------|
| `panic(msg)`   | Abort with an error message                        |
| `assert(cond)` | Panic if condition is false                        |
| `static_assert(cond, msg?)` | Check `cond` when the program compiles; a false one is error E0130. Nothing runs. `const_assert` is the same |

`static_assert` goes inside a function (any function: it is checked whether or
not the function runs). Its condition may use literals, `const` values and
`const def` calls; a value only known at run time is E0130, so check it with
`assert`.

```iris
const WORDS: i64 = 4
const SLOTS: i64 = WORDS * 4

def main() -> i64 {
    static_assert(SLOTS % 8 == 0, "SLOTS must be a multiple of 8")
    return 0
}
```

---

## CLI Reference

```
iris run file.iris              # compile + run through the LLVM/native pipeline
iris build file.iris -o out     # compile to native binary
iris test [file.iris]           # run test_ functions
iris --emit ir file.iris        # print IR
iris --emit llvm file.iris      # print LLVM IR
iris lsp                        # start LSP server (for editors)
iris pkg init                   # create iris.toml manifest
iris pkg add <name>             # add dependency
iris pkg install                # install dependencies
iris pkg publish --registry DIR # publish this version to a registry
iris pkg search <text>          # find registry packages
iris upgrade                    # install the latest release (SHA-256 checked)
```

`iris test` discovers zero-argument `test_*` functions. Integer tests pass on
`0`; boolean tests pass on `true`. An intentional compiler rejection can be
checked with `// iris-test: compile-fail` and an optional
`// iris-test: error=expected text` directive at the top of the source file.
