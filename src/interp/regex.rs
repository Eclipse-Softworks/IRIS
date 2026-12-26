//! Regular expressions for `regex_match`, `regex_find_all`, `regex_replace`
//! and `regex_replace_all`. The `iris_re_*` functions of `iris_runtime.c` are
//! the same program in C: a change here belongs there too.
//!
//! A pattern becomes a list of steps, and a search follows every way through
//! the steps at the same time, one character of the text after another. The
//! work is at most steps times characters, whatever the pattern. The ways are
//! kept in order of preference, so the match is the one a backtracking engine
//! finds: the leftmost, and there the first alternative, the longest
//! repetition for `*` and the shortest for `*?`.
//!
//! Offsets between steps are relative, so repeating a part of a pattern is
//! copying its steps.

/// The most steps a pattern may have, the most repetitions `{n,m}` may ask
/// for, and the deepest nesting of groups.
const MOST_STEPS: usize = 50_000;
const MOST_TIMES: u32 = 1000;
const MOST_DEPTH: usize = 200;

const DIGIT: &[(u32, u32)] = &[(48, 57)];
const WORD: &[(u32, u32)] = &[(48, 57), (65, 90), (95, 95), (97, 122)];
const SPACE: &[(u32, u32)] = &[(9, 13), (32, 32)];

#[derive(Clone, Copy)]
enum Step {
    Char(u32),
    Any,
    /// One of `count` ranges from `first` on, or none of them.
    Set {
        first: usize,
        count: usize,
        not: bool,
    },
    /// Two ways on; the first is preferred.
    Fork(isize, isize),
    Jump(isize),
    Start,
    End,
    /// Whether this is an edge of a word (`\b`), or is not (`\B`).
    Edge(bool),
    Found,
}

pub(super) struct Regex {
    steps: Vec<Step>,
    ranges: Vec<(u32, u32)>,
}

impl Regex {
    /// The error says what is wrong with the pattern.
    pub(super) fn new(pattern: &str) -> Result<Self, String> {
        let mut parser = Parser {
            pattern: pattern.chars().map(u32::from).collect(),
            at: 0,
            depth: 0,
            regex: Regex {
                steps: Vec::new(),
                ranges: Vec::new(),
            },
        };
        let parsed = parser.alternatives().and_then(|()| {
            if parser.at < parser.pattern.len() {
                return Err("a `)` has no `(`".into());
            }
            parser.emit(Step::Found)
        });
        match parsed {
            Ok(()) => Ok(parser.regex),
            Err(why) => Err(format!(
                "the regular expression `{pattern}` is not valid: {why}"
            )),
        }
    }

    pub(super) fn is_match(&self, text: &str) -> bool {
        Search::new(self, text).next_from(0).is_some()
    }

    /// The matches, as byte ranges, at most `most` of them. An empty match
    /// is not one: the search goes on at the next character.
    pub(super) fn matches(&self, text: &str, most: usize) -> Vec<(usize, usize)> {
        let mut search = Search::new(self, text);
        let mut found = Vec::new();
        let mut at = 0;
        while found.len() < most {
            let Some((start, end)) = search.next_from(at) else {
                break;
            };
            if end > start {
                found.push((start, end));
                at = end;
            } else if let Some(c) = text[start..].chars().next() {
                at = start + c.len_utf8();
            } else {
                break;
            }
        }
        found
    }

    /// `text` with its first `most` matches replaced.
    pub(super) fn replace(&self, text: &str, replacement: &str, most: usize) -> String {
        let mut out = String::with_capacity(text.len());
        let mut kept = 0;
        for (start, end) in self.matches(text, most) {
            out.push_str(&text[kept..start]);
            out.push_str(replacement);
            kept = end;
        }
        out.push_str(&text[kept..]);
        out
    }

    fn accepts(&self, step: Step, c: u32) -> bool {
        match step {
            Step::Char(wanted) => c == wanted,
            Step::Any => true,
            Step::Set { first, count, not } => {
                let inside = self.ranges[first..first + count]
                    .iter()
                    .any(|&(low, high)| low <= c && c <= high);
                inside != not
            }
            _ => false,
        }
    }
}

