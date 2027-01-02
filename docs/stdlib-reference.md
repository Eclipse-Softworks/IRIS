# IRIS Standard Library Reference

All stdlib modules are imported with `bring std.<module>`:

```iris
bring std.math
bring std.string
bring std.fs
```

---

## math

Numeric utilities, constants, trigonometry, interpolation, number theory, and descriptive statistics implemented in pure IRIS.

```iris
bring std.math

val g = gcd(12, 8)           // 4
val l = lcm(4, 6)            // 12
val a = abs_i64(-5)          // 5
val c = clamp_i64(15, 0, 10) // 10
val e = is_even(4)           // true
val o = is_odd(3)            // true
```

**Functions:** `gcd`, `lcm`, `abs_i64`, `clamp_i64`, `min_i64`, `max_i64`, `sign_i64`, `is_even`, `is_odd`, `pi`, `tau`, `e_const`, `abs_f64`, `clamp_f64`, `min_f64`, `max_f64`, `sign_f64`, `deg_to_rad`, `rad_to_deg`, `atan2`, `hypot`, `sinh`, `cosh`, `tanh`, `lerp`, `inv_lerp`, `remap`, `smoothstep`, `is_close`, `round_to_decimals`, `is_prime`, `next_prime`, `factorial`, `permutations`, `combinations`, `is_power_of_two`, `next_power_of_two`, `integer_sqrt`, `pow_i64`, `sum_f64`, `mean`, `variance`, `std_dev`, `min_in_list`, `max_in_list`, `normalize_angle`, `hypot_3d`, `sum_i64`

---

## string

String manipulation utilities.

```iris
bring std.string

val ws  = words("hello world iris")   // list["hello","world","iris"]
val ls  = lines("a\nb\nc")           // list["a","b","c"]
val j   = str_join(ls, ", ")         // "a, b, c"
val e   = is_empty("")               // true
val pl  = pad_left("42", 5, "0")     // "00042"
val pr  = pad_right("hi", 5, ".")    // "hi..."
val rep = str_repeat("ab", 3)        // "ababab"
val tl  = trim_start("  hello  ")    // "hello  "
val te  = trim_end("  hello  ")      // "  hello"
```

**Functions:** `words`, `lines`, `str_join`, `is_empty`, `pad_left`, `pad_right`, `str_repeat`, `trim_start`, `trim_end`, `count`, `strip_prefix`, `strip_suffix`, `split_once`, `split_n`, `replace_n`, `normalize_whitespace`, `is_blank`, `capitalize`, `truncate`, `reverse_str`, `is_ascii_digit`, `is_ascii_alphabetic`, `is_ascii_alphanumeric`, `levenshtein_distance`, `hamming_distance`, `truncate_with`, `is_ascii_uppercase`, `is_ascii_lowercase`

`trim_start`, `trim_end`, and `words` recognize ASCII whitespace (space and
bytes 9-13). They preserve UTF-8 content; `words` collapses whitespace runs and
returns an empty list for empty or whitespace-only input. `lines` recognizes LF
and CRLF, preserves interior empty lines and lone CR characters, and omits the
empty segment after a final newline. Empty input produces an empty list.

Padding widths count UTF-8 bytes, matching `len`. Padding repeats whole copies
of the supplied string until the minimum width is reached, so a multi-byte or
multi-character pad can exceed the requested width. Empty padding and widths
no larger than the input leave it unchanged.

### Parsing and cleanup

| Function | Return type | Behavior |
| --- | --- | --- |
| `strip_prefix(s, prefix)` | `option<str>` | Remove one matching prefix; `none` if absent. |
| `strip_suffix(s, suffix)` | `option<str>` | Remove one matching suffix; `none` if absent. |
| `split_once(s, delim)` | `option<(str, str)>` | Split at the first match, excluding the delimiter; `none` if absent. |
| `split_n(s, delim, max_parts)` | `list<str>` | At most `max_parts` fields; the last holds the unsplit remainder. |
| `replace_n(s, pattern, replacement, limit)` | `str` | Replace up to `limit` non-overlapping matches from left to right. |
| `normalize_whitespace(s)` | `str` | Collapse ASCII whitespace runs to one space and trim both ends. |
| `is_blank(s)` | `bool` | True for empty or entirely ASCII-whitespace input. |

Affixes and delimiters are literal strings, not regular expressions. Empty
prefixes/suffixes match without changing the input. `split_once(s, "")` returns
`some(("", s))`. `split_n` returns an empty list for nonpositive limits;
otherwise an empty delimiter leaves the input as one field. Adjacent and
trailing delimiters produce empty fields. Empty input is one empty field when
the limit is positive. `replace_n` leaves the input unchanged for an empty
pattern or nonpositive limit and never searches the replacement text. These
helpers preserve UTF-8 content and do not perform Unicode normalization.

```iris
bring std.string

val pair = split_once("name=iris=compiler", "=") // some(("name", "iris=compiler"))
val fields = split_n("a,b,c", ",", 2)           // list containing "a", "b,c"
val text = replace_n("a-a-a", "a", "b", 2)      // "b-b-a"
val clean = normalize_whitespace("  a\t b  ")  // "a b"
```

---

## fmt

Text formatting helpers.

```iris
bring std.fmt

val s = pad_int(7, 4)          // "   7"
val z = zero_pad_int(7, 4)     // "0007"
val l = left_align("hi", 6)    // "hi    "
val r = right_align("hi", 6)   // "    hi"
```

**Functions:** `pad_int`, `zero_pad_int`, `left_align`, `right_align`, `sprintf`, `printf`, `format_table`, `fmt_find_type`, `fmt_float_prec`, `fmt_apply_spec`, `sprintf_from`

Zero padding follows the sign: `zero_pad_int(-42, 6)` returns `"-00042"`.
`sprintf("%06d", split("-42", ","))` follows the same rule.

`format_table(headers, rows, col_widths)` accepts `list<str>`,
`list<list<str>>`, and `option<list<i64>>`. It calculates column widths from
all cells; supplied widths are minimum UTF-8 byte counts and never truncate
content. Missing cells are empty; extra cells create columns. Empty headers
are omitted. Columns are separated by `" | "`, rows by LF, with no final
newline and no padding after the final column. Empty input returns `""`.

```iris
bring std.fmt

val headers = split("Name,N", ",")
val rows: list<list<str>> = list()
list_push(rows, split("Ada,12", ","));
val table = format_table(headers, rows, none)
// "Name | N\nAda  | 12"
```

---

## fs

File system I/O.

```iris
bring std.fs

val text = read_text("data.txt")          // result<str, str>
val ok   = write_text("out.txt", "hello") // result<bool, str>
val ok2  = append_text("log.txt", "line\n")
val ex   = path_exists("file.iris")       // bool
val lns  = read_lines("data.txt")         // result<list<str>, str>
val ok3  = copy_file("src.txt", "dst.txt")
val ok4  = move_file("dst.txt", "old.txt")     // also gives a file another name
val ok5  = replace_file("new.txt", "data.txt") // new.txt takes the place of data.txt
val ok6  = delete_file("old.txt")
```

**Functions:** `read_text`, `write_text`, `append_text`, `path_exists`, `read_lines`, `copy_file`, `move_file`, `replace_file`, `delete_file`, `file_open_stream`, `file_close_stream`, `file_read_stream`, `file_write_stream`

`read_text` returns `result<str, str>`; `read_lines` returns
`result<list<str>, str>`. Write, append, copy, move, replace and delete return
`result<bool, str>`.
Handle `ok(value)` and `err(message)` explicitly. `path_exists` returns `bool`.
These operations require `effect fs, io`.

`move_file` never overwrites: a file at the new place is an error. `replace_file`
does, in one step, so that anybody who opens the file finds the old one or the new
one, whole. Both work on one drive only; use `copy_file` and `delete_file` between two.
They work on files, not on folders. A transaction cannot take these three back and
refuses them.

---

## path

Pure-IRIS path manipulation (no OS calls).

```iris
bring std.path

val b = basename("/home/user/file.txt")  // "file.txt"
val d = dirname("/home/user/file.txt")   // "/home/user"
val e = extension("report.pdf")          // "pdf"
val s = stem("report.pdf")              // "report"
val j = join_path("/home/user", "docs") // "/home/user/docs"
```

**Functions:** `basename`, `dirname`, `extension`, `stem`, `join_path`, `path_is_absolute`, `path_components`, `normalize_path`, `with_extension`, `path_to_posix`, `path_join_all`, `path_has_extension`, `path_parent`, `path_find_char`, `path_matches_glob`

### Lexical path operations

These helpers use POSIX-style paths on every host: `/` is the only separator,
and a leading `/` makes a path absolute. Backslashes and drive letters are
ordinary characters. They perform no filesystem access or symlink resolution.

| Function | Return type | Behavior |
| --- | --- | --- |
| `path_is_absolute(p)` | `bool` | Whether the path starts with `/`. |
| `path_components(p)` | `list<str>` | Nonempty components, retaining `.` and `..`. |
| `normalize_path(p)` | `str` | Collapse repeated separators, `.` and cancellable `..`. |
| `with_extension(p, ext)` | `str` | Replace the final filename extension; empty `ext` removes it. |

Normalization preserves leading `..` in relative paths and clamps absolute
paths at `/`. Empty relative results become `"."`; trailing separators are
removed except for the root. Normalization is lexical and does not establish
whether a path stays inside a directory when symlinks are involved.

`with_extension` expects the extension without a leading dot. A filename's
leading dot is not an extension separator: `.env` becomes `.env.local` when
given `"local"`. Empty paths, paths ending in `/`, and final `.` or `..`
components remain unchanged. Parent-directory spelling is preserved.

```iris
bring std.path

val p = normalize_path("./build/../out//report.txt") // "out/report.txt"
val q = with_extension(p, "json")                   // "out/report.json"
val r = normalize_path("../../a/../b")              // "../../b"
```

---

## time

Timing and stopwatch utilities.

```iris
bring std.time

val ms  = now_ms()              // milliseconds since epoch
val s   = now_s()               // seconds since epoch
val t0  = stopwatch_start()
// ... work ...
val dur = stopwatch_stop(t0)    // elapsed ms
val fmt = format_duration(dur)  // e.g. "1.23s" or "450ms"
sleep(100)                      // sleep 100ms

val here = local_now()          // calendar and clock on the wall: here.day, here.hour
val zone = zone_minutes(s)      // minutes ahead of UTC, with summer time: 120
val text = format_zone(zone)    // "+02:00"
```

**Functions:** `now_ms`, `now_s`, `sleep`, `elapsed_ms`, `stopwatch_start`, `stopwatch_stop`, `format_duration`, `duration_from_ms`, `duration_from_secs`, `duration_to_ms`, `duration_add`, `is_leap_year`, `days_in_month`, `epoch_ms_to_datetime`, `datetime_to_epoch_s`, `format_iso8601`, `format_date`, `format_clock`, `month_name`, `day_name`, `zone_minutes`, `local_datetime`, `local_now`, `format_zone`

Everything else in this module is UTC. `local_datetime(ms)` gives the calendar and
clock on the wall at another moment. The zone is the one the computer is set to; on Linux
and macOS the variable `TZ` changes it for one program. A program for the browser (wasm)
has none and gets UTC.

---

## stochastic

Stochastic calculus helpers for Brownian motion and related processes.

```iris
bring std.stochastic

val z = normal()
val incs = brownian_increments(3, 0.1)
val path = brownian_path(3, 0.1)
val gbm = gbm_path(3, 0.1, 1.0, 0.05, 0.2)
```

