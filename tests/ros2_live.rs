//! `std.ros2` against a real ROS 2 install: rclcpp generic publishers and
//! subscriptions, services, parameters, rclcpp_lifecycle, tf2 and
//! rclcpp_action, all inside one IRIS program per test.
//!
//! These need the bridge (`python build_ros2_bridge.py`, which leaves
//! iris_ros2.dll / libiris_ros2.so in the repository root) and a ROS 2
//! environment the bridge can load from (a sourced shell, or the ROS 2 bin
//! directory on PATH). Without them every test here says so and passes.
//!
//! Each program runs as a native binary, in the interpreter
//! (`IRIS_FORCE_INTERP=1`) and, where LLVM ORC is available, in-process
//! through the JIT.

use std::path::{Path, PathBuf};

use iris::codegen::llvm_orc::{is_orc_jit_available, OrcJitEngine};
use iris::compile_file_to_module;

fn bridge_library() -> Option<PathBuf> {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    ["iris_ros2.dll", "libiris_ros2.so"]
        .iter()
        .map(|name| root.join(name))
        .find(|path| path.exists())
}

#[cfg(windows)]
fn loadable(path: &Path) -> bool {
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "kernel32")]
    extern "system" {
        fn LoadLibraryW(name: *const u16) -> *mut std::ffi::c_void;
    }
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    unsafe { !LoadLibraryW(wide.as_ptr()).is_null() }
}

#[cfg(unix)]
fn loadable(path: &Path) -> bool {
    extern "C" {
        fn dlopen(name: *const std::os::raw::c_char, flags: i32) -> *mut std::ffi::c_void;
    }
    let name = std::ffi::CString::new(path.to_string_lossy().as_bytes()).unwrap();
    unsafe { !dlopen(name.as_ptr(), 2).is_null() }
}

/// Whether the bridge can run here; explains why not when it cannot.
fn ros2_ready(test: &str) -> bool {
    let Some(library) = bridge_library() else {
        eprintln!("{test}: skipped -- no ROS 2 bridge built (run `python build_ros2_bridge.py`)");
        return false;
    };
    if !loadable(&library) {
        eprintln!(
            "{test}: skipped -- {} does not load (source a ROS 2 environment first)",
            library.display()
        );
        return false;
    }
    use_bridge(&library);
    true
}

/// Makes every backend load `library`, the bridge built in this repository.
/// `std.ros2` takes `IRIS_ROS2_LIB` first, and the environment may name
/// another copy (an installed one, say), which would otherwise be the bridge
/// under test. Programs
/// this process starts inherit the variable; ORC runs them inside it, where
/// the runtime reads it with the C library's `getenv` -- on Windows only
/// `_putenv_s` updates what that reads. Every test calls this before
/// running anything, so nothing reads the variable while it changes.
fn use_bridge(library: &Path) {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        if let Some(named) = std::env::var_os("IRIS_ROS2_LIB") {
            let same = std::fs::canonicalize(&named).ok() == std::fs::canonicalize(library).ok();
            if !same {
                eprintln!(
                    "ros2_live: testing {}, not {} (IRIS_ROS2_LIB)",
                    library.display(),
                    Path::new(&named).display()
                );
            }
        }
        #[cfg(windows)]
        {
            extern "C" {
                fn _putenv_s(
                    name: *const std::os::raw::c_char,
                    value: *const std::os::raw::c_char,
                ) -> i32;
            }
            let name = std::ffi::CString::new("IRIS_ROS2_LIB").unwrap();
            let value = std::ffi::CString::new(library.to_string_lossy().as_bytes()).unwrap();
            assert_eq!(
                unsafe { _putenv_s(name.as_ptr(), value.as_ptr()) },
                0,
                "set IRIS_ROS2_LIB"
            );
        }
        std::env::set_var("IRIS_ROS2_LIB", library);
    });
}