struct Parser {
    pattern: Vec<u32>,
    at: usize,
    depth: usize,
    regex: Regex,
}

impl Parser {
    fn peek(&self) -> Option<char> {
        self.ahead(0)
    }

    fn ahead(&self, by: usize) -> Option<char> {
        self.pattern
            .get(self.at + by)
            .and_then(|&c| char::from_u32(c))
    }

    fn eat(&mut self, c: char) -> bool {
        let there = self.peek() == Some(c);
        self.at += usize::from(there);
        there
    }

    fn here(&self) -> usize {
        self.regex.steps.len()
    }

    fn emit(&mut self, step: Step) -> Result<(), String> {
        self.insert(self.here(), step)
    }

    fn insert(&mut self, at: usize, step: Step) -> Result<(), String> {
        if self.here() >= MOST_STEPS {
            return Err("it is too large".into());
        }
        self.regex.steps.insert(at, step);
        Ok(())
    }

    /// `a|b|c`, up to a `)` or the end.
    fn alternatives(&mut self) -> Result<(), String> {
        let mut jumps = Vec::new();
        loop {
            let start = self.here();
            while !matches!(self.peek(), None | Some('|' | ')')) {
                self.repeated()?;
            }
            if !self.eat('|') {
                break;
            }
            let length = (self.here() - start) as isize;
            self.insert(start, Step::Fork(1, length + 2))?;
            jumps.push(self.here());
            self.emit(Step::Jump(0))?;
        }
        for jump in jumps {
            self.regex.steps[jump] = Step::Jump((self.here() - jump) as isize);
        }
        Ok(())
    }

    /// One item and what repeats it.
    fn repeated(&mut self) -> Result<(), String> {
        const NOTHING: &str = "`*`, `+`, `?` or `{..}` has nothing to repeat";
        if self.times()?.is_some() {
            return Err(NOTHING.into());
        }
        let start = self.here();
        let repeatable = self.item()?;
        let Some((least, most)) = self.times()? else {
            return Ok(());
        };
        if !repeatable {
            return Err(NOTHING.into());
        }
        let lazy = self.eat('?');
        if self.times()?.is_some() {
            return Err(NOTHING.into());
        }

        let part = self.regex.steps.split_off(start);
        let length = part.len() as isize;
        let copies = most.unwrap_or(least.max(1)) as usize;
        if start + copies * (part.len() + 1) + 1 > MOST_STEPS {
            return Err("it is too large".into());
        }
        let fork = |on: isize, out: isize| {
            if lazy {
                Step::Fork(out, on)
            } else {
                Step::Fork(on, out)
            }
        };
        let steps = &mut self.regex.steps;
        for _ in 0..least {
            steps.extend_from_slice(&part);
        }
        match most {
            None if least > 0 => steps.push(fork(-length, 1)),
            None => {
                steps.push(fork(1, length + 2));
                steps.extend_from_slice(&part);
                steps.push(Step::Jump(-length - 1));
            }
            Some(most) => {
                for left in (1..=(most - least) as isize).rev() {
                    steps.push(fork(1, left * (length + 1)));
                    steps.extend_from_slice(&part);
                }
            }
        }
        Ok(())
    }

    /// `*`, `+`, `?`, `{n}`, `{n,}` or `{n,m}`: the least and the most times.
    /// A `{` that starts none of these is a character.
    fn times(&mut self) -> Result<Option<(u32, Option<u32>)>, String> {
        let simple = match self.peek() {
            Some('*') => (0, None),
            Some('+') => (1, None),
            Some('?') => (0, Some(1)),
            Some('{') => return self.counted(),
            _ => return Ok(None),
        };
        self.at += 1;
        Ok(Some(simple))
    }