**Functions:** `normal_pair`, `normal`, `normal_mu_sigma`, `brownian_step`, `brownian_increments`, `brownian_path`, `brownian_motion`, `gbm_path`

---

## tensorx

Dense tensor helpers over flat `list<f64>` storage plus shape metadata.

```iris
bring std.tensorx

val shape = list();
val _ = list_push(shape, 2);
val _ = list_push(shape, 2);
val data = list();
val _ = list_push(data, 1.0);
val _ = list_push(data, 2.0);
val _ = list_push(data, 3.0);
val _ = list_push(data, 4.0);
val t = tensor_from_data(data, shape)
val r = tensor_relu(t)
```

**Functions:** `tensor_numel`, `tensor_full`, `tensor_zeros`, `tensor_from_data`, `tensor_get`, `tensor_set`, `tensor_data`, `tensor_shape`, `tensor_add`, `tensor_relu`, `tensor_sigmoid`, `tensor_matmul2`, `tensor_batch_matmul`

**Shapes.** Tensors of different shapes combine as in NumPy (an axis of 1
stretches): `tensor_zip` with any function of two numbers, `tensor_broadcast_shape`,
`tensor_map`. `tensor_reshape`, `tensor_permute`, `tensor_narrow`, `tensor_concat`,
sums and the like along an axis, matrix products of stacks of matrices,
`tensor_attention_matrix` and `tensor_conv2d`:

```iris
bring std.tensorx

def shapes() -> list<i64> effect alloc, throw {
    val a = tensor_from_data([1.0, 2.0, 3.0, 4.0, 5.0, 6.0], [2, 3])
    val means = tensor_mean_axis(a, 0, true)                              // 1 x 3
    val centred = tensor_zip(a, means, |x: f64, m: f64| x - m)            // 2 x 3
    val product = tensor_matmul(centred, tensor_permute(centred, [1, 0])) // 2 x 2
    return product.1                                                      // the shape: [2, 2]
}
```

A shape that does not fit stops the program with both shapes in the message.
Limits: `f64` only, one core.

---

## reverse-mode builtins

Reverse-mode autodiff is available through builtins, in native code and in the interpreter:

```iris
def main() -> f64 {
    val x = tape(3.0)
    val y = x * x + 2.0 * x
    val _ = backward(y)
    return grad(x)
}
```

**Builtins:** `tape`, `backward`, `grad`

---

## testing

Test assertion helpers.

```iris
bring std.testing

def test_basic() -> bool {
    val ok = assert_eq(1 + 1, 2, "addition");
    val ok2 = assert_str_eq("hi", "hi", "strings");
    return ok && ok2
}
```

**Functions:** `assert_eq`, `assert_approx_eq`, `assert_str_eq`, `assert_true`, `assert_false`, `assert_some`, `assert_none`, `assert_ok`, `assert_err`, `assert_list_eq`, `fail`

---

## log

Structured logging with severity levels.

```iris
bring std.log

info("Connected to port 8080")
warn("Disk usage above 80%")
error("Could not open the log file")
debug("req_id=42 path=/api/data")
log_kv("req_id", "42")
```

**Constants:** `LOG_DEBUG` (0), `LOG_INFO` (1), `LOG_WARN` (2), `LOG_ERROR` (3)

**Functions:** `debug`, `info`, `warn`, `error`, `log_at`, `log_kv`, `LOG_DEBUG`, `LOG_INFO`, `LOG_WARN`, `LOG_ERROR`

---

## json

Flat-key JSON builder and parser.

```iris
bring std.json

// Build JSON
val s = json_str("hello")           // "\"hello\""
val arr = json_arr(["1","2","3"])   // "[1,2,3]"
val keys = list(); push(keys, "name");
val vals = list(); push(vals, json_str("Alice"));
val obj = json_obj(keys, vals)      // {"name":"Alice"}

// Simple flat object
val doc = json_new()
json_set(doc, "x", "1")
json_set(doc, "y", "2")
val v = json_get(doc, "x")         // some("1")
```

**Functions:** `json_str`, `json_arr`, `json_obj`, `json_new`, `json_set`, `json_get`, `json_query`, `json_encode`, `strip_json_quotes`, `json_escape`, `json_bool`, `json_num_i64`, `json_num_f64`, `json_null`, `json_set_bool`, `json_set_i64`, `json_set_f64`, `json_get_bool`, `json_parse`

---

## iter

Functional list utilities (all operate on `list<i64>`).

```iris
bring std.iter

val nums = list(); push(nums, 3); push(nums, 1); push(nums, 2);
val s  = sum(nums)               // 6
val p  = product(nums)           // 6
val mn = min(nums)               // 1
val mx = max(nums)               // 3
val rv = reverse(nums)           // [2,1,3]
val tk = take(nums, 2)           // [3,1]
val dr = drop(nums, 1)           // [1,2]
val ct = count(nums, 1)          // 1
val idx = index_of(nums, 2)      // 2
```

**Functions:** `sum`, `product`, `min`, `max`, `reverse`, `take`, `drop`, `contains`, `count`, `index_of`, `flatten_i64`, `range`, `map_i64`, `filter_i64`, `fold_i64`, `any_i64`, `all_i64`, `find_i64`, `partition_i64`, `unique_i64`, `chunks_i64`, `windows_i64`, `slice_sum`, `slice_find`, `slice_fill`, `slice_reverse`

### List pipelines

The following helpers operate on `list<i64>`. Callbacks may be named functions
or closures, including closures that capture values. Collection-producing
operations allocate fresh lists and preserve input order. Callbacks receive
the original values from left to right; they should not structurally modify
the input list while it is being traversed.

| Function | Return type | Behavior |
| --- | --- | --- |
| `map_i64(xs, transform)` | `list<i64>` | Apply `transform: \|i64\| -> i64` once to each element. |
| `filter_i64(xs, predicate)` | `list<i64>` | Retain elements satisfying `predicate: \|i64\| -> bool`. |
| `fold_i64(xs, initial, combine)` | `i64` | Left fold with `combine: \|i64, i64\| -> i64`. |
| `any_i64(xs, predicate)` | `bool` | Stop at the first true predicate result; false for empty input. |
| `all_i64(xs, predicate)` | `bool` | Stop at the first false predicate result; true for empty input. |
| `find_i64(xs, predicate)` | `option<i64>` | First matching value, or `none`; stops at the first match. |
| `partition_i64(xs, predicate)` | `(list<i64>, list<i64>)` | Matching and nonmatching values, testing each exactly once. |
| `unique_i64(xs)` | `list<i64>` | First occurrence of each distinct value in encounter order. |
| `chunks_i64(xs, size)` | `list<list<i64>>` | Non-overlapping chunks; include the final short chunk. |
| `windows_i64(xs, size)` | `list<list<i64>>` | Every full overlapping window with a stride of one. |

An empty fold returns `initial` without invoking its callback. Other
collection-producing helpers return empty lists for empty input; partition
returns two empty lists. Nonpositive chunk/window sizes return empty lists.
Oversized chunks contain the entire input; oversized windows produce no
windows. Each chunk/window owns a separate list, so modifying one does not
modify its neighbors or the source.

`unique_i64` uses a linear membership scan per element (O(n²) worst case).
The other flat pipelines are O(n), excluding callback costs. Window copying
costs O((n - size + 1) × size) for valid sizes.

```iris
bring std.iter

val xs = range(1, 6)
val doubled = map_i64(xs, |x: i64| x * 2)
val selected = filter_i64(doubled, |x: i64| x > 5)
val total = fold_i64(selected, 0, |acc: i64, x: i64| acc + x) // 24
val batches = chunks_i64(xs, 2) // lists containing (1,2), (3,4), (5)
```

For a complete example combining string parsing, paths, and list pipelines,
see [`examples/06_data/stdlib_pipeline.iris`](../examples/06_data/stdlib_pipeline.iris).

---

## set

A set of unique values of one type, kept in a list: a lookup scans the list.

```iris
bring std.set

var s: Set<i64> = set_new()
s = set_add(s, 10)
s = set_add(s, 20)
val has = set_contains(s, 10)                    // true
s = set_remove(s, 10)
val n = set_len(s)                               // 1

val a = set_from_list(list(1, 2, 3))
val b = set_from_list(list(2, 3, 4))
val both = set_to_list(set_intersection(a, b))   // 2, 3
val only_a = set_to_list(set_difference(a, b))   // 1
val all = set_to_list(set_union(a, b))           // 1, 2, 3, 4
```

**Functions:** `set_new`, `set_add`, `set_remove`, `set_contains`, `set_len`, `set_union`, `set_intersection`, `set_difference`, `set_to_list`, `set_of`, `set_is_empty`, `set_from_list`, `set_clone`, `set_clear`, `set_is_subset`, `set_is_superset`, `set_symmetric_difference`, `set_is_disjoint`

---

## queue

FIFO queue backed by a list.

```iris
bring std.queue

var q = queue_new()
q = enqueue(q, 10)
q = enqueue(q, 20)
val v = dequeue_val(q)     // 10
q = dequeue_queue(q)
val empty = queue_is_empty(q)
val n = queue_len(q)
```

**Functions:** `queue_new`, `enqueue`, `dequeue_val`, `dequeue_queue`, `queue_peek`, `queue_len`, `queue_is_empty`, `queue_compact`, `queue_to_list`, `queue_from_list`, `queue_contains`

---

## heap

Min-heap of values of one type, kept in a sorted list.

```iris
bring std.heap

var h: MinHeap<i64> = heap_new()
h = heap_push(h, 5)
h = heap_push(h, 3)
h = heap_push(h, 8)
val min = heap_peek(h)    // 3
val v   = heap_pop_val(h) // 3
h = heap_pop_heap(h)
val n = heap_len(h)
```

**Functions:** `heap_new`, `heap_push`, `heap_peek`, `heap_pop_val`, `heap_pop_heap`, `heap_len`, `heap_of`, `heap_is_empty`, `heap_pop`, `heap_from_list`, `heap_to_list`, `heap_contains`, `heap_clear`, `heap_merge`

---

## deque

Double-ended queue of `i64` values (a `list<i64>`). Pushing any other value
is a compile error (E0110); keep other values in a `list`.

```iris
bring std.deque

val d = deque_new()
deque_push_front(d, 1);
deque_push_back(d, 2);
val f = deque_front(d)      // 1
val b = deque_back(d)       // 2
val pf = deque_pop_front(d) // 1
val pb = deque_pop_back(d)  // 2
val n = deque_len(d)
```

**Built in (no `bring` needed):** `deque_new`, `deque_push_front`, `deque_push_back`, `deque_pop_front`, `deque_pop_back`, `deque_front`, `deque_back`, `deque_len`

**Functions:** `deque_create`, `push_front`, `push_back`, `pop_front`, `pop_back`, `deque_size`, `peek_front`, `peek_back`, `deque_is_empty`, `deque_to_list`, `deque_from_list`, `deque_contains`, `deque_clear`, `deque_rotate_left`, `deque_rotate_right`

---

## bitset

A bit set that grows as bits are set: a `list<i64>` of 64-bit words.
`bitset_new` takes an optional size, which is accepted and ignored. A
negative bit position stops the program with E0403, on both backends.

```iris
bring std.bitset

val b = bitset_new(64)
bitset_set(b, 3)
val v = bitset_get(b, 3)    // true
bitset_clear(b, 3)
val n = bitset_count(b)     // 0
```

**Builtins:** `bitset_new`, `bitset_set`, `bitset_get`, `bitset_clear`, `bitset_count`