/// Runs `source` as a native binary and in the interpreter, and `function`
/// through ORC; the program's asserts are the test.
///
/// The binary is built and run here rather than through `EmitKind::Eval`,
/// which falls back to the interpreter when the native program fails -- a
/// native assert failure would pass unnoticed.
fn run_backends(source: &str, name: &str, function: &str) {
    let dir = std::env::temp_dir();
    let path = dir.join(format!("iris_ros2_live_{name}_{}.iris", std::process::id()));
    std::fs::write(&path, source).expect("write ROS 2 fixture");
    let module = compile_file_to_module(&path).expect("compile ROS 2 module");

    let exe = dir.join(format!(
        "iris_ros2_live_{name}_{}{}",
        std::process::id(),
        std::env::consts::EXE_SUFFIX
    ));
    let exe = iris::codegen::build::build_binary(&module, &exe).expect("build ROS 2 program");
    // From the repository root, where the bridge library is.
    let run = std::process::Command::new(&exe)
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .output()
        .expect("run ROS 2 program");
    let stdout = String::from_utf8_lossy(&run.stdout);
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert!(
        run.status.success(),
        "{name}: native run failed ({}):\n{stdout}\n{stderr}",
        run.status
    );
    let _ = std::fs::remove_file(&exe);

    let interp = std::process::Command::new(env!("CARGO_BIN_EXE_iris"))
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .env("IRIS_FORCE_INTERP", "1")
        .args(["--emit", "eval"])
        .arg(&path)
        .output()
        .expect("run ROS 2 program in the interpreter");
    assert!(
        interp.status.success(),
        "{name}: interpreter run failed ({}):\n{}\n{}",
        interp.status,
        String::from_utf8_lossy(&interp.stdout),
        String::from_utf8_lossy(&interp.stderr)
    );

    if is_orc_jit_available() {
        let engine = OrcJitEngine::new().expect("create ORC session");
        let loaded = engine.load_module(&module).expect("load ROS 2 module");
        assert_eq!(
            loaded.call_i64_0(function).expect("call through ORC"),
            0,
            "{name}: ORC"
        );
        eprintln!("{name}: native, interpreter and ORC");
    } else {
        eprintln!("{name}: native and interpreter -- LLVM ORC is unavailable here");
    }
    let _ = std::fs::remove_file(path);
}

const TOPICS: &str = r#"
bring std.ros2

def matched(ctx: &ROS2Context, p: &ROS2Publisher) -> bool {
    var tries = 0
    while publisher_matches(p) < 1 && tries < 300 {
        spin_some(ctx, 10);
        sleep_ms(10);
        tries = tries + 1
    };
    publisher_matches(p) > 0
}

def topics_contract() -> i64 {
    val ctx = context_create()
    assert(ctx.handle != 0);
    val node = node_create(ctx, "iris_live_topics", "")
    assert(node.handle != 0);

    // Typed helpers carry exact doubles.
    val tw_pub = publisher_create(node, "/iris_live/topics/twist", "geometry_msgs/msg/Twist")
    val tw_sub = subscription_create(node, "/iris_live/topics/twist", "geometry_msgs/msg/Twist")
    assert(matched(ctx, tw_pub));
    assert(publish_twist(tw_pub, make_twist(1.25, 0.0, 0.0, 0.0, 0.0, 0.1)));
    assert(wait_for_message(tw_sub, 5000));
    val got = take_twist(tw_sub)
    assert(is_some(got));
    val t = unwrap(got)
    assert(t.linear.x == 1.25 && t.angular.z == 0.1);

    // Any installed type, by field path, delivered as an event.
    val scan_pub = publisher_create_qos(node, "/iris_live/topics/scan", "sensor_msgs/msg/LaserScan", qos_sensor_data())
    val scan_sub = subscription_create_qos(node, "/iris_live/topics/scan", "sensor_msgs/msg/LaserScan", qos_sensor_data())
    assert(matched(ctx, scan_pub));
    var scan = publisher_msg(scan_pub)
    scan = msg_set_str(scan, "header.frame_id", "laser");
    scan = msg_set_stamp(scan, "header.stamp", 1500000007);
    val ranges: list<f64> = list()
    list_push(ranges, 0.5);
    list_push(ranges, 1.75);
    list_push(ranges, 3.0);
    scan = msg_set_f64s(scan, "ranges", ranges);
    scan = msg_set_f64(scan, "ranges[3]", 4.25);
    assert(publish_msg(scan_pub, scan));
    msg_free(scan);
    var seen = false
    var spins = 0
    while !seen && spins < 200 {
        val ev = spin_once(ctx, 50)
        if is_message(ev, scan_sub) {
            val m = ev.message
            val rs = msg_f64s(m, "ranges")
            assert(list_len(rs) == 4 && list_get(rs, 1) == 1.75 && list_get(rs, 3) == 4.25);
            assert(msg_str(m, "header.frame_id") == "laser");
            assert(msg_stamp(m, "header.stamp") == 1500000007);
            assert(msg_type(m) == "sensor_msgs/msg/LaserScan");
            seen = true
        };
        spins = spins + 1
    };
    assert(seen);

    // JSON in and out, and the type's schema.
    val imu = msg_from_json("sensor_msgs/msg/Imu", "{\"linear_acceleration\": {\"z\": 9.80665}}")
    assert(msg_f64(imu, "linear_acceleration.z") == 9.80665);
    assert(msg_len(imu, "orientation_covariance") == 9);
    assert(msg_get_json(imu, "angular_velocity") == "{\"x\":0.0,\"y\":0.0,\"z\":0.0}");
    msg_free(imu);
    assert(contains(msg_schema("std_msgs/msg/String"), "\"data\""));

    // A wall timer ticks through the same event loop.
    val timer = wall_timer_create(node, 20)
    var ticks = 0
    var rounds = 0
    while ticks < 2 && rounds < 200 {
        val ev = spin_once(ctx, 50)
        if is_timer(ev, timer) { ticks = ticks + 1 };
        rounds = rounds + 1
    };
    assert(ticks == 2);
    assert(timer_destroy(timer));

    assert(context_destroy(ctx));
    0
}

