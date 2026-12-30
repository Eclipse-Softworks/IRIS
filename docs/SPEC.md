# IRIS Language Specification

**IRIS 1.1 development specification · RC5 review**
**Updated 17 December 2026**

> This document defines the syntax, semantics, and type system of the IRIS
> programming language. It serves as the authoritative reference for compiler
> implementors, tool authors, and language users.

---

## Table of Contents

1. [Notation](#1-notation)
2. [Lexical Structure](#2-lexical-structure)
3. [Types](#3-types)
4. [Declarations](#4-declarations)
5. [Expressions](#5-expressions)
6. [Statements](#6-statements)
7. [Pattern Matching](#7-pattern-matching)
8. [Functions](#8-functions)
9. [Generics and Traits](#9-generics-and-traits)
10. [Modules and Imports](#10-modules-and-imports)
11. [Concurrency](#11-concurrency)
12. [Error Handling](#12-error-handling)
13. [Automatic Differentiation](#13-automatic-differentiation)
14. [Tensors and ML](#14-tensors-and-ml)
15. [Foreign Function Interface](#15-foreign-function-interface)
16. [Standard Library](#16-standard-library)
17. [Built-in Functions](#17-built-in-functions)
18. [Compiler Pipeline](#18-compiler-pipeline)
19. [Runtime Semantics](#19-runtime-semantics)
20. [Appendix A: Complete Grammar (BNF)](#appendix-a-complete-grammar-bnf)
21. [Appendix B: Reserved Words](#appendix-b-reserved-words)
22. [Appendix C: Operator Precedence](#appendix-c-operator-precedence)

---

## 1. Notation

This specification uses a modified BNF notation:

| Notation | Meaning |
|----------|---------|
| `keyword` | Terminal: literal text |
| `UPPER` | Non-terminal: defined elsewhere |
| `[ X ]` | Optional: zero or one occurrence of X |
| `{ X }` | Repetition: zero or more occurrences of X |
| `X \| Y` | Alternative: either X or Y |
| `( X )` | Grouping |
| `"text"` | Literal string |

---

## 2. Lexical Structure

### 2.1 Source Encoding

IRIS source files are UTF-8 encoded text. The file extension is `.iris`.

### 2.2 Whitespace and Comments

Whitespace (spaces, tabs, newlines, carriage returns) separates tokens and is
otherwise insignificant.

Line comments begin with `//` and extend to the end of the line:

```iris
// This is a comment
def main() -> i64 { return 0 }  // inline comment
```

Block comments `/* ... */` are supported and may be nested.

### 2.3 Keywords

The following identifiers are reserved as keywords:

```
def     val     var     let      return  if      else    while
break   continue bring  when     match   choice  for     in
async   await   const   type     trait   impl    pub     extern
with    dyn     resume  try      catch   raise   move    unsafe
defmacro  true  false
```

The following are **contextual keywords**: each introduces one construct
and is an ordinary name everywhere else (a variable, parameter, field or
function may be called `record`, `to` or `select`).

| Word | Keyword when |
|---|---|
| `record`, `model`, `mod` | it begins an item at the top level (or in a `mod` body): `record Name {` |
| `effect` | it begins an `effect` declaration, or follows a function's return type: `-> i64 effect alloc` |
| `loop` | it begins a statement followed by `{` or by a label and `{` |
| `spawn` | it begins a statement followed by `{`, or by `(group)` and `{` |
| `par` | it begins a statement followed by `for` |
| `defer`, `yield` | it begins a statement and the next token begins an expression (not `=`, `.`, `[`, an operator, `;`) |
| `select` | it begins a statement followed by `{` or `!` |
| `to` | it follows a complete expression: `x to f64` |
| `by` | it follows the range of a `for`: `for i in 0..n by 2` |
| `layer`, `input`, `output` | inside a `model { }` block |

### 2.4 Type Keywords

```
f32  f64  i32  i64  i8  u8  u32  u64  usize  bool  tensor  str
```

### 2.5 Literals

#### Integer Literals

Decimal digits, or `0x` or `0b` and digits of that base. `_` may separate
digits:

```
0    42    1_000_000    0xFF    0b1010
```

A literal has the integer type wanted where it stands: the type of an
annotation, a parameter, a field or the other operand. Without one it is an
`i64`. A value the type cannot hold is error E0124: `val a: u8 = 256`.

A decimal literal is at most 9223372036854775807. `-9223372036854775808` is
accepted as one number. A hexadecimal or binary literal of 64 bits gives the
bits, so `0xFFFF_FFFF_FFFF_FFFF` is the largest `u64`, and `-1` as an `i64`.

#### Floating-Point Literals

A sequence of digits containing a decimal point, with an optional exponent:

```
3.14    0.5    1.0e10    2.5E3    1.0e-5
```

An `f64`, or an `f32` where one is wanted.

#### Boolean Literals

```
true    false
```

#### String Literals

Enclosed in double quotes. The following escape sequences are supported:

| Escape | Character |
|--------|-----------|
| `\n` | Newline (LF) |
| `\t` | Horizontal tab |
| `\r` | Carriage return |
| `\\` | Backslash |
| `\"` | Double quote |

```iris
"hello world"
"line1\nline2"
"tab\there"
```

#### Interpolated String Literals (f-strings)

Prefixed with `f`, containing `{identifier}` interpolation placeholders:

```iris
val name = "IRIS"
val greeting = f"Hello, {name}!"  // "Hello, IRIS!"
```

Each `{ident}` is replaced by `to_str(ident)` at compile time, and
adjacent segments are joined with `concat`.

> **Note:** Only simple identifiers are allowed inside `{}` — field access
> expressions like `{point.x}` are not supported. Extract to a local
> binding first:
>
> ```iris
> val x = point.x
> val msg = f"x = {x}"
> ```

### 2.6 Operators and Punctuation

#### Two-Character Tokens

```
->   ==   !=   <=   >=   =>   &&   ||   ..   ..=
```

#### Single-Character Tokens

```
(  )  {  }  [  ]  <  >  ,  :  ;  =  +  -  *  /  %  !  .  |  ?  @
```

### 2.7 Identifiers

An identifier starts with an ASCII letter or underscore, followed by zero or
more ASCII letters, digits, or underscores:

```
IDENT := [a-zA-Z_][a-zA-Z0-9_]*
```

Identifiers are case-sensitive. `foo`, `Foo`, and `FOO` are distinct.

---

## 3. Types

### 3.1 Scalar Types

| Type | Size | Description |
|------|------|-------------|
| `i8` | 8-bit | Signed integer |
| `u8` | 8-bit | Unsigned integer |
| `i32` | 32-bit | Signed integer |
| `u32` | 32-bit | Unsigned integer |
| `i64` | 64-bit | Signed integer (default integer type) |
| `u64` | 64-bit | Unsigned integer |
| `usize` | Pointer-width | Unsigned size type |
| `f32` | 32-bit | IEEE 754 single-precision float |
| `f64` | 64-bit | IEEE 754 double-precision float (default float type) |
| `bool` | 1-bit logical | Boolean: `true` or `false` |

### 3.2 String Type

```
str
```

UTF-8 encoded, immutable, heap-allocated string. String values support
comparison (`==`, `!=`) and concatenation via `concat()`.

### 3.3 Tensor Type

```
tensor<DTYPE, [DIM, DIM, ...]>
```

A multi-dimensional array with a fixed element type and shape. Dimensions
may be literal integers or symbolic names:

```iris
tensor<f32, [3, 4]>       // 3x4 matrix of f32
tensor<f64, [M, K]>       // symbolic dimensions M and K
tensor<f32, [batch, 784]> // named batch dimension
```

### 3.4 Array Type

```
[ELEM_TYPE; LENGTH]
```

A fixed-length, stack-allocated array:

```iris
[i64; 5]      // array of 5 i64 values
[f32; 10]     // array of 10 f32 values
```

### 3.5 Tuple Type

```
(TYPE, TYPE, ...)
```

An ordered, heterogeneous, fixed-size collection:

```iris
(i64, f64, bool)          // a 3-tuple
(str, i64)                // a 2-tuple (pair)
```

Elements are accessed by zero-based index: `val x = t.0`.

The type `unit`, also written `()`, has one value: `()`. A function without a return type
gives it.

### 3.6 Record Type (Struct)

```
record NAME { FIELD: TYPE, FIELD: TYPE, ... }
```

A named product type with named fields:

```iris
record Point { x: f64, y: f64 }
```

Fields are accessed with dot notation: `point.x`.

### 3.7 Enum Type (Choice)

```
choice NAME { VARIANT, VARIANT(TYPE, ...), ... }
```

A tagged union (sum type). Variants may carry payload data:

```iris
choice Shape { Circle, Square, Triangle }
choice Option { Some(i64), None }
choice Result { Ok(i64), Err(str) }
```

Enum values are constructed with `EnumName.Variant` or `EnumName.Variant(args)`.

### 3.8 Option Type

```
option<T>
```

Built-in optional type equivalent to `Some(T) | None`:

- `some(value)` — wraps a value
- `none` — absence of value

Supports the `?` operator for early return (see §12).

### 3.9 Result Type

```
result<T, E>
```

Built-in error-handling type:

- `ok(value)` — success value of type `T`
- `err(error)` — error value of type `E`

`result<unit, E>` is for work that succeeds without a value: `ok(())`, matched by `ok(())` or
`ok(_)`.

If nobody looks at a `result`, the compiler warns (W0007); `val _ = save()` says that it does not
matter. If `main` returns an `err`, the program writes `error: ` and the error to standard error
and ends with exit code 1. A whole number from `main` is the exit code, and anything else is 0.
`main` is not `async` and has no parameters (E0133).

Supports the `?` operator for error propagation (see §12).

### 3.10 Channel Type

```
channel<T>
```

A FIFO concurrent message-passing channel (see §11).

### 3.11 Atomic Type

```
atomic<T>
```

A lock-free atomically-accessible scalar value (see §11).

### 3.12 Mutex Type

```
mutex<T>
```

A mutex-protected value for shared mutable state (see §11).

### 3.13 Grad Type

```
grad<T>
```

A dual number for forward-mode automatic differentiation. Carries both a
primal value and a derivative (see §13).

### 3.14 Sparse Type

```
sparse<T>
```

A sparse representation of a tensor or array, storing only non-zero elements
(see §14).

### 3.15 List Type

```
list<T>
```

A dynamic, heap-allocated, growable sequence:

```iris
val nums: list<i64> = list()
push(nums, 42)
```

A list and a map are held by reference. A change is seen under every name that
the value has: `val row = rows[0]; push(row, 1)` changes the list in `rows`.
`xs.clone()` makes a list of its own.

### 3.16 Map Type

```
map<K, V>
```

A hash map from keys of type `K` to values of type `V`:

```iris
val ages: map<str, i64> = map()
map_set(ages, "alice", 30)
```

A key may be of any type that has `==`. `map_keys`, `map_values` and
`map_entries` list the entries in a fixed order that does not depend on when
they were added: keys that are numbers by size, others by their text. Keys whose
type has a `drop` cannot be listed.

### 3.17 Function Type

```
|PARAM_TYPES| -> RETURN_TYPE
```

The type of a function value or closure:

```iris
|i64| -> i64             // takes i64, returns i64
|i64, bool| -> str       // takes i64 and bool, returns str
```

### 3.18 Type Aliases

```
type Name = ExistingType
```

Gives a type a second name. The two are the same type everywhere:

```iris
type Matrix = tensor<f64, [3, 3]>
type Pair = (i64, i64)
```

An alias may be used before its declaration and may name another alias, but not
itself (E0103). It takes no parameters. Another file can use it only when it is
`pub`.

---

## 4. Declarations

### 4.1 Function Declaration

```
[pub] [async] def NAME[TYPE_PARAMS](PARAMS) [-> RETURN_TYPE] BLOCK
```

```iris
def add(a: i64, b: i64) -> i64 { return a + b }
pub def square(x: f64) -> f64 { return x * x }
async def fetch(url: str) -> str { /* ... */ }
def greet(name: str) { println("hello " + name); }   // returns unit
```

Without `-> RETURN_TYPE` a function returns `unit`. A function with a return
type must return a value on every path (E0116); a `return` without a value is
an error there (E0209).

Parameters may have default values:

```iris
def greet(name: str = "world") -> str { return concat("Hello, ", name) }
```

### 4.2 Record Declaration

```
[pub] record NAME { FIELD: TYPE, FIELD: TYPE, ... }
```

```iris
record Point { x: f64, y: f64 }
pub record Color { r: i64, g: i64, b: i64 }
```

### 4.3 Enum Declaration

```
[pub] choice NAME { VARIANT [( TYPES )], ... }
```

```iris
choice Direction { North, South, East, West }
choice Expr { Num(i64), Add(i64, i64) }
```

### 4.4 Constant Declaration

```
[pub] const NAME [: TYPE] = EXPR
```

```iris
const PI: f64 = 3.14159265358979
const MAX_SIZE = 1024
```

Constants are evaluated at compile time and must be literal values or
constant expressions. A declared type is checked, and the constant has it:
`const LIMIT: u8 = 256` is an error.

### 4.5 Type Alias Declaration

```
[pub] type NAME = TYPE
```

```iris
type Vec3 = (f64, f64, f64)
```

### 4.6 Trait Declaration

```
trait NAME { METHOD_SIG METHOD_SIG ... }
```

```iris
trait Printable {
    def to_string(self: Self) -> str
}
```

### 4.7 Impl Declaration

```
impl TRAIT_NAME for TYPE_NAME { METHOD_DEF ... }
```

```iris
impl Printable for Point {
    def to_string(self: Point) -> str {
        return concat(concat(to_str(self.x), ", "), to_str(self.y))
    }
}
```

### 4.8 Extern Function Declaration

```
extern def NAME(PARAMS) -> RETURN_TYPE
```

Declares a C-linkage function defined outside the IRIS source:

```iris
extern def puts(s: str) -> i64
```

### 4.9 Visibility

The `pub` keyword makes a declaration visible to importing modules. Without
`pub`, declarations are module-private. Applicable to: `def`, `record`,
`choice`, `const`, `type`.

Using a private declaration of another module is a compile-time error, also
when the module is named, as in `math.helper()`: E0111 for a type and E0100
for anything else.

A module sees its own declarations, then those of the modules it brings, the
first brought first, then what these bring. It does not see those of a module
that brings it, or of one it does not bring (E0100). When two of the modules it
brings declare a name, the compiler warns where the bare name is used (W0006).

---

## 5. Expressions

All expressions produce a value. IRIS is expression-oriented: blocks,
if/else, and when are all expressions.

### 5.1 Literal Expressions

```iris
42            // i64
3.14          // f64
true          // bool
"hello"       // str
f"x = {x}"   // interpolated str
```

### 5.2 Identifier Expression

A bare identifier evaluates to the value of the binding in scope:

```iris
val x = 10
x              // evaluates to 10
```

### 5.3 Binary Operations

```
EXPR OP EXPR
```

Arithmetic: `+`, `-`, `*`, `/`, `%`
Comparison: `==`, `!=`, `<`, `<=`, `>`, `>=`
Logical: `&&` (short-circuit AND), `||` (short-circuit OR)

Both operands have the same type. An operator the type does not have is error
E0202:

| Operator | Types |
|----------|-------|
| `+` `-` `*` `/` `%` | integers and floats |
| `+` `-` `*` `/` | `grad<T>`, also with a number on one side; tensors |
| `+` | `str` and `list<T>` (join) |
| `*` | `str` with an `i64` (repeat) |
| `==` `!=` | every type except functions, handles such as channels, tensors, and types that hold one of these |
| `<` `<=` `>` `>=` | numbers, `bool`, `str`, `grad<T>`, choices whose variants hold nothing, in the order they are declared, and tuples of these, compared from the first element on |

A record or choice can implement more operators with a trait, such as `impl Add
for V`. An `impl Ord` needs only `lt`: `>`, `<=` and `>=` follow from it unless it
has methods for them. `list_sort`, `list_sorted`, `list_min` and `list_max` order by `<`, that of
an `impl Ord` too, and equal elements keep their order.

### 5.4 Unary Operations

```
-EXPR     // arithmetic negation
!EXPR     // boolean NOT
```

`-` works on signed integers, floats, `grad<T>` and tensors.

### 5.5 Function Call

```
NAME(ARGS)
```

```iris
add(1, 2)
print("hello")
sqrt(2.0)
```

### 5.6 Method Call

```
EXPR.METHOD(ARGS)
```

```iris
point.distance(other)
```

### 5.7 Field Access

```
EXPR.FIELD
```

```iris
point.x
color.r
```

### 5.8 Tuple Index

```
EXPR.INDEX
```

```iris
val t = (10, 20, 30)
t.0    // 10
t.2    // 30
```

### 5.9 Array/Tensor Index

```
EXPR[INDEX, INDEX, ...]
```

```iris
arr[0]
matrix[i, j]
```

### 5.10 Cast Expression

```
EXPR to TYPE
```

```iris
val x: i32 = 42 to i32
val y: f64 = x to f64
```

A cast converts between number types and `bool`:

- To an integer type, an integer keeps its low bits: `300 to u8` is 44 and
  `-1 to u32` is 4294967295.
- A float loses its fraction. A float outside the type becomes the nearest value
  of the type, and `NaN` becomes 0.
- To `bool`, every number but 0 is `true`.

Any other cast is error E0202. `to_str` gives a text, and `parse_i64` and
`parse_f64` read one.

### 5.11 If Expression

```
if COND BLOCK { else if COND BLOCK } [else BLOCK]
```

`if` is an expression. The branches must have the same type:

```iris
val abs_x = if x < 0 { -x } else { x }
val sign = if x > 0 { "positive" } else if x < 0 { "negative" } else { "zero" }
```

An `if` without `else` is a statement. Used as a value, it is error E0119, and a
function that ends with one without returning a value is error E0116.

### 5.12 Block Expression

```
{ STMTS... TAIL_EXPR }
```

The value of a block is the value of its tail expression (the last expression
not followed by `;`):

```iris
val result = {
    val a = 10;
    val b = 20;
    a + b          // tail expression — block value is 30
}
```

### 5.13 When Expression

```
when SCRUTINEE { PATTERN => EXPR, ... }
```

Pattern matching (see §7).

### 5.14 Struct Literal

```
NAME { FIELD: EXPR, ... }
```

```iris
val p = Point { x: 1.0, y: 2.0 }
```

### 5.15 Array Literal

```
[EXPR, EXPR, ...]
```

```iris
val arr = [1, 2, 3, 4, 5]
```

### 5.16 Tuple Literal

```
(EXPR, EXPR, ...)
```

```iris
val pair = (42, "hello")
```

### 5.17 Lambda (Closure)

```
|PARAM: TYPE, ...| BODY_EXPR
```

```iris
val double = |x: i64| x * 2
val add = |a: i64, b: i64| a + b
```

A closure works on copies of the variables around it, so assigning to one of
them changes only the copy; the compiler warns about it (W0005). Lists, maps and
`&mut` parameters are references, and a change made through them is seen outside.
The same goes for the body of a `spawn` and a `par for`.

Where a closure that returns `unit` is wanted, one may end with a call:
`|x: f64| { println(x) }`.

### 5.18 Try Expression

```
EXPR?
```

Propagates errors from `option<T>` or `result<T,E>` values (see §12).

### 5.19 Await Expression

```
await EXPR
```

Awaits an asynchronous computation (see §11).

### 5.20 Operator Precedence

From highest to lowest:

| Level | Operators | Associativity |
|-------|-----------|---------------|
| 1 | `.` `[...]` `(...)` `?` (postfix) | Left |
| 2 | `-` `!` `&` `&mut` `*` (prefix) | Right |
| 3 | `to` (cast) | Left |
| 4 | `*` `/` `%` | Left |
| 5 | `+` `-` | Left |
| 6 | `==` `!=` `<` `<=` `>` `>=` | Left |
| 7 | `&&` | Left |
| 8 | `\|\|` | Left |

So `a + b to f64` converts `b` only, and `(a + b) to f64` the sum. `??` belongs to the
value right before it and takes the whole expression after it as the default:
`2 * x ?? 3 + 1` is `2 * (x ?? (3 + 1))`.

---

## 6. Statements

Statements appear inside blocks. They are separated by `;` or newlines.

A line break ends a statement wherever the expression before it is complete:

```iris
var xs: list<i64> = list()
push(xs, 1)
push(xs, 2)        // two statements; no `;` needed
```

An expression continues onto the next line only when the next line cannot
start a statement on its own: a binary operator, `.`, or an open argument
list. A `(` or `[` at the start of a line starts a new expression; it does
not call or index the value on the line before:

```iris
val k = 7 % n
(k, n)             // a tuple, not a call of `n`
```

`;` is still accepted everywhere and needed to put two statements on one
line: `val a = 1; val b = 2`. Without it the program is rejected (E0005).
IRIS has no operators `&`, `|`, `^`, `<<` and `>>` between two values; use
`band`, `bor`, `bxor`, `shl` and `shr`. It has no `**` either (E0005): the power is
`pow(x, y)`, and `a * *b` multiplies by what the reference `b` points to. The last expression of a block, with no `;` after it, is the block's
value.

### 6.1 Immutable Binding (val)

```
val NAME [: TYPE] = EXPR;
```

```iris
val x = 42;
val name: str = "IRIS";
```

Once bound, `val` bindings cannot be reassigned.

### 6.2 Mutable Binding (var)

```
var NAME [: TYPE] = EXPR;
```

```iris
var count = 0;
count = count + 1;
```

### 6.3 Assignment

```
TARGET = EXPR;
```

Only valid for `var` bindings, array elements, and struct fields:

```iris
var x = 0;
x = 10;
arr[0] = 42;
point.x = 3.14;
```

### 6.4 Tuple Destructuring

```
val (NAME, NAME, ...) = EXPR;
```

```iris
val (a, b) = (10, 20);
```

### 6.5 While Loop

```
while COND { BODY }
```

```iris
var i = 0;
while i < 10 {
    print(to_str(i));
    i = i + 1;
}
```

### 6.6 Loop (Infinite)

```
loop { BODY }
```

Exit with `break`. Skip iteration with `continue`.

### 6.7 For Range Loop

```
for VAR in START..END { BODY }
```

Iterates `VAR` from `START` (inclusive) to `END` (exclusive):

```iris
for i in 0..10 { print(to_str(i)); }
```

### 6.8 For-Each Loop

```
for VAR in LIST_EXPR { BODY }
```

Iterates over elements of a list:

```iris
val items = list();
push(items, 1); push(items, 2); push(items, 3);
for item in items { print(to_str(item)); }
```

`VAR` is bound to a copy of the element. When `LIST_EXPR` is `&mut PLACE`, or a
variable of type `&mut list<T>` or `&mut [T; N]`, `VAR` refers to the element
itself: `*VAR = EXPR` and `VAR.field = EXPR` change the list or array.

### 6.9 Parallel For

```
par for VAR in START..END { BODY }
```

Parallel range loop — iterations may execute concurrently (see §11).

### 6.10 Spawn

```
spawn { BODY }
```

Launches a concurrent task (see §11).

### 6.11 Return

```
return [EXPR] [;]
```

Early return from a function. The trailing semicolon is optional. Public
entrypoints conventionally use `return 0` to make successful process exit
explicit. If `EXPR` is omitted, the compiler emits the function's empty return.

### 6.12 Break and Continue

```
break;
continue;
```

`break` exits the immediately enclosing `while`, `loop`, or `for`.
`continue` skips to the next iteration.

---

## 7. Pattern Matching

The `when` expression performs exhaustive pattern matching:

```iris
when scrutinee {
    PATTERN [if GUARD] => EXPR,
    PATTERN => EXPR,
    ...
}
```

### 7.1 Pattern Types

| Pattern | Syntax | Matches |
|---------|--------|---------|
| Enum variant | `EnumName.Variant` | Tag-only variant |
| Enum with payload | `EnumName.Variant(a, b)` | Variant, binds payload to `a`, `b` |
| Option some | `some(x)` | `option` containing a value |
| Option none | `none` | Empty `option` |
| Result ok | `ok(x)` | `result` success |
| Result err | `err(e)` | `result` error |
| Integer literal | `0`, `1`, `42` | Exact integer match |
| Boolean literal | `true`, `false` | Exact boolean match |
| String literal | `"hello"` | Exact string match |
| Tuple | `(a, b)` | Destructures a tuple, binds elements |
| Range | `1..=5` | Inclusive integer range |
| Wildcard | `_` | Matches anything (catch-all) |

### 7.2 Guards

A guard expression follows the pattern with `if`:

```iris
when x {
    n if n > 0 => "positive",
    n if n < 0 => "negative",
    _ => "zero",
}
```

> **Implementation note (v1.0.0-rc1):** Guard expressions are fully supported and
> integrated natively at runtime in both JIT and compiled binary builds.

### 7.3 Changing the Matched Value

The names of a pattern are bound to copies of the parts. When the scrutinee is
`&mut PLACE`, or a variable that is a `&mut` reference, each name refers to its
part of the matched value instead. Assigning to the part (`*x = EXPR`), to
something in it (`x.field = EXPR`), or lending it (`&mut x`, a method with
`self: &mut Self`) changes the matched value. This holds for `when`, `if let`
and `while let`, in guards, and at any depth of the pattern, except for the
rest of a slice pattern (`..rest`), which is a list of its own.

- A closure, `spawn` or `par for` body cannot use a name whose part is changed (E0128).
- A changed part whose type has a destructor cannot be moved out (E0507).
- If the value has become another variant when a name is used, the program stops with E0406.

### 7.4 Exhaustiveness

The compiler checks that all possible values are covered, inside payloads,
records, tuples and lists too. If a `when` expression is non-exhaustive, a
compile-time error (E0210) names a value that no arm matches. An arm with a
guard does not count as covering its pattern. Use `_` as a catch-all pattern.

---

## 8. Functions

### 8.1 Function Definition

```iris
def function_name(param1: Type1, param2: Type2) -> ReturnType {
    // body
    return expr
}
```

Use `return expr` to return a value from a function (the final tail expression
in a block without a trailing `;` is also returned implicitly).

### 8.2 Recursion

Functions may call themselves recursively:

```iris
def fib(n: i64) -> i64 {
    if n <= 1 { return n } else { return fib(n - 1) + fib(n - 2) }
}
```

### 8.3 Higher-Order Functions

Functions can accept and return function values:

```iris
def apply(f: |i64| -> i64, x: i64) -> i64 { return f(x) }

def main() -> i64 {
    val double = |x: i64| x * 2;
    return apply(double, 21)    // 42
}
```

### 8.4 Default Parameters

```iris
def greet(name: str = "world") -> str {
    return concat("Hello, ", name)
}
```

Parameters with defaults must appear after parameters without defaults.

### 8.5 Async Functions

```iris
async def fetch_data(url: str) -> str {
    // asynchronous operations
    return http_get(url)
}
```

A call of an async function gives a `task<T>`, described in §11.7.

### 8.6 Attributes

Functions may be annotated with `@attribute`:

```iris
@differentiable
def f(x: grad<f64>) -> grad<f64> { return x * x }
```

---

## 9. Generics and Traits

### 9.1 Generic Functions

Type parameters are declared in square brackets:

```iris
def identity[T](x: T) -> T { return x }
def pair[A, B](a: A, b: B) -> (A, B) { return (a, b) }
```

Generic functions are monomorphized: the compiler generates a specialized
version for each concrete type used at call sites.

### 9.2 Trait Definition

Traits define a set of method signatures that types must implement:

```iris
trait Printable {
    def to_string(self: Self) -> str
}

trait Comparable {
    def compare(self: Self, other: Self) -> i64
}
```

### 9.3 Trait Implementation

```iris
impl Printable for Point {
    def to_string(self: Point) -> str {
        return format("({}, {})", self.x, self.y)
    }
}
```

---

## 10. Modules and Imports

### 10.1 File-Based Modules

Each `.iris` file is a module. The module name is derived from the filename.

### 10.2 Import Syntax

```
bring MODULE_PATH
```

Three forms:

```iris
bring std.math            // stdlib module
bring std.string          // stdlib module
bring "path/to/file.iris" // file-relative import
bring other_module        // project-local module
```

### 10.3 Using Imported Symbols

After `bring`, public symbols are accessed with dot notation:

```iris
bring std.math

def main() -> i64 {
    val g = math.gcd(24, 36);
    return g
}
```

The module name may be left out: `gcd(24, 36)`. If two of the modules brought
have the name, it is that of the first one, and the compiler warns (W0006).

### 10.4 Public Exports

Only declarations marked `pub` are visible to importing modules:

```iris
// math.iris
pub def square(x: i64) -> i64 { return x * x }
def helper() -> i64 { return 42 }          // private — not importable
```

---

## 11. Concurrency

### 11.1 Channels

```iris
val ch = channel()         // create a channel
send(ch, 42)               // send a value
val msg = recv(ch)         // receive (blocking)
val maybe = chan_try_recv(ch)  // non-blocking receive (returns option)
val n = chan_len(ch)        // number of buffered messages
```

### 11.2 Spawn

```iris
spawn {
    // runs concurrently
    send(ch, compute_result())
}
```

`spawn` launches a concurrent task. Communication between tasks is done
through channels. `spawn(group) { ... }` launches the task under a structured
`task_group`.

Task groups are structured concurrency scopes:

```iris
bring std.async

val group = new_task_group()
spawn(group) {
    if !cancellation_requested() {
        send(ch, compute_result())
    }
}
task_group_cancel(group);
task_group_join(group);
```

Native task-group children use the same bounded executor as ungrouped `spawn`
and `async def`. `task_group_join` closes the group and waits until all active
children finish; while waiting it may execute queued work itself so nested
scheduling can make progress. `task_group_cancel` requests cooperative
cancellation. Tasks queued after cancellation skip their body at entry; already
running tasks should poll `cancellation_requested()` at bounded intervals. The
runtime deterministically releases boxed spawn captures on both the normal and
cancelled paths.

### 11.3 Parallel For

```iris
par for i in 0..n {
    output[i] = input[i] * 2.0
}
```

Iterations execute concurrently, so each must be independent. One may write the
element of a tensor, or of a list of numbers, at its own index, or its own row of
a list of such lists. Any other change of what the iterations share is a
compile-time error (E0108).

### 11.4 Atomics

```iris
val counter = atomic(0)
atomic_store(counter, 10)
val v = atomic_load(counter)
atomic_add(counter, 1)

val level: atomic<u8> = atomic(250)
atomic_add(level, 6)              // stops the program: 256 is no u8 (E0409)
```

An `atomic` holds a number of any type, a `bool` or another value; without an
annotation it is an `atomic<i64>` or `atomic<f64>`. `atomic_add` takes and gives
numbers and returns the sum.

A `var` at the top level is program state. It gets its first value before `main`
and has no lock. State that one thread changes while another may use it is a
compile-time error (E0108): make it an `atomic`, or keep it in a `mutex`, which
gives the value to one thread at a time.

```iris
var log: mutex<list<str>> = mutex_new(list())

def note(line: str) {
    val lines = mutex_lock(log)
    push(lines, line)
    mutex_unlock(log)
}
```

### 11.5 Select

```iris
val ready = select(ch1, ch2, ch3)    // the position of a channel with a value

select {
    n = numbers => { println(n) },   // receives from `numbers`
    s = names => { println(s) },
    default => { println("nothing yet") },
}
```

An arm names the channel itself, not `recv(numbers)`. Without `default`, `select`
waits for the first channel that has a value.

### 11.6 Timeout

```iris
val result = recv_timeout(ch, 1000)  // option: none after 1000 ms without a value
```

### 11.7 Async/Await

```iris
async def slow_op() -> i64 {
    await async_sleep(1000);
    return 42
}

def main() -> i64 {
    val future = slow_op();
    val result = await future;
    return result
}
```

An async call has type `task<T>`. Tasks are cooperative: each thread runs its own,
and only while it awaits or waits in `recv`, so a call that blocks, such as
`sleep` of `std.time`, holds up every other task of the thread. A `chan<T>` can be
awaited too. `spawn` jobs are different: they run in parallel on a fixed pool of at
most 32 worker threads. `async_worker_count()` and `async_queued_tasks()` tell how
many workers there are and how many jobs wait.

---

## 12. Error Handling

### 12.1 Option Type

```iris
def safe_div(a: i64, b: i64) -> option<i64> {
    if b == 0 { return none } else { return some(a / b) }
}
```

### 12.2 Result Type

```iris
def divide(a: i64, b: i64) -> result<i64, str> {
    if b == 0 { return err("division by zero") }
    return ok(a / b)
}
```

### 12.3 The `?` Operator

The `?` operator propagates errors upward. When applied to:

- `option<T>`: if `none`, immediately returns `none` from the enclosing function
- `result<T,E>`: if `err(e)`, immediately returns `err(e)` from the enclosing function

```iris
def process(a: i64, b: i64) -> result<i64, str> {
    val q = divide(a, b)?;    // returns err() if b == 0
    val doubled = q * 2;
    return ok(doubled)
}
```

### 12.4 Pattern Matching on Errors

```iris
when safe_div(10, x) {
    some(result) => print(to_str(result)),
    none         => print("division by zero"),
}
```

---

## 13. Automatic Differentiation

### 13.1 Dual Numbers

The `grad<T>` type carries a primal value and its derivative:

```iris
def f(x: grad<f64>) -> grad<f64> {
    return x * x + x
}
```

### 13.2 Sparsify/Densify

```iris
val arr = [1.0, 0.0, 0.0, 3.0];
val sparse = sparsify(arr);     // sparse representation
val dense = densify(sparse);    // back to dense
```

### 13.3 Differentiable Attribute

```iris
@differentiable
def loss(x: grad<f64>, target: grad<f64>) -> grad<f64> {
    val diff = x - target;
    return diff * diff
}
```

---

## 14. Tensors and ML

### 14.1 Tensor Operations

```iris
def matmul(
    a: tensor<f32, [M, K]>,
    b: tensor<f32, [K, N]>,
) -> tensor<f32, [M, N]> {
    return einsum("mk,kn->mn", a, b)   // matrix multiplication
}
```

### 14.2 Model DSL

The model DSL provides a declarative way to define neural network architectures:

```iris
model MLP {
    input x: tensor<f32, [batch, 784]>
    layer h1 Linear(x, units=128)
    layer a1 ReLU(h1)
    layer h2 Linear(a1, units=10)
    output h2
}
```

### 14.3 Shape Checking

The compiler verifies tensor shape compatibility at compile time:

- Matrix multiplication, `einsum("mk,kn->mn", a, b)`: `[M, K]` and `[K, N]` give `[M, N]`
- Element-wise operations: shapes must match exactly
- Broadcasting: supported for scalar-tensor operations

---

## 15. Foreign Function Interface

### 15.1 C FFI

```iris
bring std.ffi

val lib = ffi_open("libm.so")
val result = ffi_call_f64(lib, "sqrt", 144.0)
ffi_close(lib)
```

Functions: `ffi_open`, `ffi_has`, `ffi_call_i64`, `ffi_call_f64`, `ffi_call_str`,
`ffi_call_void`, `ffi_close`.

The type of an argument decides how C gets it: `f64` as `double`, `f32` as `float`,
`str` as `const char*` (valid during the call only), everything else as a whole
number of 64 bits. At most 24 arguments can be passed. The result is what the name
of the call says. For a function that returns `int`, `float` or `bool`, use
`c_call_i32`, `c_call_f32` or `c_call_bool` of `std.ffi`. A call to a function that
the library does not have gives -1, 0.0 or ""; `ffi_has` tells whether it is there,
and the `c_call_*` functions give an error.

### 15.2 Python FFI

```iris
val result = python_eval("2 ** 10")         // evaluate expression
python_exec("import numpy as np")           // execute statement
val output = python_call("np.dot", a, b)    // call function
val ver = python_version()                  // Python version string
```

### 15.3 Rust FFI

```iris
val lib = rust_lib_open("mylib.dll")
val n = rust_call_i64(lib, "compute", 42)
```

### 15.4 Extern Declarations

```iris
extern def c_function(x: i64) -> i64
```

Declares a function with C linkage that is resolved at link time.

---

## 16. Standard Library

Import modules with `bring std.NAME`. The [public API snapshot](stdlib-api.txt)
lists each registered name, including aliases, followed by its exported
declarations. The table below is a selection.

During RC5 review, removing or renaming a public item, changing a parameter
mode, result type, effect, public field or variant, or changing a re-export
requires explicit compatibility review. A new public declaration also
requires a snapshot update. Passing this check establishes source signature
stability only. Behavior, native ABI compatibility and ownership of returned
data require separate tests.

Run `cargo test --locked --test stdlib_api` to compare the embedded modules
with the snapshot. A mismatch writes `target/stdlib-api.next.txt`. Review
the diff and any required migration before updating `docs/stdlib-api.txt`.

| Module | Contents |
|--------|----------|
| `std.math` | `gcd`, `lcm`, `abs_i64`, `is_even`, `is_odd`, `factorial`, `pow_i64` |
| `std.string` | `pad_left`, `pad_right`, `words`, `lines`, `title_case`, `snake_case` |
| `std.fmt` | `sprintf`, `pad_int`, `zero_pad_int`, `format_table` |
| `std.ui`, `std.ui_text` | [Formatted labels](stdlib-reference.md#ui-text-formatting), LaTeX math, Markdown, rich text and reusable text layouts |
| `std.fs` | `read_text`, `write_text`, `path_exists`, `file_lines` |
| `std.json` | `json_parse`, `json_encode`, `json_query`; `json_stringify` is a built-in |
| `std.csv` | `csv_parse_row`, `csv_emit_row` |
| `std.net` | Typed TCP/UDP handles, timeout, bounded read, exact write, shutdown and close |
| `std.http` | Typed requests/responses, custom headers, status, timeout, HTTP and feature-detected HTTPS |
| `std.llm` | Remote chat/tools/embeddings plus local model wrappers |
| `std.meta` | Compiler-hosted typed analysis, IR emission and checked source edits |
| `std.ml` | Classical ML plus model sessions, registry, health, inference and training lifecycle |
| `std.ais` | Homeostasis, active inference, agent lifecycle, degradation and emergency control |
| `std.time` | `now_ms`, `sleep`, `elapsed_ms` |
| `std.stochastic` | `normal`, `brownian_path`, `gbm_path` |
| `std.crypto` | `sha256`, `uuid`, `hex_encode`, `hex_decode` |
| `std.ffi` | `lib_open`, `lib_has`, `call_*`, `c_call_*`, cells (`out_*`), `OwnedLib`, `OwnedCell`, `py_*`, `rust_*` |
| `std.bigint` | whole numbers of any size: `big`, `big_parse`, `big_text`, the operators `+ - * /` and `<`, `big_divmod`, `big_pow`, `big_gcd`, `big_sqrt` |
| `std.telemetry` | `clock_ms`, meters with percentiles, rates, processor time and memory of the program |
| `std.os` | `env_get`, `env_set`, `exec_cmd`, `pid`, `exit_code` |
| `std.testing` | `assert_eq`, `assert_ne`, `assert_true`, `assert_false`, `assert_str_eq` |
| `std.log` | `log_info`, `log_warn`, `log_error`, `log_debug` |
| `std.iter` | `map_list`, `filter_list`, `reduce_list`, `zip_list` |
| `std.set` | Set operations (add, remove, contains, union, intersect) |
| `std.queue` | FIFO queue (enqueue, dequeue, peek) |
| `std.heap` | Priority queue / min-heap (insert, extract_min) |
| `std.deque` | Double-ended queue (push_front, push_back, pop_front, pop_back) |
| `std.kv` | Key-value store (SQLite-backed persistent storage) |
| `std.table` | Tabular data operations |
| `std.dataset` | ML dataset abstraction (load, split, batch) |
| `std.dataframe` | DataFrame-like API |
| `std.path` | Path manipulation (join, parent, extension) |
| `std.async` | Async runtime helpers |
| `std.bitset` | Bit array operations (set, clear, test, count) |

---

## 17. Built-in Functions

Built-in functions are available without `bring` and are resolved by the
compiler. They are grouped by category:

### 17.1 Math

`sin`, `cos`, `tan`, `exp`, `log`, `log2`, `sqrt`, `abs`, `floor`, `ceil`,
`round`, `sign`, `pow`, `min`, `max`, `clamp`, `math_pi`, `math_e`,
`is_nan`, `is_inf`

### 17.2 String

`len`, `concat`, `contains`, `starts_with`, `ends_with`, `to_upper`,
`to_lower`, `trim`, `repeat`, `to_str`, `format`, `split`, `join`, `find`,
`slice`, `str_index`, `str_replace`, `str_reverse`, `char_at`,
`str_pad_left`, `str_pad_right`, `str_chars`, `str_bytes`, `str_count`

`to_upper`, `to_lower` and `trim` follow Unicode 17: `to_upper("é")` is `É`, and a
no-break space is white space. `len` and `slice` count bytes.

### 17.3 I/O

`print`, `read_line`, `read_i64`, `read_f64`

### 17.4 Collections

`list`, `push`, `pop`, `list_get`, `list_set`, `list_len`, `list_map`,
`list_filter`, `list_reduce`, `list_any`, `list_all`, `list_zip`,
`list_enumerate`, `list_flatten`, `list_unique`, `list_reverse`,
`list_sorted`, `list_sum`, `list_min`, `list_max`

### 17.5 Map

`map`, `map_get`, `map_set`, `map_contains`, `map_remove`, `map_keys`,
`map_values`, `map_len`

### 17.6 Parsing

`parse_i64`, `parse_f64`, `json_stringify`, `regex_match`,
`regex_find_all`, `regex_replace`, `regex_replace_all`

`regex_match(pattern, text)` looks anywhere in the text. `regex_replace` changes
the first match, `regex_replace_all` every match. The replacement is plain text.
`regex_find_all` leaves out empty matches.

| In a pattern | Matches |
|---|---|
| `.` | any character, a line break too |
| `[abc]`, `[a-z]`, `[^abc]` | one character of the set, or not of it |
| `\d` `\w` `\s`, `\D` `\W` `\S` | a digit, a word character (`A-Z a-z 0-9 _`), white space; or none of them |
| `^` `$`, `\b` `\B` | the start and the end of the text; the edge of a word, or no edge |
| `x*` `x+` `x?`, `x{n}` `x{n,}` `x{n,m}` | repetitions, as many as possible |
| `x*?` `x+?` `x??` | repetitions, as few as possible |
| `(x)`, `(?:x)`, `x\|y` | a group; the first alternative that leads to a match |

There are no back-references and no look-around. A pattern that is not valid stops
the program with `E0406`. The time to search grows with the length of the text
times the size of the pattern.

### 17.7 System

`cwd`, `list_dir`, `mkdir`, `remove_file`, `path_join`, `env_get`,
`env_set`, `exec_cmd`, `pid`, `exit_code`, `type_of`

`remove_file` answers only whether it worked. `delete_file`, `move_file` and
`replace_file` of `std.fs` say why not.

### 17.8 Random

`random`, `random_range`, `uuid`

### 17.9 Crypto

`sha256`, `hash`, `hex_encode`, `hex_decode`, `base64_encode`,
`base64_decode`

### 17.10 Concurrency

`channel`, `send`, `recv`, `spawn`, `chan_try_recv`, `chan_len`, `select`,
`timeout`, `thread_count`, `atomic`, `atomic_load`, `atomic_store`,
`atomic_add`

### 17.11 Date/Time

`datetime_now`, `datetime_timestamp`, `datetime_format`

These are UTC, as is `std.time` except for `local_now`, `local_datetime` and
`zone_minutes`, which know the time zone of the computer.

---

## 18. Compiler Pipeline

### 18.1 Phases

```text
Source (.iris)
    |
    v
  Lexer         — source text → token stream
    |
    v
  Parser        — tokens → Abstract Syntax Tree (AST)
    |
    v
  Lowerer       — AST → SSA Intermediate Representation (IrModule)
    |
    v
  Pass Pipeline — analysis and optimization passes
    |
    v
  Code Generator — one of:
    ├── Evaluation     (--emit eval; native with interpreter fallback)
    ├── IR Printer     (--emit ir)
    ├── LLVM IR        (--emit llvm)
    ├── ORC JIT        (--emit jit; in-process LLVM ORC)
    ├── Native Binary  (--emit binary, LLVM-C object + linker)
    ├── ONNX           (--emit onnx, --emit onnx-binary [--weights FILE])
    ├── TensorRT       (--emit tensorrt; engine built with trtexec)
    ├── CUDA           (--emit cuda / cuda-ptx; --gpu cuda runs par for on the GPU)
    ├── SIMD           (--emit simd; --simd on a native build)
    ├── PGO            (--pgo-generate, --pgo-use FILE)
    └── Python module  (--emit python-ext -o NAME.pyd|.so)
```

### 18.2 SSA IR Design

IRIS uses a block-parameter SSA form (MLIR-style):

- No phi nodes — branch arguments carry values directly
- Blocks have typed parameters
- Instructions produce named values (`%0`, `%1`, ...)
- Each value is defined exactly once (single static assignment)

### 18.3 Optimization Passes

Applied in order:

| Pass | Purpose |
|------|---------|
| `ValidatePass` | Structural SSA correctness |
| `TypeInferPass` | Type consistency and inference |
| `ConstFoldPass` | Constant arithmetic and identity simplification |
| `OpExpandPass` | Expand element-wise calls to tensor operations |
| `DcePass` | Dead code elimination |
| `CsePass` | Common subexpression elimination |
| `ShapeCheckPass` | Tensor shape consistency |
| `InlinePass` | Function inlining (small functions) |
| `LoopUnrollPass` | Loop unrolling for small fixed-trip-count loops |
| `StrengthReducePass` | Replace expensive operations with cheaper equivalents |
| `ExhaustivePass` | Pattern match exhaustiveness checking |
| `GcAnnotatePass` | Garbage collection annotation |

### 18.4 Native Compilation

`iris build` emits LLVM IR, compiles it to an object through the dynamically
loaded LLVM-C API, and links it with the target runtime. The validated Windows
MinGW path invokes `ld.lld` directly; other targets may use a documented Clang
compatibility fallback when direct linking is unavailable.
The C runtime ([iris_runtime.c](../src/runtime/iris_runtime.c)) provides:

- Heap-allocated values (tagged union `IrisVal`)
- Reference counting
- List, map, and string operations
- Channel and concurrency primitives
- FFI bridge functions

---

## 19. Runtime Semantics

### 19.1 Evaluation Order

Expressions are evaluated left-to-right. Function arguments are evaluated
left-to-right before the call. Short-circuit operators (`&&`, `||`) skip
the right operand when the result is determined.

### 19.2 Memory Management

Ownership follows the type and parameter mode. The choice of a heap or stack
representation does not change the source-level rules.

| Operation | Required behavior |
| --- | --- |
| Pass a non-`Copy` value to an owned parameter | Transfer ownership. Reject a later use of the moved value with `E0382` unless it has been initialized again. |
| Read through `&T` | Keep ownership with the caller. Reject writes and moves out of a shared borrow. |
| Access through `&mut T` | Require exclusive access for the duration of the loan. Reject overlapping mutable arguments and access through a suspended parent loan. |
| Return a reference | It must refer to storage that outlives the call. A reference to local storage, including one returned through a helper, produces `E0515`. |
| Transfer a value to a worker | Transfer owned data or use a supported shared synchronization handle. Reject an escaping loan of local storage. |

Scalars and records explicitly declared `copy` with eligible fields support
implicit copying. Use `.clone()` for an independent value where the type
supports it. Cloning a container for a mutating call changes which container
receives the writes. Use an exclusive borrow when the caller must observe them.
Moving one tuple field leaves disjoint fields available. A value moved on
one possible control-flow path must be reinitialized before its next use on
that path.

These checks apply to the CLI, REPL and compiler library, including user
modules that import the standard library. The old `--strict-ownership` option
is accepted for compatibility. Embedded library bodies use internal rules.
Their public parameter modes are enforced at user call sites.

The native runtime uses reference counting and cycle collection. A frame pool
owns allocations made while it is active. Copy persistent state onto the
detached heap before destroying the pool. Compiler-generated cleanup clears
local reference slots owned by the closing pool before bulk reclamation.
See [memory management](memory-management.md) for lifetime examples and checks.

### 19.3 Integer Overflow

`+`, `-`, `*`, `/`, `%`, negation, `abs` and `pow` on every integer type are
checked, on both backends: a result outside the type's range stops the program
with E0409, naming the operation and its operands (`integer overflow in addition
(9223372036854775807 + 1)`). `200 + 56` in `u8` and `5 - 6` in `u64` overflow.
The lowest number divided by -1 overflows too, and its remainder is 0. Division
or remainder by zero is E0402. Constant folding follows the same rule: an
expression that would overflow is left to fail at run time rather than folded to
a wrapped value.

Where wrap-around is intended -- hashes, random-number generators --
`wrapping_add(a, b)`, `wrapping_sub(a, b)` and `wrapping_mul(a, b)` compute
the two's-complement result at the width of their type.

`shl(a, n)` and `shr(a, n)` count `n` modulo the width of the type. `shl` drops
the bits that leave the type. `shr` brings in zeros for an unsigned type and
copies of the sign for a signed one.

### 19.4 Floating-Point Semantics

IEEE 754 double-precision (for `f64`) and single-precision (for `f32`).
`NaN`, `+Inf`, `-Inf` are representable. `NaN != NaN`.

### 19.5 String Semantics

Strings are immutable UTF-8 byte sequences. String operations that produce
new strings allocate fresh memory. Comparison is bytewise.

`slice(s, start, end)` uses byte offsets and excludes `end`. Both offsets
are clamped to the range from zero to `len(s)`. The result includes only
whole Unicode code points inside that range. Empty and reversed ranges
produce `""`. For example, `slice("aéz", 0, 2)` returns `"a"`.

`split(s, "")` gives the Unicode code points of `s`, one to a string, and
`str_reverse(s)` puts them in reverse order.

`repeat(s, count)` returns `""` for empty input or a nonpositive count.
If the byte count including the terminator exceeds the signed addressable
size of the target, evaluation stops with E0409.

In `std.string`, `truncate_with` counts the suffix against its byte budget.
`reverse_str` reverses Unicode code points. A combining mark is a separate
code point, so reversing text can separate it from the preceding letter.

### 19.6 Runtime Errors

Evaluating a checked index or arithmetic expression can stop a program
even when its result is unused. Assigning the result to an unused binding
does not suppress that check.

An error at run time stops the program with exit code 101 and one
diagnostic, the same on both backends:

```text
error[E0403]: index 5 is out of bounds for length 3
 --> main.iris:4:20
    |
 4 |     println(to_str(list_get(xs, i)))
    |                    ^^^^^^^^
   = help: valid indices run from 0 to `len(xs) - 1`; ...
```

| Code | Error |
|---|---|
| E0402 | integer division or remainder by zero |
| E0403 | index out of bounds (lists, arrays, strings) |
| E0406 | `panic`, a failed `assert`, `unwrap` of `none` or an error |
| E0408 | stack overflow: recursion too deep, or never ending |
| E0409 | integer overflow |

The position is the expression that failed, in the file it is in; a failure
inside a standard-library function is reported at the line that called it.
What the program printed before the error is kept. `iris explain E0409`
describes any code.

---

## Appendix A: Complete Grammar (BNF)

```bnf
module      ::= { top_level }
top_level   ::= function_def
              | record_def
              | enum_def
              | const_def
              | type_alias
              | trait_def
              | impl_def
              | bring_decl
              | extern_def
              | model_def

bring_decl  ::= "bring" bring_path
bring_path  ::= IDENT { "." IDENT }
              | STRING_LIT

function_def ::= [ "pub" ] [ "async" ] "def" IDENT [ type_params ] "(" params ")" "->" type block
type_params  ::= "[" IDENT { "," IDENT } "]"
params       ::= [ param { "," param } ]
param        ::= IDENT ":" type [ "=" expr ]

record_def  ::= [ "pub" ] "record" IDENT "{" field_defs "}"
field_defs  ::= field_def { "," field_def }
field_def   ::= IDENT ":" type

enum_def    ::= [ "pub" ] "choice" IDENT "{" variant_defs "}"
variant_defs ::= variant_def { "," variant_def }
variant_def  ::= IDENT [ "(" type { "," type } ")" ]

const_def   ::= [ "pub" ] "const" IDENT [ ":" type ] "=" expr

type_alias  ::= [ "pub" ] "type" IDENT "=" type

trait_def   ::= "trait" IDENT "{" { trait_method } "}"
trait_method ::= "def" IDENT "(" params ")" "->" type

impl_def    ::= "impl" IDENT "for" IDENT "{" { function_def } "}"

extern_def  ::= "extern" "def" IDENT "(" params ")" "->" type

model_def   ::= "model" IDENT "{" { model_item } "}"
model_item  ::= "input" IDENT ":" type
              | "layer" IDENT IDENT [ "(" layer_args ")" ]
              | "output" IDENT
layer_args  ::= layer_arg { "," layer_arg }
layer_arg   ::= IDENT "=" expr | IDENT

(* Statements *)
block       ::= "{" { stmt } [ expr ] "}"
stmt        ::= let_stmt
              | assign_stmt
              | while_stmt
              | loop_stmt
              | for_stmt
              | par_for_stmt
              | spawn_stmt
              | return_stmt
              | break_stmt
              | continue_stmt
              | expr ";"

let_stmt    ::= "val" IDENT [ ":" type ] "=" expr ";"
              | "var" IDENT [ ":" type ] "=" expr ";"
              | "val" "(" IDENT { "," IDENT } ")" "=" expr ";"
assign_stmt ::= expr "=" expr ";"
while_stmt  ::= "while" expr block
loop_stmt   ::= "loop" block
for_stmt    ::= "for" IDENT "in" expr ".." expr block
              | "for" IDENT "in" expr block
par_for_stmt ::= "par" "for" IDENT "in" expr ".." expr block
spawn_stmt  ::= "spawn" [ "(" expr ")" ] block
return_stmt ::= "return" [ expr ] [ ";" ]
break_stmt  ::= "break" ";"
continue_stmt ::= "continue" ";"

(* Expressions — from lowest to highest precedence *)
expr        ::= or_expr
or_expr     ::= and_expr { "||" and_expr }
and_expr    ::= cmp_expr { "&&" cmp_expr }
cmp_expr    ::= add_expr { ( "==" | "!=" | "<" | "<=" | ">" | ">=" ) add_expr }
add_expr    ::= mul_expr { ( "+" | "-" ) mul_expr }
mul_expr    ::= cast_expr { ( "*" | "/" | "%" ) cast_expr }
cast_expr   ::= unary_expr [ "to" type ]
unary_expr  ::= [ "-" | "!" ] postfix_expr
postfix_expr ::= primary { "." IDENT [ "(" args ")" ] | "." INT_LIT | "[" args "]" | "?" }

primary     ::= INT_LIT
              | FLOAT_LIT
              | BOOL_LIT
              | STRING_LIT
              | FSTRING_LIT
              | IDENT [ "::" IDENT ] [ "(" args ")" ]
              | IDENT "{" field_inits "}"
              | "(" expr { "," expr } ")"
              | "[" [ expr { "," expr } ] "]"
              | "|" params "|" expr
              | if_expr
              | "when" expr "{" when_arms "}"
              | "await" expr
              | block

args        ::= [ expr { "," expr } ]
field_inits ::= [ IDENT ":" expr { "," IDENT ":" expr } ]

when_arms   ::= when_arm { "," when_arm }
if_expr     ::= "if" expr block [ "else" ( if_expr | block ) ]
when_arm    ::= pattern [ "if" expr ] "=>" expr
pattern     ::= IDENT "." IDENT [ "(" bindings ")" ]
              | "some" "(" IDENT ")"
              | "none"
              | "ok" "(" IDENT ")"
              | "err" "(" IDENT ")"
              | INT_LIT [ "..=" INT_LIT ]
              | BOOL_LIT
              | STRING_LIT
              | "(" pattern { "," pattern } ")"
              | "_"
bindings    ::= [ IDENT { "," IDENT } ]

(* Types *)
type        ::= scalar_type
              | "tensor" "<" scalar_type "," "[" dims "]" ">"
              | "option" "<" type ">"
              | "result" "<" type "," type ">"
              | "channel" "<" type ">"
              | "atomic" "<" type ">"
              | "mutex" "<" type ">"
              | "grad" "<" type ">"
              | "sparse" "<" type ">"
              | "list" "<" type ">"
              | "map" "<" type "," type ">"
              | "[" type ";" INT_LIT "]"
              | "(" type { "," type } ")"
              | "(" [ type { "," type } ] ")" "->" type
              | IDENT  (* named struct/enum/alias *)

scalar_type ::= "i8" | "u8" | "i32" | "u32" | "i64" | "u64" | "usize"
              | "f32" | "f64" | "bool" | "str"

dims        ::= dim { "," dim }
dim         ::= INT_LIT | IDENT
```

---

## Appendix B: Reserved Words

The keywords listed in §2.3 (other than the contextual keywords) and §2.4
are reserved and may not be used as identifiers.

Additionally, the following words are reserved for future use:

```
match   enum   struct   fn   let   mut   use   self   Self
super   crate  where    as   ref   box   macro
```

---

## Appendix C: Operator Precedence

| Precedence | Category | Operators | Associativity |
|------------|----------|-----------|---------------|
| 1 (highest) | Postfix | `.field` `.method()` `[index]` `?` | Left |
| 2 | Prefix | `-` (negate) `!` (not) | Right |
| 3 | Cast | `to` | Left |
| 4 | Multiplicative | `*` `/` `%` | Left |
| 5 | Additive | `+` `-` | Left |
| 6 | Comparison | `==` `!=` `<` `<=` `>` `>=` | Left, non-chaining |
| 7 | Logical AND | `&&` | Left, short-circuit |
| 8 (lowest) | Logical OR | `\|\|` | Left, short-circuit |

---

*This specification is a living document. It will be updated as the language
evolves toward 1.0. For questions or clarifications, open a GitHub issue
with the tag `spec`.*