**Functions:** `bitset_create`, `set_bit`, `get_bit`, `clear_bit`, `popcount`, `toggle_bit`, `bitset_clone`, `bitset_is_empty`, `bitset_union`, `bitset_intersection`, `bitset_difference`, `bitset_xor`, `bitset_intersects`, `bitset_is_subset`, `bitset_from_indices`, `bitset_to_indices`, `bitset_max_bit`

---

## os

Operating system utilities.

```iris
bring std.os

val dir = getcwd()             // current directory
val env = getenv("HOME")       // environment variable
setenv("MY_VAR", "value")
val files = readdir(".")       // list<str>
val ok = make_dir("newdir")
val ok2 = exists("file.txt")
val pid = get_pid()
val out = shell("echo hello")  // "hello\n"
exit(0)
```

**Functions:** `getcwd`, `getenv`, `setenv`, `get_pid`, `shell`, `exit`, `readdir`, `make_dir`, `exists`, `cpu_count`

---

## http

Typed HTTP client. HTTPS is provided by WinHTTP on the validated Windows target;
check `http_tls_available()` on portable code.

```iris
bring std.http

val response = http_send(HttpRequest {
    method: "POST",
    url: "https://api.example.com/v1/items",
    headers: "Authorization: Bearer token\r\n",
    body: "{\"x\":1}",
    timeout_ms: 10000,
})
if is_ok(response) {
    println(to_str(unwrap(response).status));
}
```

**Records:** `HttpRequest`, `HttpResponse`

**Built in (no `bring` needed):** `http_get`, `http_post`

**Functions:** `http_send`, `http_tls_available`, `http_get_request`, `http_post_request`, `http_response`, `http_status_code`, `http_header`, `http_body`, `http_request_method`, `http_request_path`

---

## kv

File-backed key-value store (text format: `key=value\n`).

```iris
bring std.kv

kv_set("store.txt", "name", "Alice")
val v = kv_get("store.txt", "name")   // "Alice"
kv_delete("store.txt", "name")
val keys = kv_keys("store.txt")        // list<str>
```

Every one of these calls reads or writes the whole file, and `kv_set` waits until
the disk has it (6 ms on the development machine). A file that cannot be read, for
instance because another program holds it, is left as it is: `kv_set` and
`kv_delete` then give `false`.

For many changes, or values with line breaks, open a store. It adds each change to
the end of its file (after Bitcask, Sheehy and Smith 2010) with a check value, so a
program stopped in the middle of a write loses that one change at most, and damage
in the middle of the file is an error and not a wrong value:

```iris
bring std.kv

def remember() -> result<str, str> effect fs, alloc, throw {
    var store = kv_open("state.log")?
    kv_put(&mut store, "note", "any text,\nover two lines")?
    val count = kv_count(store)
    kv_put(&mut store, "count", to_str(count))?
    return when kv_lookup(store, "note") { some(text) => ok(text), none => err("gone") }
}
```

`kv_salvage` opens a damaged file and tells how many lines it had to leave out.
The file is rewritten when it holds a thousand more lines than it needs, or by
`kv_compact`. Limits: all keys and values are in memory; one program at a time
may have the store open; `kv_put` does not wait for the disk, so a power failure
can take the last changes (`kv_compact` does wait).

**Functions:** `kv_get`, `kv_set`, `kv_delete`, `kv_keys`, `kv_read_file`, `kv_write_file`, `kv_pair`, `kv_open`, `kv_salvage`, `kv_compact`, `kv_put`, `kv_remove`, `kv_lookup`, `kv_count`, `kv_all_keys`

---

## ml

Machine learning algorithms.

```iris
bring std.ml

// Rows are stored one after another: four rows of one feature.
val X = list(0.0, 1.0, 2.0, 3.0)

// Linear regression on y = 2x + 1
val line = linreg_train(X, list(1.0, 3.0, 5.0, 7.0), 1, 0.1, 2000)
val at_4 = linreg_predict(line, list(4.0))                    // about 9.0

// Logistic regression: 1 when the probability reaches the threshold
val clf = logreg_train(X, list(0.0, 0.0, 1.0, 1.0), 1, 0.5, 2000)
val cls = logreg_predict(clf, list(3.0), 0.5)                 // 1

// k-nearest neighbours, k = 3
val label = knn_predict(X, list(0, 0, 1, 1), 1, list(2.9), 3) // 1

// Metrics
val acc = accuracy(list(1, 0, 1, 1), list(1, 0, 0, 1))        // 0.75
val pr  = precision(2, 1)       // true and false positives: 0.666...
val rc  = recall(2, 0)          // true positives, false negatives: 1.0
val m   = mse(list(1.0, 2.0), list(1.0, 4.0))                 // 2.0
val e   = mae(list(1.0, 2.0), list(1.0, 4.0))                 // 1.0
```

**Trees.** `forest_values` and `forest_classes` grow random forests (Breiman
2001), `boost_values` and `boost_classes` boosted trees with the second-order
gain and leaf weights of XGBoost (Chen and Guestrin 2016). `model.unseen` tells
how a forest does on rows that each tree did not see. On Friedman's test function
(300 rows, 10 columns, 600 new rows) the mean squared error was 6.6 for a line, 6.4
for a forest and 3.2 for boosted trees, where the noise alone is 1.0.

**The lowest point of a function, without a gradient.** `cma_search` is CMA-ES
(Hansen 2016) with restarts; `cma_new`, `cma_ask` and `cma_tell` are its steps, for
values that come from elsewhere, such as trials of a machine.

```iris
bring std.ml

def models(x: list<f64>, y: list<f64>) -> f64 effect alloc, random, fs, throw {
    val model = boost_values(x, y, 2, 100, 0.1, TreeOptions { depth: 3 })   // 2 columns, 100 trees
    println(to_str(model.importance))
    assert(unwrap(trees_save(model, "model.trees")))
    val again = unwrap(trees_load("model.trees"))

    val found = cma_search(|v: list<f64>| (v[0] - 3.0) * (v[0] - 3.0) + v[1] * v[1], [0.0, 1.0], 0.5, 2000)
    println(to_str(found.best) + " gives " + to_str(found.value))

    return trees_predict(again, [0.5, 0.5])[0]
}
```

**Also:** `ridge_fit` (least squares, exact, with or without a penalty; predict
with `linreg_predict`), `kmeans_fit` and `kmeans_group` (k-means++ starts, Arthur
and Vassilvitskii 2007), `pca_fit` and `pca_apply`, `symmetric_eigen`,
`cross_validation`, `take_rows`, `confusion_matrix`, `roc_auc`, `log_loss`.
Limits: everything is in memory and on one core, and a split is looked for among
all values of a column, so large tables are slow.

---

## nn

Neural network building blocks.

```iris
bring std.nn

// Learn logical AND from four samples of two inputs, stored one after another.
val X = list(0.0, 0.0, 0.0, 1.0, 1.0, 0.0, 1.0, 1.0)
val y = list(0.0, 0.0, 0.0, 1.0)
val (w0, b0, shapes) = mlp_create(list(2, 4, 1))              // layer sizes
// samples, inputs, outputs, learning rate, epochs, 1 = ReLU hidden layers
val (w, b) = mlp_train(w0, b0, shapes, X, y, 4, 2, 1, 0.5, 2000, 1)
val out = mlp_predict(w, b, shapes, list(1.0, 1.0), 1)        // one value per output, here near 1
val cls = mlp_predict_class(w, b, shapes, list(1.0, 1.0), 1)  // index of the largest output
```

The last layer is always a sigmoid, so every output lies between 0 and 1: scale
regression targets to that range. The starting weights are random, so results
differ slightly between runs.

**Networks for any target.** `net_new` makes a network with a linear, logistic or
softmax output, so targets need no scaling, and `net_fit` trains it with AdamW
(Loshchilov and Hutter 2019) from starting weights after He or Glorot:

```iris
bring std.nn

def curve() -> f64 effect alloc, random, fs, throw {
    val X: list<f64> = list()
    val Y: list<f64> = list()
    for i in 0..64 {
        list_push(X, to_f64(i) / 10.0)
        list_push(Y, 10.0 * sin(to_f64(i) / 10.0))
    }
    var net = net_new([1, 32, 32, 1], HiddenLayer.Tanh, OutputLayer.Linear)
    var opt = adamw_new(net, 0.01, 0.0)
    val loss = net_fit(&mut net, &mut opt, X, Y, 200, 16)        // 200 rounds, 16 rows at a time
    assert(unwrap(net_save(net, "curve.net")))
    println("loss " + to_str(loss))
    return net_predict(unwrap(net_load("curve.net")), [1.5])[0]
}
```

For your own training: `net_forward`, `net_loss`, `net_gradients`,
`net_mean_gradients`, `net_backward`, `net_hessian_product` (Pearlmutter 1994),
`adamw_step`, `net_train_batch`. The gradients agree with finite differences to
1.4e-10 (`tests/test_nn_networks.iris`). Limits: dense layers only, one core, no
GPU; for large models use the ONNX or PyTorch bridges.

---

## crypto

Hashing and encoding.

```iris
bring std.crypto

val id  = generate_uuid()               // UUID v4 string
val h   = hash_code("hello")            // i64 hash
val b64 = to_base64("hello")            // base64 string
val raw = from_base64(b64)              // original string
val hex = to_hex("hello")               // hex-encoded
val dec = from_hex(hex)                 // decoded
val sha = hash_sha256("hello")          // hex digest
val md5 = md5_str("hello")              // hex digest (for identifiers such as JA3, not security)
```

**Functions:** `generate_uuid`, `hash_code`, `to_base64`, `from_base64`, `to_hex`, `from_hex`, `hash_sha256`, `sha1_str`, `sha1_bytes`, `md5_str`, `md5_bytes`, `md5_hex`, `hmac_simple`, `hmac_verify`, `timing_safe_equal`, `aes128_encrypt_cbc`, `aes128_decrypt_cbc`, `new_uuid`, `bearer_token`, `basic_auth`, `bytes_timing_safe_equal`, `rc4_crypt_bytes`, `rc4_crypt_buffer`, `rc4_crypt_str`, `rotl32`, `chacha20_quarter_round`, `bytes_to_base64`, `sha1_buffer`, `websocket_accept_key`, `aes128_key_expansion`, `aes128_encrypt_block`, `aes128_decrypt_block`, `aes_pad_pkcs7`, `aes_unpad_pkcs7`, `hmac_sha256_hex`, `hmac_sha256_check`, `hkdf_sha256_hex`, `aead_seal`, `aead_open`, `ed25519_generate_keypair`, `ed25519_sign_msg`, `ed25519_verify_sig`, `random_bytes_hex`

---

## ffi

Foreign function interface for calling native C/Rust libraries.

```iris
bring std.ffi

val lib = lib_open("./mylib.so")
val res = lib_call(lib, "my_function")
lib_close(lib)
```

The types in C decide how to call. `call_i64`, `call_f64` and `call_str` pass whole numbers and pointers.
For anything else there are the `c_call_*` functions, which also say what went wrong:

```iris
bring std.ffi

def main() -> i64 {
    val m = OwnedLib { handle: lib_open_any(&list("msvcrt.dll", "libm.so.6", "libSystem.dylib")).unwrap() }
    // double pow(double, double)
    val p = c_call_f64(m.handle, "pow", &list(CArg.Real(2.0), CArg.Real(10.0)))
    assert(p.unwrap() == 1024.0)
    assert(is_err(c_call_f64(m.handle, "no_such_function", &list())))
    return 0
}
```

| In C | Argument | Result |
|---|---|---|
| `int64_t`, `size_t`, a pointer | `CArg.Int` | `c_call_i64` |
| `int`, `int32_t` | `CArg.Int` | `c_call_i32` |
| `bool` | `CArg.Int` (0 or 1) | `c_call_bool` |
| `double` | `CArg.Real` | `c_call_f64` |
| `float` | `CArg.Real32` | `c_call_f32` |
| `const char*` | `CArg.Text`, valid during the call only | `call_str` |
| `void` | | `c_call_void` |