def main() -> i64 { topics_contract() }
"#;

const SERVICES: &str = r#"
bring std.ros2

def services_contract() -> i64 {
    val ctx = context_create()
    val node = node_create(ctx, "iris_live_services", "")
    assert(node.handle != 0);

    val srv = service_create(node, "/iris_live/services/add", "example_interfaces/srv/AddTwoInts")
    val cli = client_create(node, "/iris_live/services/add", "example_interfaces/srv/AddTwoInts")
    assert(client_wait_service(cli, 5000));
    var req = client_request(cli)
    req = msg_set_i64(req, "a", 40);
    req = msg_set_i64(req, "b", 2);
    val token = client_send(cli, req)
    msg_free(req);
    var answered = false
    var tries = 0
    while !answered && tries < 200 {
        val ev = spin_once(ctx, 50)
        if is_request(ev, srv) {
            val request = request_of(ev.clone())
            val sum = msg_i64(request, "a") + msg_i64(request, "b")
            msg_set_i64(response_of(ev), "sum", sum);
            assert(service_reply(srv, ev));
            answered = true
        };
        tries = tries + 1
    };
    assert(answered);
    val resp = client_wait_response(cli, token, 5000)
    assert(is_some(resp) && msg_i64(unwrap(resp), "sum") == 42);

    // Parameters are rclcpp's: descriptors are enforced.
    assert(param_declare_f64_range(node, "gain", 1.5, 0.0, 2.0, "P gain") == 1.5);
    assert(!param_set_f64(node, "gain", 3.0));
    assert(param_f64(node, "gain") == 1.5);
    assert(param_set_f64(node, "gain", 0.25) && param_f64(node, "gain") == 0.25);
    assert(param_declare_i64_range(node, "rate", 50, 1, 100, "Hz") == 50);
    assert(!param_set_i64(node, "rate", 500));
    assert(param_declare_str(node, "frame", "base_link") == "base_link");
    assert(param_declare_bool(node, "enabled", true));
    assert(param_declare_json(node, "weights", "[0.5, 1.5]", "") == "[0.5,1.5]");
    assert(param_type(node, "weights") == PARAM_DOUBLE_ARRAY);
    assert(param_has(node, "use_sim_time"));
    assert(!node_uses_sim_time(node));

    assert(context_destroy(ctx));
    0
}

def main() -> i64 { services_contract() }
"#;

const LIFECYCLE_TF: &str = r#"
bring std.ros2

