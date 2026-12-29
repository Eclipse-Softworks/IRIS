//! `zone_minutes` of `std.time`: the same on both backends, and right for the
//! time zone that the computer is set to.

use std::process::Command;

/// Winter and summer of 2026, 1975, 2100, and the hour at which summer time
/// begins and ends in Berlin.
const MOMENTS: [i64; 9] = [
    1_767_225_600,
    1_782_820_800,
    157_766_400,
    173_404_800,
    4_102_444_800,
    1_774_745_999,
    1_774_746_000,
    1_792_889_999,
    1_792_890_000,
];

/// What a program says on each backend, in `zone` where the system has a
/// variable for that.
fn minutes(zone: Option<&str>) -> Vec<Vec<i64>> {
    let dir = std::env::temp_dir().join(format!(
        "iris_time_zone_{}_{}",
        std::process::id(),
        zone.unwrap_or("own").replace('/', "_")
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let source = dir.join("zone.iris");
    let list = MOMENTS.map(|m| m.to_string()).join(", ");
    std::fs::write(
        &source,
        format!(
            "bring std.time\ndef main() -> i64 {{\n    for at in [{list}] {{ println(zone_minutes(at)) }}\n    0\n}}\n"
        ),
    )
    .unwrap();
    let exe = dir.join(if cfg!(windows) { "zone.exe" } else { "zone" });
    let iris = env!("CARGO_BIN_EXE_iris");
    let built = Command::new(iris)
        .arg("build")
        .arg(&source)
        .arg("-o")
        .arg(&exe)
        .output()
        .unwrap();
    assert!(built.status.success(), "{built:?}");
    let mut interpreted = Command::new(iris);
    interpreted
        .args(["--emit", "eval"])
        .arg(&source)
        .env("IRIS_FORCE_INTERP", "1");
    let said = [Command::new(&exe), interpreted].map(|mut command| {
        if let Some(zone) = zone {
            command.env("TZ", zone);
        }
        let run = command.output().unwrap();
        assert!(run.status.success(), "{run:?}");
        String::from_utf8_lossy(&run.stdout)
            .split_whitespace()
            .take(MOMENTS.len())
            .map(|n| n.parse().unwrap())
            .collect()
    });
    let _ = std::fs::remove_dir_all(dir);
    said.to_vec()
}

#[test]
fn both_backends_know_the_time_zone_of_this_computer() {
    let said = minutes(None);
    assert_eq!(said[0], said[1]);
    #[cfg(windows)]
    {
        // What Windows itself says, for this year.
        let ask = "foreach ($s in 1767225600, 1782820800, 1774745999, 1774746000) { \
                   [int][TimeZoneInfo]::Local.GetUtcOffset([DateTimeOffset]::FromUnixTimeSeconds($s)).TotalMinutes }";
        let run = Command::new("powershell")
            .args(["-NoProfile", "-Command", ask])
            .output()
            .unwrap();
        let known: Vec<i64> = String::from_utf8_lossy(&run.stdout)
            .split_whitespace()
            .map(|n| n.parse().unwrap())
            .collect();
        let ours: Vec<i64> = [0, 1, 5, 6].iter().map(|i| said[0][*i]).collect();
        assert_eq!(ours, known);
    }
}

#[cfg(unix)]
#[test]
fn summer_time_begins_and_ends_at_its_second() {
    // The rules are written out, so that no table of zones is needed.
    for said in minutes(Some("CET-1CEST,M3.5.0,M10.5.0/3")) {
        assert_eq!(said[..2], [60, 120]);
        assert_eq!(said[5..], [60, 120, 120, 60]);
    }
    for said in minutes(Some("SAST-2")) {
        assert!(said.iter().all(|m| *m == 120), "{said:?}");
    }
    for said in minutes(Some("NST3:30")) {
        assert!(said.iter().all(|m| *m == -210), "{said:?}");
    }
}