**Limits:** at most 24 arguments. On Linux and macOS, a call that mixes whole numbers with `double` or
`float` takes at most 6 whole ones (8 on 64-bit ARM) and 8 others; more is an error, not a wrong call.
Functions with `...` in C and structs passed by value cannot be called. A wrong type or a cell that is too
small can still end the program: nothing checks what the library does.

A cell is memory for C to read or write (`out_new`, `out_from_f64s`, `out_f64s`). Reads and writes outside of it
are ignored, and any thread may use it. `OwnedLib` and `OwnedCell` close and free at the end of their scope.

**Functions:** `lib_open`, `lib_open_any`, `lib_has`, `c_call_i64`, `c_call_i32`, `c_call_f64`, `c_call_f32`, `c_call_bool`, `c_call_void`, `out_f64s`, `out_i64s`, `out_from_f64s`, `out_from_i64s`, `lib_call`, `lib_close`, `py_eval`, `py_exec`, `py_call`, `py_call_json`, `py_version`, `rust_open`, `call_i64`, `call_f64`, `call_str`, `out_new`, `out_f64_cell`, `out_i64_cell`, `out_f64`, `out_i64`, `out_str`, `out_set_f64`, `out_set_i64`, `out_free`, `out_len`, `out_u8`, `out_set_u8`, `out_i32`, `out_set_i32`, `out_f32`, `out_set_f32`, `out_write_bytes`, `out_str_range`, `rust_i64`, `rust_f64`, `call_i64_2`, `call_i64_3`, `call_i64_7`, `call_i64_8`, `call_f64_2`, `shell`, `py_call1`

---

## bigint

Whole numbers of any size, for what does not fit in an `i64`.

```iris
bring std.bigint

def main() -> i64 {
    var product = big(1)
    for i in 1..31 { product = product * big(i) }
    println(big_text(&product))       // 265252859812191058636308480000000
    val a = unwrap(big_parse("123456789012345678901234567890"))
    val (quotient, rest) = big_divmod(&a, &big(97))
    assert(quotient * big(97) + rest == a)
    assert(big_text(&big_pow(&big(2), 100)) == "1267650600228229401496703205376")
    return 0
}
```

- **Making and reading:** `big` takes an `i64` and `big_parse` decimal digits, with `none` for anything else.
  `big_text` gives the digits, and `big_to_i64` the number if it fits.
- **Calculating:** `+`, `-`, `*` and `/`, or `big_add`, `big_sub`, `big_mul` and `big_div`, which borrow their numbers.
  There is no `%` for it: use `big_mod`, or `big_divmod` for the quotient and the rest at once. Both follow the rule
  of `/` and `%` for `i64`: the quotient is cut off towards zero, and the rest has the sign of the first number.
  Dividing by zero stops the program.
- **Comparing:** `==`, `<` and the others, so `list_sort` works too, and `big_compare`.
- **More:** `big_pow`, `big_gcd`, `big_sqrt` (rounded down), `big_neg` and `big_abs`.
- **Speed:** a product or a quotient takes time in proportion to the digits of the one number times those of the
  other. That is fine for some thousands of digits, but not for millions.

**Functions:** `big`, `big_parse`, `big_text`, `big_to_i64`, `big_compare`, `big_add`, `big_sub`, `big_mul`, `big_divmod`, `big_div`, `big_mod`, `big_neg`, `big_abs`, `big_pow`, `big_gcd`, `big_sqrt`

## telemetry

How long things take, how often they happen, and what the program uses of the computer.

```iris
bring std.telemetry

def main() -> i64 {
    var m = meter_new("work", "ms")
    val before = process_usage() ?? ProcessUsage {}
    for _ in 0..20 {
        val began = clock_ms()
        sleep_ms(5)
        meter_add(&mut m, clock_ms() - began)
    }
    val after = process_usage() ?? before
    println(meter_text(&m))       // work: 20 values, mean .. ms, 95% below .. ms, most .. ms
    println(to_str(cpu_percent(before, after)) + "% of the processor")
    assert(m.count == 20 && m.least >= 4.0)
    return 0
}
```

- **Time:** `clock_ms` reads a clock that never goes back, in steps of a microsecond.
- **Meters:** the mean, the spread and the extremes are those of all values. Percentiles are those of the last
  `keep` values (1,000 unless you say otherwise), so a meter does not grow. A value that is not a number is
  left out and counted in `skipped`.
- **Rates:** `rate_tick` and `rate_per_second`, over the last second or another span.
- **The program:** `process_usage` gives processor time, memory and peak memory, or `none` where the system
  cannot be asked. 100% means that all cores are busy.

**Limits:** `process_usage` is written for Windows, Linux and macOS and has run on Windows only. On macOS it
gives no current memory (0), only the peak. Windows counts processor time in steps of 15.6 ms, so take readings
at least a second apart. It needs `effect ffi`, which a sandbox may forbid.

**Functions:** `clock_ms`, `meter_new`, `meter_add`, `meter_spread`, `meter_percentile`, `meter_figures`, `meter_text`, `rate_tick`, `rate_per_second`, `process_usage`, `cpu_percent`

---

## csv

CSV file parser and emitter.

```iris
bring std.csv
bring std.fs

val text = unwrap(read_text("data.csv"))
val rows = csv_row_count(text)
val cols = csv_col_count(text)
val row  = csv_get_row(text, 0)             // list<str>
val r    = csv_parse_row("a,\"b,c\"")       // "a" and "b,c"
val line = csv_emit_row(list("a", "b,c"))   // a,"b,c"
```

**Functions:** `csv_row_count`, `csv_col_count`, `csv_get_row`, `csv_parse_row`, `csv_emit_row`, `csv_rows`, `csv_emit_rows`

Quoted fields follow RFC 4180: a field in double quotes may hold a comma, a
line break or a doubled quote.

---

## rl

Reinforcement learning primitives and experience replay buffers.

```iris
bring std.rl

// Experience tuple
val exp = Experience {
    state: [1.0, 0.0],
    action: 1,
    reward: 1.0,
    next_state: [1.0, 1.0],
    done: false
}

// Experience replay buffer
var buf = replay_buffer_new(100)
buf = replay_buffer_push(buf, exp)
val indices = replay_buffer_sample_indices(buf, 10)

// Q-Learning updates
var q = q_table_new(10, 2)
val val_q = q_get(q, 3, 1, 2)
q_set(&mut q, 3, 1, 2, 0.5);
val updated_q = q_learning_update(&mut q, 3, 1, 1.0, 4, 2, 0.1, 0.99)
val best_action = q_best_action(q, 3, 2)

// Environment step simulations
val step_res = grid_step(3, 1, 10) // (new_state, reward, done)
val reward = bandit_pull(2, 4)
```

**Records:** `Experience`, `ReplayBuffer`

**Functions:** `replay_buffer_new`, `replay_buffer_push`, `replay_buffer_sample_indices`, `q_table_new`, `q_get`, `q_set`, `q_learning_update`, `sarsa_update`, `q_best_action`, `policy_gradient_loss`, `log_prob_softmax`, `grid_step`, `bandit_pull`, `replay_buffer_sample`, `ppo_clip_loss`, `softmax_entropy`, `contextual_bandit_new`, `contextual_bandit_values`, `contextual_bandit_select`, `contextual_bandit_update`, `prioritized_new`, `prioritized_push`, `prioritized_draw`, `prioritized_update`, `dqn_new`, `dqn_values`, `dqn_act`, `dqn_learn`, `gae_advantages`, `rollout_new`, `ppo_new`, `ppo_value`, `ppo_choose`, `rollout_add`, `ppo_policy_error`, `ppo_learn`

**Deep Q-learning and policy gradients**, on the networks of `std.nn`:

- `dqn_new`, `dqn_act`, `dqn_learn`, `dqn_values`: a Q-network with a second,
  slower one for the targets (Mnih and others 2015) and double Q-learning (van
  Hasselt and others 2016), learning from a `PrioritizedReplay` memory (Schaul and
  others 2016: `prioritized_new`, `prioritized_push`, `prioritized_draw`,
  `prioritized_update`).
- `ppo_new`, `ppo_choose`, `rollout_new`, `rollout_add`, `ppo_learn`, `ppo_value`:
  proximal policy optimisation (Schulman and others 2017) with generalised
  advantages (`gae_advantages`, 2016).

```iris
bring std.rl

// Walk right along five places; the prize is at the end.
def corridor() -> f64 effect alloc, random, throw {
    var agent = dqn_new([1, 16, 2], 0.01, 0.9, 50)
    var memory = prioritized_new(500, 0.6)
    for episode in 0..60 {
        var place = 0
        for step in 0..20 {
            val action = dqn_act(agent, [to_f64(place)], 0.2)
            val next = max(0, min(4, place + if action == 1 { 1 } else { -1 }))
            val won = next == 4
            prioritized_push(&mut memory, Experience { state: [to_f64(place)], action: action, reward: if won { 1.0 } else { 0.0 }, next_state: [to_f64(next)], done: won })
            dqn_learn(&mut agent, &mut memory, 16, 0.5)
            place = next
            if won { break }
        }
    }
    return dqn_values(agent, [3.0])[1]                             // 0.86 after seed(1); 1 is right
}
```

On a corridor with known values the network came within 2.1e-6 of them, and PPO
held a simulated cart-pole for all 100 test runs with each of three seeds
(`tests/test_rl_deep_q.iris`, `tests/test_rl_policy.iris`). Not shown: any task
larger than those, images, or continuous actions.

---

## ais

Autonomous intelligent systems: an agent that infers its state, chooses by
expected free energy and learns its model; an online world model that keeps a
plant viable as its dynamics change; a safety policy over the state and the
model's predictions; and the older building blocks (homeostat, MAPE-K loop,
evolution, EWC, bandit strategies). Each part is shown working in a
`tests/test_ais_*.iris` file, on both backends. For plans over several steps
prefer `aif_plan` or `pomdp_policy_value` to the older `expected_free_energy`,
which measures risk as a squared distance and takes the ambiguity from you.

```iris
bring std.ais

// Active inference: a two-state world where action a leads to state a.
var m = pomdp_new(2, 2, 2)
pomdp_set_likelihood(&mut m, 0, list(1.0, 0.0), 100.0)   // state 0 shows obs 0
pomdp_set_likelihood(&mut m, 1, list(0.0, 1.0), 100.0)
for a in 0..2 {
    for s in 0..2 {
        val row: list<f64> = list(0.0, 0.0)
        list_set(row, a, 1.0)
        pomdp_set_transition(&mut m, a, s, row, 100.0)
    }
}
pomdp_set_preferences(&mut m, list(0.0, 3.0))            // prefer observation 1
var agent = aif_agent_new(m, 1, 4.0)                 // horizon 1, precision 4
agent = aif_observe(agent, 0)                        // exact Bayes
val step = aif_decide(agent)                         // (agent, decision)
assert(step.1.action == 1)

// An online world model: next = W [state, action, 1], fitted by RLS.
var wm = wm_new(1, 1, 0.98)
wm = wm_learn(wm, list(20.0), list(1.0), list(21.5))
val next = wm_predict(wm, list(20.0), list(1.0))

// A safety policy: never heat above 58, cool above 70.
var safety = safety_policy_new()
safety_forbid_when(&mut safety, "no heat above 58", 0, ">", 58.0, 1, 5)
safety_require_when(&mut safety, "cool above 70", 0, ">", 70.0, 2, 10)
val allowed = safety_permitted_now(safety, list(60.0), 3)   // heat forbidden
assert(!list_get(allowed, 1))
```