def lifecycle_tf_contract() -> i64 {
    val ctx = context_create()

    val managed = lifecycle_node_create(ctx, "iris_live_managed", "")
    assert(managed.handle != 0);
    assert(lifecycle_state(managed) == LIFECYCLE_UNCONFIGURED);
    val lpub = publisher_create(managed, "/iris_live/lifecycle/out", "std_msgs/msg/String")
    assert(!publish_string(lpub, "dropped while inactive"));
    assert(lifecycle_configure(managed) == LIFECYCLE_INACTIVE);
    assert(lifecycle_activate(managed) == LIFECYCLE_ACTIVE);
    assert(publish_string(lpub, "published while active"));
    assert(lifecycle_set_result(managed, ON_DEACTIVATE, CALLBACK_FAILURE));
    assert(lifecycle_deactivate(managed) == LIFECYCLE_ACTIVE);
    var configured = false
    var activated = false
    var rounds = 0
    while rounds < 20 {
        val ev = spin_once(ctx, 0)
        if is_transition(ev, managed) && ev.id == ON_CONFIGURE { configured = true };
        if is_transition(ev, managed) && ev.id == ON_ACTIVATE { activated = true };
        rounds = rounds + 1
    };
    assert(configured && activated);

    // tf2's own buffer: chains and inverses.
    var buffer = transform_buffer_new()
    val base = Transform {
        translation: Vector3 { x: 1.0, y: 2.0, z: 3.0 },
        rotation: Quaternion { x: 0.0, y: 0.0, z: 0.0, w: 1.0 }
    }
    val laser = Transform {
        translation: Vector3 { x: 0.5, y: 0.0, z: 0.0 },
        rotation: Quaternion { x: 0.0, y: 0.0, z: 0.0, w: 1.0 }
    }
    buffer = transform_buffer_set(buffer, StampedTransform { parent_frame: "map", child_frame: "base_link", stamp_ns: 10, transform: base.clone() });
    buffer = transform_buffer_set(buffer, StampedTransform { parent_frame: "base_link", child_frame: "laser", stamp_ns: 10, transform: laser });
    val chained = transform_buffer_lookup(buffer, "map", "laser")
    assert(is_some(chained) && unwrap(chained).translation.x == 1.5);
    val reverse = transform_buffer_lookup(buffer, "laser", "map")
    assert(is_some(reverse) && unwrap(reverse).translation.x == 0.0 - 1.5);
    assert(is_none(transform_buffer_lookup(buffer, "map", "nowhere")));

    // /tf_static from a broadcaster to a listener, over DDS.
    val node = node_create(ctx, "iris_live_tf", "")
    val listener = tf_buffer_create(node)
    val bc = tf_static_broadcaster_create(node)
    assert(tf_send(bc, "iris_live_world", "iris_live_robot", base));
    var found = false
    var waits = 0
    while !found && waits < 200 {
        spin_once(ctx, 25);
        found = tf_can_transform(listener, "iris_live_world", "iris_live_robot");
        waits = waits + 1
    };
    assert(found);
    val heard = tf_lookup(listener, "iris_live_world", "iris_live_robot")
    assert(is_some(heard) && unwrap(heard).translation.z == 3.0);

    assert(context_destroy(ctx));
    0
}

def main() -> i64 { lifecycle_tf_contract() }
"#;

const ACTIONS: &str = r#"
bring std.ros2