    fn counted(&mut self) -> Result<Option<(u32, Option<u32>)>, String> {
        let before = self.at;
        self.at += 1;
        let least = self.number();
        let comma = self.eat(',');
        let most = if comma { self.number() } else { least };
        if !self.eat('}') || (least.is_none() && most.is_none()) {
            self.at = before;
            return Ok(None);
        }
        let Some(least) = least else {
            return Err("write `{0,m}` for `{,m}`".into());
        };
        if least > MOST_TIMES || most.is_some_and(|most| most > MOST_TIMES) {
            return Err(format!("`{{n,m}}` repeats at most {MOST_TIMES} times"));
        }
        if most.is_some_and(|most| most < least) {
            return Err("`{n,m}` needs n to be at most m".into());
        }
        Ok(Some((least, most)))
    }

    fn number(&mut self) -> Option<u32> {
        let mut value = None;
        while let Some(digit) = self.peek().and_then(|c| c.to_digit(10)) {
            value = Some((value.unwrap_or(0) * 10 + digit).min(MOST_TIMES + 1));
            self.at += 1;
        }
        value
    }

    /// One item; false for `^`, `$`, `\b` and `\B`, which nothing repeats.
    fn item(&mut self) -> Result<bool, String> {
        let c = self.pattern[self.at];
        self.at += 1;
        match char::from_u32(c) {
            Some('(') => {
                if self.eat('?') && !self.eat(':') {
                    return Err("of the `(?` forms only `(?:..)` is supported".into());
                }
                if self.depth == MOST_DEPTH {
                    return Err("its groups are nested too deeply".into());
                }
                self.depth += 1;
                self.alternatives()?;
                self.depth -= 1;
                if !self.eat(')') {
                    return Err("a `(` is not closed".into());
                }
            }
            Some('[') => self.class()?,
            Some('.') => self.emit(Step::Any)?,
            Some('^') => {
                self.emit(Step::Start)?;
                return Ok(false);
            }
            Some('$') => {
                self.emit(Step::End)?;
                return Ok(false);
            }
            Some('\\') => {
                if let Some(edge @ ('b' | 'B')) = self.peek() {
                    self.at += 1;
                    self.emit(Step::Edge(edge == 'b'))?;
                    return Ok(false);
                }
                let first = self.regex.ranges.len();
                match self.escape()? {
                    Some(c) => self.emit(Step::Char(c))?,
                    None => self.emit(Step::Set {
                        first,
                        count: self.regex.ranges.len() - first,
                        not: false,
                    })?,
                }
            }
            _ => self.emit(Step::Char(c))?,
        }
        Ok(true)
    }

    /// What follows a `\`: a character, or `None` for a class such as `\d`,
    /// whose ranges it adds.
    fn escape(&mut self) -> Result<Option<u32>, String> {
        let Some(&code) = self.pattern.get(self.at) else {
            return Err("it ends in a `\\`".into());
        };
        self.at += 1;
        let c = char::from_u32(code).unwrap_or('\0');
        let (ranges, not) = match c {
            'n' => return Ok(Some(10)),
            't' => return Ok(Some(9)),
            'r' => return Ok(Some(13)),
            'f' => return Ok(Some(12)),
            'v' => return Ok(Some(11)),
            'd' => (DIGIT, false),
            'D' => (DIGIT, true),
            'w' => (WORD, false),
            'W' => (WORD, true),
            's' => (SPACE, false),
            'S' => (SPACE, true),
            c if c.is_ascii_alphanumeric() => return Err(format!("`\\{c}` is not supported")),
            _ => return Ok(Some(code)),
        };
        if not {
            let mut next = 0;
            for &(low, high) in ranges {
                self.regex.ranges.push((next, low - 1));
                next = high + 1;
            }
            self.regex.ranges.push((next, u32::MAX));
        } else {
            self.regex.ranges.extend_from_slice(ranges);
        }
        Ok(None)
    }