**Plans that depend on what will be seen.** `aif_decide` compares fixed
sequences of actions. `aif_plan(agent, depth)` decides what to do now while
counting on choosing later actions after seeing what the earlier ones lead to
(sophisticated inference, Friston and others 2021). In a maze where a sign shows
which arm holds the prize, an agent that wants only the prize goes to the sign
first; to fixed sequences the sign is worth nothing. The work grows as
(actions x observations) ^ depth, and observations less likely than 1 in 16 are
averaged over (`PlanOptions.least_probability`; 0 follows all). With 0 the
values equal those of a separate program that tries every possible plan
(`tests/test_ais_plan.iris`: two random models of three states, depth 3).

```iris
bring std.ais

def look_ahead(m: Pomdp) -> i64 effect alloc, random, throw {
    var agent = aif_agent_new(m, 1, 16.0)     // the plan replaces the policies: horizon 1
    agent = aif_observe(agent, 0)
    val (next, decision) = aif_plan(agent, 3)  // three actions deep
    // After an episode: learn from what every observation says about every moment.
    val learned = pomdp_learn_episode(next.model.clone(), [0, 1, 1], [0, 1], 1.0)
    val better = pomdp_evidence(learned, [0, 1, 1], [0, 1]) > pomdp_evidence(next.model, [0, 1, 1], [0, 1])
    println(to_str(better))
    return decision.action
}
```

`pomdp_plan`, `aif_plan`, `aif_plan_permitted` (`PlanOptions`, `PlanDecision`);
`pomdp_smooth` (the belief at every moment given the whole episode),
`pomdp_evidence`, `pomdp_learn_episode`, `pomdp_forget` (old counts weigh less,
for a world that changes).

**Active inference** (`Pomdp`, `AifAgent`, `AifDecision`, `PolicyValue`):
`pomdp_new`, `pomdp_set_likelihood`, `pomdp_set_transition`,
`pomdp_set_preferences`, `pomdp_set_prior`, `pomdp_predict`,
`pomdp_observation_probs`, `pomdp_posterior`, `pomdp_policy_value` (risk,
ambiguity, information gain, utility, novelty and G), `policies_all`,
`pomdp_learn_likelihood`, `pomdp_learn_transition`, `aif_agent_new`,
`aif_with_drives` (weights on information and on novelty: 0, 0 is a purely
reward-seeking agent), `aif_with_learning`, `aif_with_sampling`, `aif_reset`,
`aif_observe`, `aif_decide`, `aif_decide_permitted`.

**World model and viability** (`LinearModel`, `ViabilityChoice`):
`linear_model_new`, `linear_model_predict`, `linear_model_update`,
`linear_model_variance`, `wm_new`, `wm_features`, `wm_learn`, `wm_predict`,
`wm_rollout`, `viability_choose`, and from v2 `viability_bound_new`,
`viability_assess`.

**Safety** (`SafetyPolicy`, `SafetyRule`, `SafetyVerdict`):
`safety_policy_new`, `safety_forbid_when`, `safety_require_when`,
`safety_keep_within` (forbids an action the world model predicts would leave
a range), `safety_condition`, `safety_permitted_now`, `safety_permitted`,
`safety_required`, `safety_resolve` (with an audit trail).

**Autopilot** (`Autopilot`, `AutopilotStep`): `autopilot_new`,
`autopilot_step`, `autopilot_with_learning` -- learns the model from each
step, applies the safety policy, and chooses the viable action.

**Governor, continual learning, persistence:** `software_governor_step`
(`GovernorStep`), `ewc_consolidate`, `ewc_penalty_grad`, `pomdp_save`,
`pomdp_load`, `linear_model_save`, `linear_model_load`.

**Building blocks:** `probs_normalize`, `probs_softmax`, `probs_log_softmax`,
`probs_kl`, `probs_argmax`, `probs_sample`, `agent_loop`,
`agent_loop_rewards`, `mapek_agent_new`, `mapek_step`, `mapek_run`,
`homeostat_new`, `homeostat_update`, `homeostat_is_safe`, `argmax`,
`epsilon_greedy`, `softmax_sample`, `boltzmann_sample`, `ucb_select`,
`discount_rewards`, `gae`, `normalize_list`, `normalize_input`, `clip_list`,
`population_new`, `population_evolve`, `ewc_new`, `ewc_penalty`,
`model_save`, `model_load`.

---

## net

Typed TCP and UDP transport. TCP helpers return `result` values and provide
timeouts, exact writes, bounded reads, shutdown, and close.

```iris
bring std.net

val connected = tcp_connect_checked("127.0.0.1", 8080, 2000, 5000)
if is_ok(connected) {
    val stream = unwrap(connected)
    val sent = tcp_write_all_checked(stream, "ping")
    val reply = tcp_read_with_timeout(stream, 2000, 4096)
    tcp_shutdown_checked(stream);
    tcp_close_checked(stream);
}
```

`tcp_listen_checked` and `tcp_listen_on` listen on every interface;
`tcp_listen_local_checked` and `tcp_listen_local` on 127.0.0.1 only, which
is what a service meant for this machine should use. The `_checked` reads
and accepts block their thread (bounded by the timeouts). In an `async def`,
`await tcp_accept_async(listener, read_ms, write_ms)` and
`await tcp_read_async(stream, max_bytes)` wait for a connection or for data
without blocking: other tasks and timers run meanwhile, so one thread can
serve many connections. They wait on the socket's readiness (`poll`, or
`WSAPoll` on Windows) through the builtin `async_readable(handle)`; writes
still block until the data is handed to the operating system.

**Records:** `TcpStream`, `TcpListener`

**Functions:** `tcp_connect_checked`, `tcp_listen_checked`, `tcp_listen_local_checked`, `tcp_accept_checked`, `tcp_write_all_checked`, `tcp_read_bounded`, `tcp_read_with_timeout`, `tcp_shutdown_checked`, `tcp_close_checked`, `tcp_close_listener`, `tcp_listen_on`, `tcp_listen_local`, `tcp_accept_conn`, `tcp_read_conn`, `tcp_write_conn`, `tcp_close_conn`, `tcp_read_bytes`, `tcp_write_bytes`, `ws_unmask_payload`, `ws_encode_frame`, `ws_decode_frame`, `ws_extract_key`, `ws_server_handshake`, `ws_send_text`, `ws_send_binary`, `ws_send_ping`, `ws_send_pong`, `tcp_connect_to`, `tcp_close_server`, `udp_bind`, `udp_send_to`, `udp_recv_from`, `udp_close_socket`, `tls_listen`, `tls_listener_port`, `tls_accept`, `tls_connect`, `tls_read`, `tls_write`, `tls_peer_cert_sha256`, `tls_close_stream`, `tls_close_listener`

---

## pcap

libpcap captures and Ethernet, IPv4, TCP and UDP dissection. Reads classic
libpcap in either byte order, with microsecond or nanosecond timestamps (not
pcapng); writes big-endian microsecond files.

```iris
bring std.buffer
bring std.pcap

val bytes = file_read_bytes("capture.pcap")      // list<i64>, NULs kept
val size = list_len(bytes)
val buf = ByteBuffer { data: bytes, len: size }
val header = unwrap(pcap_parse_global_header(buf))
var offset = 24
val first = pcap_read_packet(buf, offset, header)  // next: offset + 16 + incl_len
```

**Records:** `PcapGlobalHeader`, `PcapPacket`, `EthernetFrame`, `Ipv4Packet`,
`TcpSegment`, `UdpDatagram`

**Functions:** `pcap_parse_global_header`, `pcap_read_packet`, `dissect_ethernet`, `dissect_ipv4`, `dissect_tcp`, `dissect_udp`, `pcap_create_global_header`, `pcap_create_packet_record`, `pcap_format_ip`, `pcap_format_mac`

---

## tls

TLS ClientHello dissection and fingerprints. JA3 follows Salesforce's
definition (version, ciphers, extensions, groups, point formats, GREASE
removed; MD5) and JA4 FoxIO's.

```iris
bring std.buffer
bring std.tls

// payload: the bytes of a TCP payload that starts with a ClientHello record
def fingerprints(payload: &ByteBuffer) -> str {
    val record = unwrap(tls_parse_record(payload))
    val hello = unwrap(tls_parse_client_hello(record.payload))
    val ja3 = tls_calculate_ja3(hello)              // .ja3_str, .ja3_hash
    val ja4 = tls_calculate_ja4(hello, false)       // .ja4
    return ja3.ja3_hash + " " + ja4.ja4
}
```

**Records:** `TlsRecord`, `TlsClientHello`, `Ja3Result`, `Ja4Result`

**Functions:** `tls_parse_record`, `tls_parse_client_hello`, `tls_calculate_ja3`, `tls_calculate_ja4`, `tls_is_grease`

`matched_threat` is a coarse heuristic over the cipher and extension lists,
not a lookup in a fingerprint database; compare fingerprints with a list you
trust, as `projects/cli_tools/tlsfp.iris --known` does.

---

## llm

Provider-neutral remote chat/tool/embedding requests and local model wrappers.
Credentials are read from the configured environment variable at call time.

```iris
bring std.llm

val client = llm_client(
    "https://llm.example.com/v1/chat/completions",
    "https://llm.example.com/v1/embeddings",
    "model-name", "API_KEY", 30000)
val messages: list<LlmMessage> = list()
list_push(messages, llm_message("user", "Summarize this event"));
val response = llm_chat(client, messages, 0.2, 256)
```

A tool loop: send the tool table, run what the model asks for, and send each
result back tied to its call:

```iris
bring std.llm

def run_my_tool(name: &str, arguments_json: &str) -> str {
    return name + " was called with " + arguments_json
}

def tool_turn(client: &LlmClient, messages: &mut list<LlmMessage>, tools_json: &str) -> i64 {
    val reply = unwrap(llm_chat_with_tools(client, messages, 0.0, 512, tools_json))
    val calls = llm_tool_calls(reply)              // list<LlmToolCall>: id, name, arguments_json
    if list_len(calls) > 0 {
        list_push(messages, llm_assistant_turn(reply));
        val call = list_get(calls, 0)
        list_push(messages, llm_tool_result(call.id, run_my_tool(call.name, call.arguments_json)));
    }
    return list_len(calls)
}
```

Treat `arguments_json` as untrusted input: decode and check it before acting
([projects/llm_agent](../projects/llm_agent/README.md) does this per tool).

**Records:** `LlmClient`, `LlmMessage`, `LlmTool`, `LlmToolCall`, `LlmResponse`,
`EmbeddingResponse`, `LocalModel`

**Functions:** `llm_chat`, `llm_chat_with_tools`, `llm_tool_calls`, `llm_assistant_turn`, `llm_tool_result`, `llm_embed`, `llm_request_json`, `llm_response_from_json`, `local_onnx_model`, `local_model_run`, `local_pytorch_train_step`, `llm_client`, `llm_message`, `llm_message_json`, `llm_messages_json`, `llm_tool_json`, `llm_tools_json`, `llm_authorization_headers`

---

## meta

Compiler-hosted typed metaprogramming without a self-hosted compiler.

```iris
bring std.meta

val program = meta_program("def answer() -> i64 { return 41 }")
if meta_available() {
    val analysis = meta_analyze(program)
    val edited = meta_apply(program, MetaEdit {
        start_byte: 29,
        end_byte: 31,
        replacement: "42",
    })
}
```

**Records:** `MetaProgram`, `MetaEdit`