def actions_contract() -> i64 {
    val ctx = context_create()
    val node = node_create(ctx, "iris_live_actions", "")
    val server = action_server_create(node, "/iris_live/fibonacci", "example_interfaces/action/Fibonacci")
    val client = action_client_create(node, "/iris_live/fibonacci", "example_interfaces/action/Fibonacci")
    assert(action_wait_server(client, 5000));

    // Goal, feedback, result.
    var goal = action_goal_msg(client)
    goal = msg_set_i64(goal, "order", 4);
    val token = action_send_goal(client, goal)
    msg_free(goal);
    var feedbacks = 0
    var accepted = false
    var finished = false
    var rounds = 0
    while !finished && rounds < 400 {
        val ev = spin_once(ctx, 25)
        if is_goal(ev, server) {
            val g = goal_of(ev)
            assert(msg_i64(goal_request(g), "order") == 4);
            msg_set_json(goal_feedback_msg(g), "sequence", "[0,1,1]");
            assert(goal_publish_feedback(g));
            msg_set_json(goal_result_msg(g), "sequence", "[0,1,1,2,3]");
            assert(goal_succeed(g))
        };
        if ev.kind == EVENT_GOAL_RESPONSE && ev.source == client.handle { accepted = ev.aux == 1 };
        if ev.kind == EVENT_FEEDBACK && ev.source == client.handle { feedbacks = feedbacks + 1 };
        if ev.kind == EVENT_RESULT && ev.source == client.handle {
            assert(ev.id == token && ev.aux == GOAL_SUCCEEDED);
            assert(msg_get_json(ev.message, "sequence") == "[0,1,1,2,3]");
            finished = true
        };
        rounds = rounds + 1
    };
    assert(finished && accepted && feedbacks == 1);

    // Cancellation: the server sees CANCELING and finishes the goal canceled.
    var long_goal = action_goal_msg(client)
    long_goal = msg_set_i64(long_goal, "order", 40);
    val long_token = action_send_goal(client, long_goal)
    msg_free(long_goal);
    var cancel_code = 0 - 1
    var outcome = 0
    var steps = 0
    while outcome == 0 && steps < 400 {
        val ev = spin_once(ctx, 25)
        if is_goal(ev, server) { assert(action_cancel(client, long_token)) };
        if is_cancel(ev, server) {
            val g = goal_of(ev)
            assert(goal_is_canceling(g));
            assert(goal_canceled(g))
        };
        if ev.kind == EVENT_CANCEL_RESPONSE && ev.source == client.handle { cancel_code = ev.aux };
        if ev.kind == EVENT_RESULT && ev.source == client.handle { outcome = ev.aux };
        steps = steps + 1
    };
    assert(cancel_code == 0 && outcome == GOAL_CANCELED);
    assert(action_status(client, long_token) == GOAL_CANCELED);

    assert(context_destroy(ctx));
    0
}

def main() -> i64 { actions_contract() }
"#;

// A 0 ms spin runs the work that is ready. The bridge used to return at the
// 0 ms deadline before running the executor, so spin_once(ctx, 0) never
// delivered a message that was already waiting (docs/known-issues.md).
const SPIN_ZERO: &str = r#"
bring std.ros2

def spin_zero_contract() -> i64 {
    val ctx = context_create()
    assert(ctx.handle != 0);
    val node = node_create(ctx, "iris_live_spin_zero", "")
    assert(node.handle != 0);
    val chatter = publisher_create(node, "/iris_live/spin_zero", "std_msgs/msg/String")
    val chatter_sub = subscription_create(node, "/iris_live/spin_zero", "std_msgs/msg/String")
    var tries = 0
    while publisher_matches(chatter) < 1 && tries < 300 {
        spin_some(ctx, 10);
        sleep_ms(10);
        tries = tries + 1
    };
    assert(publisher_matches(chatter) > 0);

    // Nothing is waiting: a 0 ms spin comes back at once, without an event.
    assert(spin_once(ctx, 0).kind == EVENT_NONE);

    // Published, then only 0 ms spins: each runs the work that is ready, so
    // the waiting messages arrive, one per call, in order.
    assert(publish_string(chatter, "first"));
    assert(publish_string(chatter, "second"));
    sleep_ms(50);
    val got: list<str> = list()
    var polls = 0
    while list_len(got) < 2 && polls < 100 {
        val ev = spin_once(ctx, 0)
        if is_message(ev, chatter_sub) {
            list_push(got, msg_str(ev.message, "data"))
        } else {
            sleep_ms(10)
        };
        polls = polls + 1
    };
    assert(list_len(got) == 2, "spin_once(ctx, 0) delivered " + to_str(list_len(got)) + " of 2 messages in " + to_str(polls) + " calls");
    assert(list_get(got, 0) == "first" && list_get(got, 1) == "second");
    assert(spin_once(ctx, 0).kind == EVENT_NONE);

    assert(context_destroy(ctx));
    0
}

def main() -> i64 { spin_zero_contract() }
"#;

// A context served by a thread of the bridge, events for several threads and
// groups; QoS times and their events; simulated time and waiting for a
// transform.
const SERVED: &str = r#"
bring std.ros2
bring std.time

