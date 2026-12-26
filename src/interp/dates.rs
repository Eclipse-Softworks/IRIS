//! `datetime_format`, as `iris_datetime_format` in `src/runtime/iris_runtime.c`
//! writes it.

const DAYS: [&str; 7] = [
    "Sunday",
    "Monday",
    "Tuesday",
    "Wednesday",
    "Thursday",
    "Friday",
    "Saturday",
];
const MONTHS: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];

/// `text` with its codes written for the UTC time `secs` after 1970. A code that
/// it does not have stays as written.
pub(super) fn format(text: &str, secs: i64) -> String {
    let mut out = String::new();
    let mut rest = text.chars().peekable();
    while let Some(c) = rest.next() {
        match rest.peek().and_then(|code| piece(*code, secs)) {
            Some(written) if c == '%' => {
                out.push_str(&written);
                rest.next();
            }
            _ => out.push(c),
        }
    }
    out
}

fn piece(code: char, secs: i64) -> Option<String> {
    let day = secs.div_euclid(86400);
    let (year, month, date) = super::days_to_ymd(day);
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let before = [0, 31, 59, 90, 120, 151, 181, 212, 243, 273, 304, 334][month as usize - 1];
    let day_of_year = before + date + i64::from(leap && month > 2);
    // 1 January 1970 was a Thursday.
    let weekday = (day + 4).rem_euclid(7) as usize;
    let time = secs.rem_euclid(86400);
    let (hour, minute, second) = (time / 3600, time % 3600 / 60, time % 60);
    let month_name = MONTHS[month as usize - 1];
    Some(match code {
        'Y' => format!("{year:04}"),
        'y' => format!("{:02}", year % 100),
        'm' => format!("{month:02}"),
        'd' => format!("{date:02}"),
        'e' => format!("{date:2}"),
        'j' => format!("{day_of_year:03}"),
        'H' => format!("{hour:02}"),
        'I' => format!("{:02}", if hour % 12 == 0 { 12 } else { hour % 12 }),
        'M' => format!("{minute:02}"),
        'S' => format!("{second:02}"),
        'p' => if hour < 12 { "AM" } else { "PM" }.to_owned(),
        'a' => DAYS[weekday][..3].to_owned(),
        'A' => DAYS[weekday].to_owned(),
        'b' => month_name[..3].to_owned(),
        'B' => month_name.to_owned(),
        'u' => (if weekday == 0 { 7 } else { weekday }).to_string(),
        'w' => weekday.to_string(),
        'F' => format!("{year:04}-{month:02}-{date:02}"),
        'T' => format!("{hour:02}:{minute:02}:{second:02}"),
        'R' => format!("{hour:02}:{minute:02}"),
        'D' => format!("{month:02}/{date:02}/{:02}", year % 100),
        's' => secs.to_string(),
        'z' => "+0000".to_owned(),
        'Z' => "UTC".to_owned(),
        'n' => "\n".to_owned(),
        't' => "\t".to_owned(),
        '%' => "%".to_owned(),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::format;

    #[test]
    fn every_code_for_two_known_times() {
        // As `date -u -d @1782864309` and `date -u -d @951782400` write them.
        let all = "%Y %y %m %d %e %j %H %I %M %S %p %a %A %b %B %u %w %F %T %R %D %s %z %Z %%";
        assert_eq!(
            format(all, 1782864309),
            "2026 26 07 01  1 182 00 12 05 09 AM Wed Wednesday Jul July 3 3 \
             2026-07-01 00:05:09 00:05 07/01/26 1782864309 +0000 UTC %"
        );
        assert_eq!(
            format("%F %j %A %I %p", 951825600),
            "2000-02-29 060 Tuesday 12 PM"
        );
        assert_eq!(format("100% %Q %", 0), "100% %Q %");
    }
}