**Functions:** `meta_available`, `meta_program`, `meta_analyze`, `meta_emit_ir`, `meta_apply`, `meta_report`, `meta_errors`, `meta_function_source`, `meta_replace_function`, `meta_add`

`meta_apply` returns edited source only after the complete compiler accepts it.
Standalone native programs currently report the compiler service unavailable.

The analysis as values, and edits by name:

```iris
bring std.meta

def improve(program: MetaProgram) -> result<MetaProgram, str> effect reflect, alloc {
    val report = meta_report(program)?
    for f in report.functions { println(f.name + " gives " + f.returns) }
    val better = meta_replace_function(program, "twice", "pub def twice(v: i64) -> i64 { v + v }")?
    return meta_add(better, "def four_times(v: i64) -> i64 { twice(twice(v)) }")
}
```

`MetaReport` has the errors, functions (parameters, result, effects, place in the
text), records and choices. An edit gives a new program only when that compiles.
The text of a function starts at its `pub` or its attributes; a doc comment above
it stays.

---

## async

Task helpers, structured concurrency, and scheduler telemetry.

Calling an `async def` returns a `task<T>` and schedules it on the calling
thread's executor; `await` it for the result. The compiler turns each
`async def` body into a state machine, so an `await` inside one suspends only
that task. The language builtins for tasks are `async_sleep(ms)`,
`async_yield()`, `async_recv(ch)`, `async_readable(socket)` (the socket
can be read; see `net`), `async_any(t1, t2, ...)` /
`async_any(tasks)` (the index of the first to finish; losing timers and
receives are cancelled), `task_done(t)`, `task_cancel(t)` and
`task_cancelled(t)`.

```iris
bring std.async

async def fetch(id: i64, delay: i64) -> i64 {
    await async_sleep(delay);
    return id * 10
}

def main() -> i64 effect alloc, thread, time {
    // Both tasks run concurrently.
    val tasks: list<task<i64>> = list()
    list_push(tasks, fetch(1, 30));
    list_push(tasks, fetch(2, 10));
    val results = await join_all(tasks)
    // A deadline: none if the task has not finished in 20 ms.
    val late = await timeout_after(fetch(3, 500), 20)
    return 0
}
```

**Task functions:** `timeout_after[T](t, ms) -> option<T>`,
`join_all[T](tasks) -> list<T>`, `cancel_all[T](tasks) -> i64`

```iris
bring std.async

val counter = atomic(0)
val group = new_task_group()
spawn(group) {
    if !cancellation_requested() {
        atomic_add(counter, 1)
    }
}
task_group_cancel(group);
task_group_join(group);
val cancelled = task_group_cancelled(group)
```

**Structured concurrency and channels:** `new_task_group`, `cancellation_requested`,
`task_group_cancelled`, `async_worker_count`, `async_queued_tasks`,
`try_recv`, `channel_bounded`, `channel_unbounded`, `channel_len`, `delay`,
`sleep`, `num_threads`, `select_first`, `recv_timeout_ms`,
`gc_collect_sweep`, `gc_get_stats`

The channel helpers take channels of any element type: `try_recv` of a
`chan<str>` is an `option<str>`. `channel_bounded` and `channel_unbounded`
take their element type from the binding (`val ch: chan<str> =
channel_bounded(4)`) or from what is sent on the channel.

Native `spawn` and `spawn(group)` jobs run on the bounded worker pool
(`async_worker_count`, `async_queued_tasks`); `async def` tasks do not use it.
Task-group cancellation is cooperative: queued grouped jobs skip their body at
entry, and long-running jobs should call `cancellation_requested()` at bounded
intervals.

---

## ros2

ROS 2 on rclcpp, rclcpp_action, rclcpp_lifecycle and tf2_ros, through the
IRIS ROS 2 bridge (build it with `python build_ros2_bridge.py`; run in a
sourced ROS 2 environment). Verified on Humble, on Windows with Cyclone DDS and
on Linux with Fast DDS (what is new since 2026-12-27 on Windows only); macOS is not
built, and no robot hardware has been driven.
Build, model and limits: [ros2-build.md](ros2-build.md).

Callbacks become events: `spin_once(ctx, timeout_ms)` runs the context's
executor and returns a `ROS2Event` (`kind`, `source`, `message`, `id`, `aux`).
Messages are handles to real ROS 2 messages of any installed type, read and
written by field path. `context_serve` takes in what arrives while the program is
busy, and lets several threads ask for events; `group_create` and `group_add` keep
the events of some sources to one thread at a time. `qos_with_deadline`,
`qos_with_lifespan` and `qos_with_liveliness` set times, and an `EVENT_QOS` tells
when one is missed. `tf_wait` waits for a transform.

```iris
bring std.ros2

def main() -> i64 {
    val ctx = context_create()
    val node = node_create(ctx, "follower", "")
    val scans = subscription_create_qos(node, "/scan", "sensor_msgs/msg/LaserScan", qos_sensor_data())
    val cmd = publisher_create(node, "/cmd_vel", "geometry_msgs/msg/Twist")
    val gain = param_declare_f64_range(node, "gain", 0.5, 0.0, 2.0, "speed per metre")
    val ev = spin_once(ctx, 100)
    if is_message(ev, scans) {
        val nearest = msg_f64(ev.message, "range_min")
        publish_twist(cmd, make_twist(param_f64(node, "gain") * nearest, 0.0, 0.0, 0.0, 0.0, 0.0));
    };
    assert(context_destroy(ctx));
    return 0
}
```

**Without ROS 2 at hand** these can be tested on their own
(`tests/test_ros2_motion.iris`): `quaternion_from_rpy`, `quaternion_to_rpy`,
`quaternion_angle`, `quaternion_slerp`, `transform_between`, `qos_conflict` (why a
subscription would get nothing from a publisher, before running), and a guard to
put between any planner and the robot base:

```iris
bring std.ros2

// At most 0.5 m/s and 1 rad/s, 1 m/s and 2 rad/s per second; stop after 0.3 s of silence.
def drive(commands: list<Twist>) -> Twist effect alloc, throw {
    val guard = drive_guard(0.5, 1.0, 1.0, 2.0, 300000000)
    var out = zero_twist()
    var now = 0
    for c in commands {
        drive_command(&mut guard, c, now)
        out = drive_step(&mut guard, now)            // publish this on /cmd_vel
        now = now + 50000000
    }
    return out
}
```

A command that is not a number means "stand still". The guard limits what is sent;
it knows nothing of obstacles, and it has run in simulation only, not on a robot.

**Nodes and the executor:** `context_create`, `context_create_with(args,
domain_id)`, `node_create`, `node_create_with(ctx, name, ns, args, flags)`,
`lifecycle_node_create`, `spin_once`, `spin_some`, `event_text`, `is_message`,
`is_timer`, `is_request`, `is_response`, `is_goal`, `is_cancel`,
`is_parameter_change`, `is_transition`, `node_now_ns`, `log_info`/`warn`/
`error`/`debug`, `graph_topics`/`services`/`nodes`

**Messages:** `msg_new`, `msg_from_json`, `msg_free`, `msg_clone`,
`msg_type`, `msg_json`, `msg_get_json`/`msg_set_json`, `msg_f64`/`i64`/
`bool`/`str` and their `msg_set_*`, `msg_f64s`/`msg_set_f64s`, `msg_len`,
`msg_resize`, `msg_has`, `msg_stamp`/`msg_set_stamp`, `msg_schema`

**Topics:** `publisher_create(_qos)`, `publisher_msg`, `publish_msg`,
`publish_json`, `subscription_create(_qos)`, `take_msg`, `wait_for_message`,
typed `publish_*`/`take_*` for Float64, Int64, String, Vector3, Twist, Pose;
QoS presets `qos_default`, `qos_sensor_data`, `qos_control`, `qos_latched`,
`qos_keep_last`, `qos_best_effort`

**Services, timers, parameters, lifecycle:** `service_create`, `request_of`,
`response_of`, `service_reply`, `client_create`, `client_request`,
`client_call`, `client_send`, `client_wait_response`, `timer_create`,
`wall_timer_create`, `param_declare_f64`/`i64`/`bool`/`str`/`json`,
`param_declare_*_range`, `param_f64`/…, `param_set_*` (false when rclcpp
rejects the value), `lifecycle_configure`/`activate`/`deactivate`/`cleanup`/
`shutdown`, `lifecycle_state`, `lifecycle_set_result`

**Actions:** `action_server_create(_with)`, `goal_of`, `goal_request`,
`goal_feedback_msg`, `goal_publish_feedback`, `goal_result_msg`,
`goal_succeed`/`abort`/`canceled`, `action_client_create`, `action_goal_msg`,
`action_send_goal`, `action_cancel`, `action_status`, `action_wait_result`

**tf2:** `tf_buffer_create(node)` (listener on /tf and /tf_static),
`tf_buffer_local()`, `tf_set`, `tf_lookup`, `tf_lookup_at`,
`tf_can_transform`, `tf_broadcaster_create`, `tf_static_broadcaster_create`,
`tf_send`, plus pure transform arithmetic (`transform_compose`,
`transform_inverse`, `transform_point`, quaternion helpers) that needs no
ROS 2 install.

---

## adaptive

Adaptive AI runtime primitives for online learning, risk awareness, self-training, and adaptive behavior.

```iris
bring std.adaptive

val handle = adaptive_new("controller", 4, 0.05, 0.1)
adaptive_record_error(handle, 0.02);
val safe = !adaptive_is_unsafe(handle)
val conf = risk_confidence(adaptive_get_risk(handle))
adaptive_free(handle);
```

**Types:** `RiskMetrics = (f64, f64, i64, i64, f64, f64)`

**Functions:** `adaptive_new`, `adaptive_free`, `adaptive_name`, `adaptive_get_param`, `adaptive_set_param`, `adaptive_n_params`, `adaptive_learning_rate`, `adaptive_set_learning_rate`, `adaptive_record_error`, `adaptive_is_unsafe`, `adaptive_set_risk_threshold`, `adaptive_should_retrain`, `adaptive_set_retrain_threshold`, `adaptive_adapt_threshold`, `adaptive_current_threshold`, `adaptive_observation_count`, `adaptive_mean_error`, `adaptive_reset_stats`, `adaptive_predict`, `adaptive_train_batch`, `risk_mean_error`, `risk_max_error`, `risk_observations`, `risk_errors`, `risk_last_risk`, `risk_confidence`, `unc_mean`, `unc_variance`, `unc_lower_95`, `unc_upper_95`, `unc_confidence`, `adaptive_observe`, `adaptive_get_risk`, `adaptive_predict_with_uncertainty`, `adaptive_uncertainty_bayes_update`, `adaptive_set_min_observations_for_retrain`

---

## buffer

Safe, length-tracked binary byte buffers handling arbitrary binary protocols and embedded null bytes (`0x00`) without truncation.

```iris
bring std.buffer

val buf = byte_buffer_new()
val b1  = byte_buffer_push(buf, 0x7F)
val b2  = byte_buffer_push(b1, 0x00)
val len = b2.len                         // 2
val hex = byte_buffer_to_hex(b2)         // "7f00"
```

A `list<u8>` holds bytes too, takes one byte of memory for each, and has the functions of every
list. These four read and write such lists as they are, zeros and line ends included:

```iris
bring std.buffer

val all = input_bytes()                  // everything on standard input
output_bytes(&all)                       // to standard output, nothing added
val letters = bytes_of_text("né")        // [110, 195, 169]
val text = text_of_bytes(&letters)       // some("né"); none() if they are not UTF-8
```

On Windows a file of 8 MB or more on standard input stays in use while its list is there, so the
program cannot write a new version of that same file before.