/// Takes events for `ms` milliseconds as a handler would that needs `work_ms`
/// for each. `inside` is how many handlers are at work, `most` the most so far.
def handle_events(ctx: &ROS2Context, ms: i64, work_ms: i64, inside: atomic<i64>, most: atomic<i64>, handled: atomic<i64>) -> unit {
    val start = now_ms()
    while now_ms() - start < ms {
        val ev = spin_once(ctx, 20)
        if ev.kind == EVENT_MESSAGE {
            val n = atomic_add(inside, 1)
            if n > atomic_load(most) { atomic_store(most, n) }
            // The message is still this thread's after the work.
            val before = msg_i64(ev.message, "data")
            sleep_ms(work_ms);
            assert(msg_i64(ev.message, "data") == before)
            atomic_add(inside, -1)
            atomic_add(handled, 1)
        }
    }
    event_done(ctx);
}

def matched(publisher: &ROS2Publisher, ctx: &ROS2Context) -> bool {
    var tries = 0
    while publisher_matches(publisher) < 1 && tries < 300 {
        spin_some(ctx, 10);
        sleep_ms(10);
        tries = tries + 1
    }
    publisher_matches(publisher) > 0
}

/// Three threads handle twelve messages; how many at once?
def at_once(ctx: &ROS2Context, publisher: &ROS2Publisher) -> i64 {
    val inside: atomic<i64> = atomic(0)
    val most: atomic<i64> = atomic(0)
    val handled: atomic<i64> = atomic(0)
    for i in 0..12 { assert(publish_int64(publisher, i)) }
    par for t in 0..3 { handle_events(ctx, 900, 30, inside, most, handled) }
    assert(atomic_load(handled) == 12, f"{atomic_load(handled)} of 12 messages were handled")
    atomic_load(most)
}

def threads_contract() -> i64 {
    val ctx = context_create()
    assert(ctx.handle != 0)
    val node = node_create(ctx, "iris_live_threads", "")
    val timer = wall_timer_create(node, 20)
    // Served by the program: a long calculation keeps the timer waiting.
    sleep_ms(300);
    assert(spin_some(ctx, 0) <= 2)
    // Served by a thread of the bridge: the timer goes on.
    assert(context_serve(ctx))
    assert(context_serve(ctx))
    sleep_ms(400);
    val ticks = spin_some(ctx, 0)
    assert(ticks >= 10, f"{ticks} ticks of 20 ms in 400 ms")
    assert(timer_destroy(timer))
    while spin_once(ctx, 0).kind != EVENT_NONE {}

    val numbers = publisher_create_qos(node, "/iris_live/threads", "std_msgs/msg/Int64", qos_keep_last(20))
    val sub = subscription_create_qos(node, "/iris_live/threads", "std_msgs/msg/Int64", qos_keep_last(20))
    assert(matched(numbers, ctx))
    val free = at_once(ctx, numbers)
    assert(free >= 2, f"without a group, {free} handler(s) at once")
    val group = group_create(ctx)
    assert(group_add(group, sub.handle))
    val grouped = at_once(ctx, numbers)
    assert(grouped == 1, f"in a group, {grouped} handlers at once")
    assert(context_destroy(ctx))
    0
}

/// The next event of kind `id` about the QoS of `source`, within three seconds.
def qos_event(ctx: &ROS2Context, source: i64, id: i64) -> ROS2Event {
    val start = now_ms()
    while now_ms() - start < 3000 {
        val ev = spin_once(ctx, 100)
        if ev.kind == EVENT_QOS && ev.source == source && ev.id == id { return ev }
    }
    panic("no event about QoS came")
    spin_once(ctx, 0)
}