    /// `[..]`, after its `[`.
    fn class(&mut self) -> Result<(), String> {
        const OPEN: &str = "a `[` is not closed";
        let not = self.eat('^');
        let first = self.regex.ranges.len();
        let mut empty = true;
        while empty || self.peek() != Some(']') {
            empty = false;
            let Some(low) = self.member(OPEN)? else {
                continue;
            };
            let range = self.peek() == Some('-') && !matches!(self.ahead(1), None | Some(']'));
            if !range {
                self.regex.ranges.push((low, low));
                continue;
            }
            self.at += 1;
            let Some(high) = self.member(OPEN)? else {
                return Err("a range in `[..]` needs a character on each side".into());
            };
            if high < low {
                return Err("a range in `[..]` runs backwards".into());
            }
            self.regex.ranges.push((low, high));
        }
        self.at += 1;
        self.emit(Step::Set {
            first,
            count: self.regex.ranges.len() - first,
            not,
        })
    }

    /// One character of a `[..]`, or `None` for a class such as `\d`.
    fn member(&mut self, open: &str) -> Result<Option<u32>, String> {
        let Some(&c) = self.pattern.get(self.at) else {
            return Err(open.into());
        };
        self.at += 1;
        if c == u32::from('\\') {
            return self.escape();
        }
        Ok(Some(c))
    }
}

/// A way through the steps: where it is, and where in the text it began.
#[derive(Clone, Copy)]
struct Way {
    step: usize,
    start: usize,
}

struct Search<'a> {
    regex: &'a Regex,
    text: &'a str,
    /// The ways at this character and at the next, best first.
    ways: Vec<Way>,
    next: Vec<Way>,
    /// Per step, the last round that reached it: a later way to the same step
    /// can only do what the earlier one does.
    reached: Vec<u64>,
    round: u64,
    pending: Vec<usize>,
}

impl<'a> Search<'a> {
    fn new(regex: &'a Regex, text: &'a str) -> Self {
        Search {
            regex,
            text,
            ways: Vec::new(),
            next: Vec::new(),
            reached: vec![0; regex.steps.len()],
            round: 1,
            pending: Vec::new(),
        }
    }

    fn next_from(&mut self, from: usize) -> Option<(usize, usize)> {
        let mut found = None;
        let mut at = from;
        self.ways.clear();
        self.round += 1;
        loop {
            if found.is_none() {
                let mut ways = std::mem::take(&mut self.ways);
                self.follow(&mut ways, 0, at, at);
                self.ways = ways;
            }
            if self.ways.is_empty() && found.is_some() {
                return found;
            }
            let c = self.text[at..].chars().next();
            let after = at + c.map_or(0, char::len_utf8);
            self.round += 1;
            let mut next = std::mem::take(&mut self.next);
            next.clear();
            for i in 0..self.ways.len() {
                let Way { step, start } = self.ways[i];
                let this = self.regex.steps[step];
                if matches!(this, Step::Found) {
                    found = Some((start, at));
                    break;
                }
                if c.is_some_and(|c| self.regex.accepts(this, c.into())) {
                    self.follow(&mut next, step + 1, start, after);
                }
            }
            self.next = std::mem::replace(&mut self.ways, next);
            if c.is_none() {
                return found;
            }
            at = after;
        }
    }

    /// Adds the ways from `step` to the steps that take a character.
    fn follow(&mut self, ways: &mut Vec<Way>, step: usize, start: usize, at: usize) {
        self.pending.push(step);
        while let Some(step) = self.pending.pop() {
            if std::mem::replace(&mut self.reached[step], self.round) == self.round {
                continue;
            }
            let to = |offset: isize| step.wrapping_add_signed(offset);
            match self.regex.steps[step] {
                Step::Jump(offset) => self.pending.push(to(offset)),
                Step::Fork(first, second) => {
                    self.pending.push(to(second));
                    self.pending.push(to(first));
                }
                Step::Start if at == 0 => self.pending.push(step + 1),
                Step::End if at == self.text.len() => self.pending.push(step + 1),
                Step::Edge(wanted) if self.edge(at) == wanted => self.pending.push(step + 1),
                Step::Start | Step::End | Step::Edge(_) => {}
                _ => ways.push(Way { step, start }),
            }
        }
    }

    fn edge(&self, at: usize) -> bool {
        let word = |i: usize| {
            let byte = self.text.as_bytes().get(i);
            byte.is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_')
        };
        (at > 0 && word(at - 1)) != word(at)
    }
}