**Records:** `ByteBuffer { data: list<i64>, len: i64 }`

**Functions:** `byte_buffer_new`, `byte_buffer_zeros`, `byte_buffer_push`, `byte_buffer_get`, `byte_buffer_set`, `byte_buffer_to_hex`, `byte_buffer_from_hex`, `byte_buffer_slice`, `byte_buffer_read_u16_be`, `byte_buffer_write_u16_be`, `byte_buffer_read_u32_be`, `byte_buffer_write_u32_be`, `byte_buffer_from_str`, `byte_buffer_to_ascii_lossy`, `byte_buffer_concat`, `byte_buffer_find`, `byte_buffer_contains`, `byte_buffer_read_u16_le`, `byte_buffer_read_u32_le`, `byte_buffer_write_u16_le`, `byte_buffer_write_u32_le`, `byte_buffer_has_null`, `input_bytes`, `output_bytes`, `bytes_of_text`, `text_of_bytes`

---

## container

Unified generic container interfaces and higher-kinded type abstractions across `list` and `option`.

```iris
bring std.container

val xs = list(1, 2, 3)
val sz = xs.clone().size()              // 3
val has = xs.clone().has_any()          // true
val big = xs.count_where(|x: i64| x > 1)  // 2, and uses up xs
val one = some(7).size()                // 1
```

**Traits:** `Sized` (`size`, `is_empty`, `has_any`) for `list<T>` and `option<T>`;
`Countable` (`count_where`, `all_of`, `any_of`) for `list<i64>` and `option<i64>`

**Functions:** `total_size`, `is_singleton`

---

## dataframe

Column-based structured tabular storage (mini pandas) with contiguous flat data storage in `list<f64>`.

```iris
bring std.dataframe
bring std.dataset

val df0 = df_new(list("x", "y"))
val df1 = df_add_row(df0, list(1.0, 2.0))
val df2 = df_add_row(df1, list(3.0, 4.0))
val n   = df_len(df2)                   // 2
val xs  = df_col(df2, "x")              // list(1.0, 3.0)
val avg = dataset_mean(df_col(df2, "y"))  // 3.0
```

**Records:** `DataFrame { columns: list<str>, data: list<f64>, n_rows: i64, n_cols: i64 }`

**Functions:** `df_new`, `df_add_row`, `df_len`, `df_col_idx`, `df_col`, `df_filter`, `df_to_csv`

---

## dataset

Machine learning dataset preprocessing, statistical summaries, and feature normalization for numerical data vectors.

```iris
bring std.dataset

val raw = list(10.0, 20.0, 30.0, 40.0, 50.0)
val m   = dataset_mean(raw)             // 30.0
val s   = dataset_std(raw)
val nrm = dataset_normalize(raw)        // zero-mean, unit-variance
val pair = dataset_split(raw, 0.8)      // (train_set, test_set)
```

**Functions:** `dataset_mean`, `dataset_std`, `dataset_normalize`, `dataset_split`, `dataset_shuffle`, `dataset_batch_count`, `dataset_get_batch`

---

## http_server

HTTP/1.1 server primitives supporting single-threaded blocking and multi-threaded connection handling.

```iris
bring std.http_server
bring std.http

def handle(req: str) -> str {
    val path = http_request_path(req)
    if path == "/health" {
        return http_response(200, "OK", "{\"status\":\"ok\"}")
    } else {
        return http_response(404, "Not Found", "not found")
    }
}

// Single-threaded server loop:
// http_serve(8080, |req: str| handle(req))

// Multi-threaded worker pool server loop:
// http_serve_mt(8080, |req: str| handle(req))
```

**Functions:**
- `http_serve(port: i64, handler: |str| -> str) -> i64 effect net`
- `http_serve_mt(port: i64, handler: |str| -> str) -> i64 effect net, thread`

---

## meta_learning

Adaptive meta-learning and Model-Agnostic Meta-Learning (MAML) style few-shot adaptation routines.

```iris
bring std.meta_learning
bring std.adaptive

// Two samples of two features each, stored one after another.
val support_x = list(1.0, 0.0, 0.0, 1.0)
val support_y = list(1.0, 2.0)
val h = adaptive_new("meta_agent", 2, 0.01, 0.1)
maml_inner_update(h, support_x, support_y, 2, 2, 0.01);
val q_loss = maml_eval(h, list(1.0, 1.0), list(3.0), 1, 2)
adaptive_free(h);
```

**Types:** `FewShotTask = (list<f64>, list<f64>, list<f64>, list<f64>)`

**Functions:** `few_shot_task`, `maml_inner_update`, `maml_eval`, `sample_indices`, `gather_batch`, `split_indices`, `sample_few_shot_task`, `meta_train_step`, `reptile_step`, `adapt_learning_rate`, `adapt_network`, `meta_gradient`, `meta_learn`

**Starting weights that adapt in a few steps.** `meta_learn` changes a network of
`std.nn` so that a few gradient steps on a new task do well: `MetaMethod.Maml`
goes through the adaptation with second derivatives (Finn and others 2017),
`FirstOrder` leaves those out, and `Reptile` moves towards the adapted weights
(Nichol and others 2018). `adapt_network` is the adaptation, for use afterwards.

```iris
bring std.meta_learning

def meta_round(net: &mut Network, opt: &mut AdamW, tasks: list<FewShotTask>, new_task: FewShotTask) -> f64 effect alloc, throw {
    val loss = meta_learn(net, opt, tasks, 0.01, 3, MetaMethod.Maml)   // three inner steps of 0.01
    val fitted = adapt_network(net, new_task.0, new_task.1, 0.01, 3)   // support inputs and targets
    println("loss after adapting " + to_str(loss))
    return net_loss(fitted, new_task.2, new_task.3)
}
```

The gradients agree with finite differences to 1.9e-10
(`tests/test_meta_learning_maml.iris`).

---

## reflect

In-process reflection, program introspection, and dynamic code evaluation.

```iris
bring std.reflect

if reflect_available() {
    val res = reflect_eval_i64("def main() -> i64 { 21 * 2 }")
    when res {
        ok(v)  => print("Evaluated: " + to_str(v)),
        err(e) => print("Failed: " + e)
    }
}
```

`reflect_eval` runs any program, with everything your own program may do. For text
that you did not write, use the ones that may only compute:

```iris
bring std.reflect

val source = "def area(r: f64) -> f64 { 3.14159 * r * r }"
val whole = reflect_call(source, "area(2.0)", 100000)             // ok("12.56636")
val number = reflect_call_f64(source, "area(1.0)", 100000)        // ok(3.14159)
val score = reflect_score(source, [("area(1.0)", "3.14159"), ("area(0.0)", "1")], 100000)  // 0.5
```

`reflect_compute` runs a whole program. It may bring std modules but no files, and
it is refused before it starts when anything it can reach, the first values of its
`var`s included, uses files, the network, the console, the clock, chance, threads,
`extern` or `dyn`. It ends after the given number of steps, counted over all its
calls. Limits: the steps bound the time, not the memory, and compiling the text is
not counted; like the rest of this module it needs the compiler, so a program built
with `iris build` gets an error (`reflect_available()` is then false).

**Functions:** `reflect_available`, `reflect_eval`, `reflect_eval_i64`, `reflect_validate`, `reflect_compute`, `reflect_call`, `reflect_call_f64`, `reflect_score`

---

## evolve

Better versions of a running program, accepted only when they pass the tests, the
safety rules and the scenarios of the evolution gates
([governed-evolution.md](governed-evolution.md)).

```iris
bring std.evolve

// Tries gains until the program does better on its scenarios.
def tune(host: EvolveHost, template: str) -> i64 effect io, alloc {
    val gains = [[1.0, 0.0], [2.0, 0.5], [4.0, 1.0]]
    val outcomes = evolve_search(host, len(gains), |i: i64, last: EvolveOutcome| {
        if last.gate != "" { println(last.gate + ": " + last.detail) }
        evolve_fill(template, gains[i])                     // {0} and {1} in the template
    })
    for o in outcomes { if o.accepted { return o.generation } }
    return evolve_generation(host)
}
```

`evolve_search` gives `next` the reason why the last candidate was refused, for a
search that learns from it, such as a language model or `cma_ask` of `std.ml`.

The scenarios stay the same, so a candidate can learn them by heart. `evolve_judge`
makes each one also solve fresh tasks, better than the running version, and
`evolve_report` undoes an upgrade whose results are worse than before:

```iris
bring std.evolve

def upgrade(host: &EvolveHost, judge: str, candidate: str) -> result<bool, str> effect io, alloc {
    evolve_judge(host, judge, 16)?;                        // `judge` is a program: see the link
    return ok(evolve_try(host, candidate).accepted)
}

// `cost` is what came of one piece of work, such as the minutes it took; 0 is perfect.
def finished(host: &EvolveHost, cost: f64) -> result<bool, str> effect io, alloc {
    val undone = evolve_report(host, cost)?
    if undone { println("the last upgrade made things worse and was undone") }
    return ok(undone)
}
```