def qos_contract() -> i64 {
    val ctx = context_create()
    val node = node_create(ctx, "iris_live_qos", "")

    // A deadline: a subscription hears that nothing came in time.
    val quick = qos_with_deadline(qos_default(), 100)
    val beat = publisher_create_qos(node, "/iris_live/beat", "std_msgs/msg/Int64", quick)
    val heard = subscription_create_qos(node, "/iris_live/beat", "std_msgs/msg/Int64", quick)
    assert(beat.handle != 0 && heard.handle != 0, ros2_error())
    assert(matched(beat, ctx))
    assert(publish_int64(beat, 1))
    assert(qos_event(ctx, heard.handle, QOS_DEADLINE_MISSED).aux >= 1)
    assert(qos_event(ctx, beat.handle, QOS_DEADLINE_MISSED).aux >= 1)
    assert(publisher_destroy(beat) && subscription_destroy(heard))

    // Liveliness: the publisher shows that it is alive, and then stops.
    val alive = qos_with_liveliness(qos_default(), LIVELINESS_BY_TOPIC, 200)
    val robot = publisher_create_qos(node, "/iris_live/robot", "std_msgs/msg/Int64", alive)
    val watch = subscription_create_qos(node, "/iris_live/robot", "std_msgs/msg/Int64", alive)
    assert(robot.handle != 0 && watch.handle != 0, ros2_error())
    assert(matched(robot, ctx))
    assert(publisher_assert_liveliness(robot))
    assert(qos_event(ctx, watch.handle, QOS_LIVELINESS_CHANGED).aux == 1)
    assert(qos_event(ctx, robot.handle, QOS_LIVELINESS_LOST).aux >= 1)
    assert(qos_event(ctx, watch.handle, QOS_LIVELINESS_CHANGED).aux == 0)
    assert(publisher_destroy(robot) && subscription_destroy(watch))

    // Policies that do not match: both sides are told which.
    val loose = QoSProfile { history: 1, depth: 5, reliability: 2, durability: 2, events: true }
    val strict = QoSProfile { history: 1, depth: 5, reliability: 1, durability: 2, events: true }
    assert(len(qos_conflict(loose, strict)) > 0)
    val offers = publisher_create_qos(node, "/iris_live/mismatch", "std_msgs/msg/Int64", loose)
    val wants = subscription_create_qos(node, "/iris_live/mismatch", "std_msgs/msg/Int64", strict)
    qos_event(ctx, wants.handle, QOS_INCOMPATIBLE);
    assert(event_text(ctx) == "reliability", event_text(ctx))
    assert(publisher_destroy(offers) && subscription_destroy(wants))

    // A lifespan: a message kept for those that come later goes out of date.
    for keep_ms in list(100, 60000) {
        val topic = f"/iris_live/kept_{keep_ms}"
        val kept = publisher_create_qos(node, topic, "std_msgs/msg/Int64", qos_with_lifespan(qos_latched(1), keep_ms))
        assert(publish_int64(kept, 7))
        sleep_ms(400);
        val late = subscription_create_qos(node, topic, "std_msgs/msg/Int64", qos_latched(1))
        assert(wait_for_message(late, 700) == (keep_ms > 1000), topic)
        assert(publisher_destroy(kept) && subscription_destroy(late))
    }
    val wrong = QoSProfile { history: 1, depth: 1, reliability: 1, durability: 2, liveliness: 2 }
    assert(publisher_create_qos(node, "/iris_live/wrong", "std_msgs/msg/Int64", wrong).handle == 0)
    assert(contains(ros2_error(), "liveliness"), ros2_error())
    assert(context_destroy(ctx))
    0
}

def time_and_frames_contract() -> i64 {
    val ctx = context_create()
    val world = node_create(ctx, "iris_live_world", "")
    // The robot's clock is the one that is published on /clock.
    val robot = node_create_with(ctx, "iris_live_sim", "", "--ros-args -p use_sim_time:=true", 0)
    assert(node_uses_sim_time(robot) && !node_uses_sim_time(world))
    val clock = publisher_create_qos(world, "/clock", "rosgraph_msgs/msg/Clock", qos_best_effort(1))
    assert(matched(clock, ctx))
    val timer = timer_create(robot, 1000)
    var fired = 0
    for second in 100..104 {
        val now = msg_set_stamp(msg_new("rosgraph_msgs/msg/Clock"), "clock", second * 1000000000)
        // Published until the robot's clock is there.
        var tries = 0
        while node_now_ns(robot) != second * 1000000000 && tries < 200 {
            assert(publish_msg(clock, now))
            if is_timer(spin_once(ctx, 10), timer) { fired = fired + 1 }
            tries = tries + 1
        }
        assert(node_now_ns(robot) == second * 1000000000, f"the clock says {node_now_ns(robot)}")
        val until = now_ms() + 100
        while now_ms() < until { if is_timer(spin_once(ctx, 10), timer) { fired = fired + 1 } }
        msg_free(now);
        // The clock began at 0, so its first time is a jump.
        if second == 100 { fired = 0 }
    }
    // Three seconds went by for the robot, and hardly one for the world.
    assert(fired == 3, f"a timer of one second fired {fired} times in three")

    // A transform that is not known yet: tf_wait waits for it.
    val buffer = tf_buffer_create(world)
    assert(is_none(tf_wait(buffer, "map", "arm", 50)))
    assert(len(ros2_error()) > 0)
    val local = tf_buffer_local()
    assert(is_none(tf_wait(local, "map", "arm", 20)))
    val arm = Transform { translation: make_vector3(1.0, 2.0, 3.0), rotation: Quaternion { x: 0.0, y: 0.0, z: 0.0, w: 1.0 } }
    val (theirs, pose) = (local.clone(), arm.clone())
    spawn {
        sleep_ms(150);
        tf_set(theirs, "map", "arm", 5, pose);
    }
    val found = tf_wait(local, "map", "arm", 5000)
    assert(is_some(found) && unwrap(found).translation.y == 2.0)
    assert(is_some(tf_wait_at(local, "map", "arm", 5, 1000)))
    assert(context_serve(ctx))
    val sends = tf_static_broadcaster_create(world)
    spawn {
        sleep_ms(150);
        tf_send(sends, "map", "base", arm);
    }
    val seen = tf_wait(buffer, "map", "base", 5000)
    assert(is_some(seen) && unwrap(seen).translation.z == 3.0, ros2_error())
    assert(context_destroy(ctx))
    0
}
"#;

fn run_served(name: &str, function: &str) {
    if ros2_ready(&format!("ros2_live_{name}")) {
        let source = format!("{SERVED}\ndef main() -> i64 {{ {function}() }}\n");
        run_backends(&source, name, function);
    }
}

#[test]
fn ros2_live_several_threads_and_groups() {
    run_served("threads", "threads_contract");
}

#[test]
fn ros2_live_deadline_liveliness_and_lifespan() {
    run_served("qos", "qos_contract");
}

#[test]
fn ros2_live_simulated_time_and_waiting_for_a_transform() {
    run_served("time_and_frames", "time_and_frames_contract");
}

#[test]
fn ros2_live_topics_any_type_json_and_timers() {
    if ros2_ready("ros2_live_topics") {
        run_backends(TOPICS, "topics", "topics_contract");
    }
}

#[test]
fn ros2_live_stdlib_contract() {
    if !ros2_ready("ros2_live_stdlib_contract") {
        return;
    }
    for interp in [false, true] {
        let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_iris"));
        if interp {
            command.env("IRIS_FORCE_INTERP", "1");
        } else {
            command.env_remove("IRIS_FORCE_INTERP");
        }
        let result = command
            .env("IRIS_ROS2_LIB", bridge_library().unwrap())
            .env("ROS_LOCALHOST_ONLY", "1")
            .env("ROS_DOMAIN_ID", (std::process::id() % 60 + 30).to_string())
            .env("IRIS_NATIVE_TIMEOUT", "90")
            .args(["--emit", "eval", "tests/fixtures/stdlib_ros2.iris"])
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}:\n{}\n{}",
            if interp { "interpreter" } else { "native" },
            String::from_utf8_lossy(&result.stdout),
            String::from_utf8_lossy(&result.stderr)
        );
    }
}

#[test]
fn ros2_live_services_and_parameters() {
    if ros2_ready("ros2_live_services") {
        run_backends(SERVICES, "services", "services_contract");
    }
}

#[test]
fn ros2_live_lifecycle_and_tf2() {
    if ros2_ready("ros2_live_lifecycle_tf") {
        run_backends(LIFECYCLE_TF, "lifecycle_tf", "lifecycle_tf_contract");
    }
}

#[test]
fn ros2_live_actions_with_feedback_and_cancel() {
    if ros2_ready("ros2_live_actions") {
        run_backends(ACTIONS, "actions", "actions_contract");
    }
}

#[test]
fn ros2_live_spin_once_zero_delivers_waiting_messages() {
    if ros2_ready("ros2_live_spin_zero") {
        run_backends(SPIN_ZERO, "spin_zero", "spin_zero_contract");
    }
}