[Judging by the result](governed-evolution.md#judging-by-the-result) shows how to
write a judge.

**Records:** `EvolveHost`, `EvolveOutcome`

**Functions:** `evolve_open`, `evolve_call`, `evolve_propose`, `evolve_rollback`, `evolve_generation`, `evolve_audit_verify`, `evolve_close`, `evolve_try`, `evolve_ask`, `evolve_undo`, `evolve_audit_count`, `evolve_search`, `evolve_fill`, `evolve_judge`, `evolve_report`

Limits: it needs the compiler, so it works in the interpreter and where the
`iris_evolve_host` library is found: beside the program, beside the `iris` that started it, or
where `IRIS_EVOLVE_LIB` says. It gives an error elsewhere. The scenarios and the
judge decide what "better" means: what they do not test can get worse.

---

## serial

Line-oriented serial I/O communication for microcontrollers and peripheral sensor buses.

```iris
bring std.serial

when serial_open("COM3", 115200) {
    ok(port) => {
        serial_write_line(port, "PING");
        when serial_read_line(port) {
            ok(line) => println(line),
            err(e) => println("read failed: " + e),
        }
        serial_close(port);
    }
    err(e) => println("could not open the port: " + e),
}
```

**Records:** `Serial { file: i64, port: str, baud: i64 }`

**Functions:** `serial_open`, `serial_close`, `serial_read_line`, `serial_write_line`, `serial_configure`, `checksum`, `frame`, `frame_verify`, `frame_payload`, `frame_kind`, `encode_reading`, `encode_write`, `encode_query`, `parse_reading`, `parse_write`, `serial_send_reading`, `serial_write_pin`, `serial_poll`, `crc16`, `crc32`, `cobs_encode`, `cobs_decode`, `packet_encode`, `packet_decode`, `packet_reader`, `packets_from`, `serial_write_bytes`, `serial_read_bytes`, `packet_link`, `link_ask`

**Packets.** The text lines above are easy to type and read. For more data, or
commands that must arrive, send packets: bytes of any value in COBS frames
(Cheshire and Baker 1999) with a CRC-16. `link_ask` sends a request again until its
answer comes, and the device can tell a repeated request by its number:

```iris
bring std.serial

def read_sensor(port: &mut Serial) -> result<i64, str> effect fs, alloc, random, time, throw {
    val link = packet_link()
    val answer = link_ask(&mut link, port, 1, [7], 200, 5)?        // kind 1, payload 7: 5 tries of 200 ms
    println("sent again " + to_str(link.resent) + " times")
    return ok(answer[0] * 256 + answer[1])
}
```

The device has to keep the number of the last request with its answer, and give
that answer again, without acting, when the number comes again. In C, with `crc16`
and `cobs_encode` as in this module:

```c
// packet: kind, sequence, payload..., then the inverted CRC-16, high byte first
if (sequence != last_sequence) { last_sequence = sequence; answer_size = act(payload, answer); }
send_packet(kind, sequence, answer, answer_size);
```

`packet_reader` and `packets_from` take packets out of a stream for devices that
send by themselves; `Wire` is the trait to implement for a simulated device.
Checked against the published COBS examples, every single wrong bit in a packet,
and a simulated line that loses or damages 15 of 100 packets: 150 of 150 requests
answered, each acted on once (`tests/test_serial_packets.iris`). **Not** run with a
physical board.

---

## speculation

Speculative execution, invariant sandboxing, and reversible transactional rollbacks for safety-critical control pipelines.

```iris
bring std.speculation

val candidate = || { 40 + 2 }
val validator = |x: i64| { x > 0 && x <= 100 }
val result = speculate(candidate, validator) // some(42)

val tx_res = speculate_transactional(validator, || {
    // Reversible allocations and staged writes
    42
})
```

**Records:** `SpeculationOutcome[T] { success: bool, value: option<T>, reason: str }`

**Functions:** `speculate`, `speculate_transactional`, `speculate_with_fallback`, `speculate_envelope`

---

## sql

Embedded SQLite connector helpers and tabular query extraction for supervised learning.

```iris
bring std.sql

val db = sql_open("telemetry.db")
val _  = sql_exec(db, "CREATE TABLE IF NOT EXISTS log (id INT, val REAL);")
val rows = sql_query(db, "SELECT * FROM log;")
sql_close(db);
```

`sql_exec` gives -1 on a failure and `sql_query` no rows. `sql_error()` says why the
last call of the thread failed, and is empty if it did not, so it tells an empty
result from a failure.

**Functions:** `sql_open`, `sql_exec`, `sql_query`, `sql_query_params`, `sql_exec_params`, `sql_error`, `sql_close`, `sql_query_xy_params`, `sql_parse_f64_or_zero`, `sql_rows_to_f64_column`, `sql_query_f64_column`, `sql_rows_to_xy`, `sql_query_xy`

---

## svg

Lightweight vector graphics generation in XML SVG format.

```iris
bring std.svg

var ctx = svg_new(200, 200)
ctx = svg_rect(ctx, 10.0, 10.0, 50.0, 50.0, "#ff0000");
ctx = svg_circle(ctx, 100.0, 100.0, 30.0, "#00ff00");
svg_save(ctx, "drawing.svg");
```

**Records:** `SVGContext { width: i64, height: i64, content: str }`

**Functions:** `svg_new`, `svg_rect`, `svg_circle`, `svg_line`, `svg_text`, `svg_save`

---

## table

In-memory relational table manipulation with column schemas and tab-encoded rows.

```iris
bring std.table

var t = table_new(list("id", "status"))
t = table_insert(t, list("1", "active"));
t = table_insert(t, list("2", "pending"));
val len = table_len(t)                  // 2
val row = table_decode_row(list_get(t.rows, 0))  // "1", "active"
val active = table_where(t, "status", "active")  // a table with one row
```

**Records:** `Table { columns: list<str>, rows: list<str> }`

**Functions:** `table_new`, `table_insert`, `table_len`, `table_col_idx`, `table_select`, `table_encode_row`, `table_decode_row`, `table_where`, `table_to_csv`

---

## termplot

ASCII text-mode plotting for terminal diagnostics and console visualization.

```iris
bring std.termplot

val vals = list(1.0, 3.5, 7.2, 5.0, 2.1)
term_plot_bar(vals, 20, "Telemetry Distribution");
```

**Functions:** `term_plot_bar`

---

## UI text formatting

Import `std.ui` to use these widgets alongside `ui_label`. Each call adds one
label to the tree and returns its node ID. The native window, headless renderer
and SVG mirror share the same run positions and rules. The accessible label
contains the readable text, including a linear representation of the equation.

```iris
bring std.ui

def main() -> i64 {
    val tree = ui_new()
    val style = UiStyle { fg: tree.theme.fg, font_size: 18.0, max_w: 480.0 }
    val title = ui_markdown(&mut tree, "title", "**Mean** of $n$ samples", style)
    val mean = ui_latex(&mut tree, "mean", r"\frac{\sum_{i=1}^{n} x_i}{n}", style)
    val note = ui_rich_text(&mut tree, "note", "Use <b>all</b> samples, starting at x<sub>1</sub>.", style)
    val root = ui_col(&mut tree, "report", UiStyle { padding: 16.0 }, list(title, mean, note))
    val view = ui_layout(ui_set_root(tree, root), 520.0, 260.0)
    assert(ui_node_rect(view, "mean").h > ui_node_rect(view, "title").h)
    assert(contains(ui_render_svg(view), "∑"))
    return 0
}
```

| Widget | Supported input |
| --- | --- |
| `ui_latex` | Bare math, `$…$`, `$$…$$`, `\(…\)` or `\[…\]`. Use braces for groups, `^` and `_` for scripts, `\frac{a}{b}`, `\sqrt{x}`, Greek letters, common operators and arrows, `\mathbf`, `\mathit`, `\text`, `\texttt` and `\underline`. |
| `ui_markdown` | ATX headings, bullet lines starting with `- ` or `* `, bold, italic, strikethrough, inline code, triple-backtick fences and inline math. |
| `ui_rich_text` | Paired `<b>`, `<strong>`, `<i>`, `<em>`, `<u>`, `<s>`, `<code>`, `<sup>` and `<sub>` tags, `<br>` and inline math. |
| `ui_label` | Literal text. Use it for content that should never be interpreted as markup. |

These are display subsets. The UI never runs TeX, expands macros, interprets
HTML or loads external content. Use IRIS raw strings to keep backslashes.
Unsupported command names stay visible. An incomplete group or a formula
nested more than 12 levels renders as literal input. Inline markup nests up to
10 levels. Delimiters must close on the same line, except for code fences.

Use `UiStyle.max_w` to wrap prose at word boundaries. Equations and code spans
stay together. Widths are estimates in logical pixels, so leave room for font
differences. Content outside the label is clipped. Use `font_size`, `fg`,
`line_height`, `align` and `padding` to place the text.

For static content, call `ui_typeset(source, UiTextFormat.Latex, style)` once
outside the frame pool. Pass the retained result to
`ui_formatted_label(&mut tree, "formula", &mut layout)` on each frame.
`UiTextFormat.Markdown` and `UiTextFormat.RichText` work the same way.
Rebuild the layout when the text, style or wrapping width changes.
`ui_text_bounds(node, layout)` gives the content rectangle in viewport coordinates.
The standalone `std.ui_text` module exposes measurement and run geometry without
a native host.

For editable text, `ui_editor_command` accepts `bold`, `italic`, `underline`,
`strikethrough`, `superscript`, `subscript` and `clear-format`. The corresponding
`UiRevision.marks` bits are 1, 2, 4, 8, 16 and 32. The two script positions
are mutually exclusive. Without a selection the command changes the typing
style. Code documents ignore these formatting commands. `std.ui_studio` adds
the editor toolbar and `ui_editor_action`.

Try the live equation field in [Component Lab](../projects/ui_components/README.md)
with `iris run projects/ui_components/main.iris -- --page editors`.

---

## uncertainty

Confidence estimation, Bayesian updating, and uncertainty quantification for adaptive control systems.

```iris
bring std.uncertainty

val prior = nig_default()
val post1 = nig_update(prior, 12.5)
val mean  = nig_mean(post1)
val var_e = nig_predictive_variance(post1)
```

**Types:** `NormalInvGamma = (f64, f64, f64, f64)`

**Functions:** `nig_prior`, `nig_default`, `nig_update`, `nig_update_batch`, `nig_mean`, `nig_predictive_variance`, `nig_std_of_mean`, `nig_dof`, `nig_credible_interval`, `nig_mean_credible_interval`, `bernoulli_entropy`, `variance_confidence`, `error_confidence`, `softmax`, `categorical_entropy`, `gaussian_posterior_mean`, `gaussian_posterior_precision`, `gaussian_credible_interval`, `risk_adjusted_predict`, `prob_exceeds_threshold`, `mle_variance`, `sample_variance`, `student_t_below`, `student_t_quantile`, `nig_predictive_interval`, `conformal_width`, `calibration_error`, `brier_score`, `adaptive_level_new`, `adaptive_level`, `adaptive_level_update`, `crps_normal`, `temperature_fit`, `kalman_new`, `kalman_predict`, `kalman_moved`, `kalman_update`, `kalman_correct`, `gp_fit`, `gp_tune`, `gp_predict`

**How far off can it be?** Given the errors a model made on data it did not learn
from, `conformal_width` is the width around its next answer that holds with the
probability you ask for, whatever the errors look like, as long as new data are
like the old (Lei and others 2018). When they change, `adaptive_level` follows
(Gibbs and Candes 2021): with errors that grew fourfold, ranges meant to hold 90% of
the time held 90%.

```iris
bring std.uncertainty

def ranges(errors: list<f64>, answers: list<f64>, truths: list<f64>) -> i64 effect alloc, throw {
    var level = adaptive_level_new(0.9, 0.02)
    var held = 0
    for i in 0..len(answers) {
        val width = conformal_width(errors, adaptive_level(level))
        val holds = abs(answers[i] - truths[i]) <= width
        if holds { held = held + 1 }
        adaptive_level_update(&mut level, holds)
        list_push(errors, abs(answers[i] - truths[i]))
    }
    return held
}

// Position and speed from a position sensor, ten times a second.
def follow(measured: list<f64>) -> list<f64> effect alloc, throw {
    val filter = kalman_new([0.0, 0.0], [1.0, 0.0, 0.0, 1.0])
    for m in measured {
        kalman_predict(&mut filter, [1.0, 0.1, 0.0, 1.0], [0.0001, 0.0, 0.0, 0.01])
        kalman_update(&mut filter, [1.0, 0.0], [0.25], [m])
    }
    return filter.state
}
```

**Also:** `gp_fit`, `gp_tune` and `gp_predict` (Gaussian processes: a value and its
variance from few examples; the work grows with the cube of their number),
`kalman_moved` and `kalman_correct` (for models that are not linear, and to refuse
a measurement that is too surprising), `temperature_fit` (Guo and others 2017) for
classifiers that are too sure, `calibration_error`, `brier_score`, `crps_normal`,
`student_t_below`, `student_t_quantile`, `nig_predictive_interval` (wider than
`nig_credible_interval` when there are few observations, as it must be).
Matrices are lists, row after row. The filter agrees with exact fractions to
2.1e-14 and the Gaussian process with a separate program to 1.8e-15.

---

## unicode

Unicode UTF-8 codepoint decoding, character properties, and multibyte string utilities.

```iris
bring std.unicode

val text = "hello 🌍"
val count = codepoint_count(text.clone())  // 7
val first_cp = decode_at(text, 0)       // (104, 1)
```

**Functions:** `is_continuation`, `codepoint_count`, `decode_at`, `codepoint_at`, `is_ascii_letter`, `is_ascii_digit`, `is_whitespace`, `is_letter`, `is_digit`, `word_count`, `category`

---

## Production lifecycle additions

`std.ml` adds `ModelSession`, `ModelHealth`, and `ModelRegistry` with versioned
backend discovery, open/run/batch/train/close, request/failure counts, mean
latency and health degradation. `std.ais` adds `AgentRuntime`, `AgentStep`,
`agent_record_outcome`, and `agent_production_step`; repeated failures or
homeostatic risk force the caller-provided emergency action.
