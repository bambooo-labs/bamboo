// SPDX-License-Identifier: Elastic-2.0
//! Rule-based time phrases for `memory.recall`.
//!
//! [`parse`] reads a recall query and, relative to a reference instant (the
//! call's `as_of`, or now), turns the phrases people use for time into a
//! [`TimeIntent`]:
//!
//! * a **window** `[from, to)` for "yesterday", "two weeks ago", "last
//!   Saturday", "the past weekend", "last month", "in the past three months",
//!   "in March", "March 15th", "in 2022", "on Valentine's day", "since
//!   January", "before March", ...;
//! * a **shifted date** for "two days before Christmas", "a week after
//!   March 3rd";
//! * an **event bound** for "before the migration" / "after I moved": the
//!   caller finds the event and uses its time as the edge of the window;
//! * **prefer latest** for "latest", "most recent(ly)", "current(ly)",
//!   "now", "these days", "the last time".
//!
//! In questions that ask for a duration ("how many days before ...", "how
//! long since ..."), a before / after / since / until bound names no window:
//! it measures a gap. Other dates in them ("how long was my trip in March?")
//! still give a window. A query with no time phrase
//! parses to `None`, and recall then runs exactly as without this module.
//! Calendar days are UTC. Pure and I/O-free.

use bamboo_core::model::Micros;
use chrono::{DateTime, Datelike, Days, Months, NaiveDate, NaiveDateTime, NaiveTime, Weekday};

/// One day in microseconds.
pub const DAY: Micros = 86_400_000_000;

/// Longest distance scale used by [`TimeWindow::proximity`].
const MAX_SCALE: Micros = 30 * DAY;

/// Words of an event clause ("before the team offsite ...") kept at most.
const MAX_EVENT_WORDS: usize = 8;

/// Half-open window `[from, to)` in microseconds since the epoch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TimeWindow {
    pub from: Micros,
    pub to: Micros,
}

impl TimeWindow {
    /// A window, or `None` when it would be empty.
    pub fn new(from: Micros, to: Micros) -> Option<Self> {
        (from < to).then_some(TimeWindow { from, to })
    }

    pub fn width(&self) -> Micros {
        self.to.saturating_sub(self.from)
    }

    /// Does a fact that was true over `[valid_from, valid_to)` overlap the
    /// window? Open facts (`valid_to = None`) count at `valid_from`, the
    /// moment they were recorded.
    pub fn overlaps(&self, valid_from: Micros, valid_to: Option<Micros>) -> bool {
        self.gap(valid_from, valid_to) == 0
    }

    /// Distance between the fact's time and the window (0 when they overlap).
    pub fn gap(&self, valid_from: Micros, valid_to: Option<Micros>) -> Micros {
        let end = match valid_to {
            Some(t) if t > valid_from => t,
            _ => valid_from.saturating_add(1),
        };
        if end <= self.from {
            self.from.saturating_sub(end).saturating_add(1)
        } else if valid_from >= self.to {
            valid_from.saturating_sub(self.to).saturating_add(1)
        } else {
            0
        }
    }

    /// 1 inside the window, decaying as `exp(-gap / scale)` outside it, with
    /// `scale` half the window's width, clamped to one day .. 30 days.
    pub fn proximity(&self, valid_from: Micros, valid_to: Option<Micros>) -> f64 {
        let gap = self.gap(valid_from, valid_to);
        if gap == 0 {
            return 1.0;
        }
        let scale = (self.width() / 2).clamp(DAY, MAX_SCALE) as f64;
        (-(gap as f64) / scale).exp()
    }
}

/// Which side of an event the question is about.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Side {
    Before,
    After,
}

/// "before / after / since / until <event>": the caller looks the event up
/// (by `words`) and uses its time as the window's edge.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EventBound {
    pub side: Side,
    pub words: String,
}

impl EventBound {
    /// The window on `side` of an event that happened at `at`, up to
    /// `reference`. "Before" includes the event's own day.
    pub fn window(&self, at: Micros, reference: Micros) -> Option<TimeWindow> {
        match self.side {
            Side::Before => TimeWindow::new(Micros::MIN, at.saturating_add(DAY)),
            Side::After => TimeWindow::new(at, reference.saturating_add(1)),
        }
    }
}

/// What a query says about time.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TimeIntent {
    /// The words that set the window or event bound (empty for prefer-latest only).
    pub phrase: String,
    pub window: Option<TimeWindow>,
    pub event: Option<EventBound>,
    /// "latest", "current", ...: rank newer facts higher.
    pub prefer_latest: bool,
}

/// Read the time phrases in `text`, relative to `reference`. `None` when
/// there are none.
pub fn parse(text: &str, reference: Micros) -> Option<TimeIntent> {
    let now = DateTime::from_timestamp_micros(reference)?.naive_utc();
    let w = words(text);
    let p = Parser {
        w: &w,
        now,
        reference,
    };
    let mut found: Option<(Option<TimeWindow>, Option<EventBound>, String)> = None;
    let mut i = 0;
    while i < w.len() {
        if let Some((win, n)) = p.date_at(i) {
            found = Some((Some(win), None, w[i..i + n].join(" ")));
            break;
        }
        match p.bound_at(i) {
            Some((Bound::Window(win), n)) => {
                found = Some((Some(win), None, w[i..i + n].join(" ")));
                break;
            }
            Some((Bound::Event(e), n)) => {
                found = Some((None, Some(e), w[i..i + n].join(" ")));
                break;
            }
            // "before today", "until now": no window, and not "today" either.
            Some((Bound::Nothing, n)) => i += n,
            None => i += 1,
        }
    }
    let prefer_latest = p.prefer_latest();
    let (window, event, phrase) = found.unwrap_or((None, None, String::new()));
    if window.is_none() && event.is_none() && !prefer_latest {
        return None;
    }
    Some(TimeIntent {
        phrase,
        window,
        event,
        prefer_latest,
    })
}

/// Sentence or clause break inside [`words`].
const BREAK: &str = ".";

/// Lowercase words; `.` marks punctuation that ends a clause. `'s` is
/// dropped ("valentine's" → "valentine") and quotes, single or double,
/// straight or curly, are ignored.
fn words(text: &str) -> Vec<String> {
    fn flush(cur: &mut String, out: &mut Vec<String>) {
        let mut s = cur.trim_end_matches('\'').to_string();
        if let Some(stem) = s.strip_suffix("'s") {
            s = stem.to_string();
        }
        s.retain(|c| c != '\'');
        if !s.is_empty() {
            out.push(s);
        }
        cur.clear();
    }
    let mut out = Vec::new();
    let mut cur = String::new();
    for c in text.chars() {
        if c.is_alphanumeric() {
            cur.extend(c.to_lowercase());
        } else if (c == '\'' || c == '\u{2019}') && !cur.is_empty() {
            cur.push('\'');
        } else {
            flush(&mut cur, &mut out);
            if matches!(c, '.' | '?' | '!' | ',' | ';' | ':' | '(' | ')') {
                out.push(BREAK.to_string());
            }
        }
    }
    flush(&mut cur, &mut out);
    out
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Unit {
    Day,
    Week,
    Month,
    Year,
}

enum Bound {
    Window(TimeWindow),
    Event(EventBound),
    Nothing,
}

const MONTHS: [&str; 12] = [
    "january",
    "february",
    "march",
    "april",
    "may",
    "june",
    "july",
    "august",
    "september",
    "october",
    "november",
    "december",
];

/// Words after which a month name is a date ("in May", "since March").
const MONTH_CUES: [&str; 15] = [
    "in", "during", "of", "since", "before", "after", "until", "till", "early", "late", "mid",
    "on", "by", "last", "this",
];

/// The only words after which "may" is the month rather than the verb
/// ("in May", but not "this may help").
const MAY_CUES: [&str; 8] = [
    "in", "during", "since", "until", "till", "early", "late", "mid",
];

/// Everyday occasions that recur, so "before bed" or "after work" is a habit,
/// not one event to place a window at.
const HABITUAL: [&str; 24] = [
    "bed",
    "work",
    "school",
    "class",
    "dinner",
    "lunch",
    "breakfast",
    "brunch",
    "supper",
    "meals",
    "eating",
    "sleep",
    "sleeping",
    "waking",
    "dark",
    "noon",
    "midnight",
    "sunrise",
    "sunset",
    "practice",
    "training",
    "church",
    "shower",
    "workouts",
];

/// Present-tense verbs after "I" / "we" that describe a habit ("before I
/// leave"), not an event.
const HABITUAL_VERBS: [&str; 12] = [
    "leave", "go", "sleep", "eat", "wake", "work", "get", "come", "start", "finish", "usually",
    "always",
];

/// Words that may follow a bare year ("after 2020 I ...", "in 2021 and");
/// any other word after a number makes it a count ("after 2000 steps").
const YEAR_FOLLOWERS: [&str; 20] = [
    BREAK, "i", "we", "my", "our", "the", "and", "or", "to", "when", "what", "which", "where",
    "did", "do", "was", "were", "have", "had", "how",
];

/// Words before a holiday name that make it a date ("on Christmas", "for
/// Halloween"), not a thing ("christmas tree").
const HOLIDAY_CUES: [&str; 15] = [
    "on", "at", "for", "since", "before", "after", "until", "till", "by", "over", "during",
    "around", "last", "this", "of",
];

/// Words that mean "this is about how long, not when".
const DURATION_CUES: [&str; 2] = ["long", "many"];

/// Words that end an event clause.
const CLAUSE_END: [&str; 18] = [
    BREAK, "did", "do", "does", "was", "were", "is", "are", "had", "have", "has", "and", "or",
    "but", "when", "which", "what", "how",
];

fn number(w: &[String], i: usize) -> Option<(u32, usize)> {
    let at = |k: usize| w.get(i + k).map(String::as_str);
    let n = match at(0)? {
        "a" | "an" => match (at(1), at(2)) {
            (Some("couple"), Some("of")) => return Some((2, 3)),
            (Some("couple"), _) => return Some((2, 2)),
            (Some("few"), _) => return Some((3, 2)),
            _ => 1,
        },
        "couple" => return Some((2, if at(1) == Some("of") { 2 } else { 1 })),
        "few" | "several" => 3,
        "one" => 1,
        "two" => 2,
        "three" => 3,
        "four" => 4,
        "five" => 5,
        "six" => 6,
        "seven" => 7,
        "eight" => 8,
        "nine" => 9,
        "ten" => 10,
        "eleven" => 11,
        "twelve" => 12,
        "fifteen" => 15,
        "twenty" => 20,
        "thirty" => 30,
        s => s.parse::<u32>().ok().filter(|n| (1..=1000).contains(n))?,
    };
    Some((n, 1))
}

/// A unit word, with how many of the base unit it stands for.
fn unit(s: &str) -> Option<(Unit, u32)> {
    Some(match s {
        "day" | "days" => (Unit::Day, 1),
        "week" | "weeks" => (Unit::Week, 1),
        "fortnight" | "fortnights" => (Unit::Week, 2),
        "month" | "months" => (Unit::Month, 1),
        "year" | "years" => (Unit::Year, 1),
        _ => return None,
    })
}

fn weekday(s: &str) -> Option<Weekday> {
    Some(match s {
        "monday" => Weekday::Mon,
        "tuesday" => Weekday::Tue,
        "wednesday" => Weekday::Wed,
        "thursday" => Weekday::Thu,
        "friday" => Weekday::Fri,
        "saturday" => Weekday::Sat,
        "sunday" => Weekday::Sun,
        _ => return None,
    })
}

fn month(s: &str) -> Option<u32> {
    MONTHS.iter().position(|m| *m == s).map(|p| p as u32 + 1)
}

/// "15", "15th", "1st", "22nd", "3rd" → day of month.
fn day_of_month(s: &str) -> Option<u32> {
    let digits = s.trim_end_matches(|c: char| c.is_ascii_alphabetic());
    let suffix = &s[digits.len()..];
    if !matches!(suffix, "" | "st" | "nd" | "rd" | "th") {
        return None;
    }
    digits.parse::<u32>().ok().filter(|d| (1..=31).contains(d))
}

/// "1st", "22nd", "15th": a day of month written as an ordinal.
fn is_ordinal(s: &str) -> bool {
    day_of_month(s).is_some() && s.ends_with(|c: char| c.is_ascii_alphabetic())
}

fn year(s: &str) -> Option<i32> {
    if s.len() != 4 {
        return None;
    }
    s.parse::<i32>().ok().filter(|y| (1900..=2100).contains(y))
}

fn micros(d: NaiveDate) -> Micros {
    d.and_time(NaiveTime::MIN).and_utc().timestamp_micros()
}

fn day_window(d: NaiveDate) -> Option<TimeWindow> {
    TimeWindow::new(micros(d), micros(d.checked_add_days(Days::new(1))?))
}

fn date_range(from: NaiveDate, to_exclusive: NaiveDate) -> Option<TimeWindow> {
    TimeWindow::new(micros(from), micros(to_exclusive))
}

fn month_window(y: i32, m: u32) -> Option<TimeWindow> {
    let start = NaiveDate::from_ymd_opt(y, m, 1)?;
    date_range(start, start.checked_add_months(Months::new(1))?)
}

/// The most recent `wd` on or before `d` (strictly before when `strict`).
fn previous_weekday(d: NaiveDate, wd: Weekday, strict: bool) -> Option<NaiveDate> {
    let mut back = (d.weekday().num_days_from_monday() + 7 - wd.num_days_from_monday()) % 7;
    if back == 0 && strict {
        back = 7;
    }
    d.checked_sub_days(Days::new(u64::from(back)))
}

fn shift_back(t: NaiveDateTime, n: u32, u: Unit) -> Option<NaiveDateTime> {
    match u {
        Unit::Day => t.checked_sub_days(Days::new(u64::from(n))),
        Unit::Week => t.checked_sub_days(Days::new(7 * u64::from(n))),
        Unit::Month => t.checked_sub_months(Months::new(n)),
        Unit::Year => t.checked_sub_months(Months::new(n.checked_mul(12)?)),
    }
}

fn shift_forward(t: NaiveDateTime, n: u32, u: Unit) -> Option<NaiveDateTime> {
    match u {
        Unit::Day => t.checked_add_days(Days::new(u64::from(n))),
        Unit::Week => t.checked_add_days(Days::new(7 * u64::from(n))),
        Unit::Month => t.checked_add_months(Months::new(n)),
        Unit::Year => t.checked_add_months(Months::new(n.checked_mul(12)?)),
    }
}

struct Parser<'a> {
    w: &'a [String],
    now: NaiveDateTime,
    reference: Micros,
}

impl Parser<'_> {
    fn at(&self, i: usize) -> Option<&str> {
        self.w.get(i).map(String::as_str)
    }

    fn before(&self, i: usize) -> Option<&str> {
        i.checked_sub(1).and_then(|j| self.at(j))
    }

    fn today(&self) -> NaiveDate {
        self.now.date()
    }

    /// `[from, reference]`.
    fn until_now(&self, from: Micros) -> Option<TimeWindow> {
        TimeWindow::new(from, self.reference.saturating_add(1))
    }

    /// A date phrase starting at `i`: its window and how many words it took.
    fn date_at(&self, i: usize) -> Option<(TimeWindow, usize)> {
        self.ago(i)
            .or_else(|| self.relative(i))
            .or_else(|| self.named_day(i))
            .or_else(|| self.this_period(i))
            .or_else(|| self.calendar(i))
            .or_else(|| self.holiday(i))
    }

    /// "two weeks ago", "a couple of days ago", "10 days ago": centred on the
    /// shifted time, ± a quarter of the distance (at least a day).
    fn ago(&self, i: usize) -> Option<(TimeWindow, usize)> {
        let (n, len) = number(self.w, i)?;
        let (u, mult) = unit(self.at(i + len)?)?;
        if self.at(i + len + 1)? != "ago" {
            return None;
        }
        let centre = shift_back(self.now, n.checked_mul(mult)?, u)?
            .and_utc()
            .timestamp_micros();
        let slack = (self.reference.saturating_sub(centre) / 4).max(DAY);
        let to = centre
            .saturating_add(slack)
            .min(self.reference.saturating_add(1));
        Some((TimeWindow::new(centre.saturating_sub(slack), to)?, len + 2))
    }

    /// "last Saturday", "the past weekend", "last week", "in the past three
    /// months", "last night", "this past Tuesday".
    fn relative(&self, i: usize) -> Option<(TimeWindow, usize)> {
        let word = self.at(i)?;
        if word != "last" && word != "past" {
            return None;
        }
        // "the last two weeks" / "the past month" are rolling; plain "last
        // week" is the previous calendar week.
        let rolling = word == "past" || self.before(i) == Some("the");
        let today = self.today();
        let next = self.at(i + 1)?;
        if let Some(wd) = weekday(next) {
            return Some((day_window(previous_weekday(today, wd, true)?)?, 2));
        }
        if next == "weekend" {
            let sat = previous_weekday(today, Weekday::Sat, true)?;
            return Some((date_range(sat, sat.checked_add_days(Days::new(2))?)?, 2));
        }
        if next == "night" && word == "last" {
            return Some((day_window(today.checked_sub_days(Days::new(1))?)?, 2));
        }
        let (n, len) = match number(self.w, i + 1) {
            Some((n, len)) if !matches!(next, "a" | "an" | "one") => (n, len),
            _ => (1, 0),
        };
        let (u, mult) = unit(self.at(i + 1 + len)?)?;
        // "the last day of my trip", "the last week of March": a part of
        // something else, not a period ending now.
        if self.at(i + 2 + len) == Some("of") {
            return None;
        }
        let n = n.checked_mul(mult)?;
        let took = 2 + len;
        if rolling || n > 1 {
            let from = shift_back(self.now, n, u)?.and_utc().timestamp_micros();
            return Some((self.until_now(from)?, took));
        }
        let win = match u {
            Unit::Day => return None,
            Unit::Week => {
                let monday = previous_weekday(today, Weekday::Mon, false)?;
                let start = monday.checked_sub_days(Days::new(7))?;
                date_range(start, monday)?
            }
            Unit::Month => {
                let first = NaiveDate::from_ymd_opt(today.year(), today.month(), 1)?;
                date_range(first.checked_sub_months(Months::new(1))?, first)?
            }
            Unit::Year => date_range(
                NaiveDate::from_ymd_opt(today.year() - 1, 1, 1)?,
                NaiveDate::from_ymd_opt(today.year(), 1, 1)?,
            )?,
        };
        Some((win, took))
    }

    /// "yesterday", "the day before yesterday", "today", "tonight", "on Monday".
    fn named_day(&self, i: usize) -> Option<(TimeWindow, usize)> {
        let today = self.today();
        let day = |back: u64| today.checked_sub_days(Days::new(back));
        match self.at(i)? {
            "yesterday" => Some((day_window(day(1)?)?, 1)),
            "today" => Some((self.until_now(micros(today))?, 1)),
            "day" if self.at(i + 1) == Some("before") && self.at(i + 2) == Some("yesterday") => {
                Some((day_window(day(2)?)?, 3))
            }
            "on" => {
                let wd = weekday(self.at(i + 1)?)?;
                // "on Saturday mornings" is a habit, not a day.
                if matches!(
                    self.at(i + 2),
                    Some("mornings" | "afternoons" | "evenings" | "nights")
                ) {
                    return None;
                }
                Some((day_window(previous_weekday(today, wd, false)?)?, 2))
            }
            _ => None,
        }
    }

    /// "this week", "earlier this month", "this year", "this morning",
    /// "the start of the year".
    fn this_period(&self, i: usize) -> Option<(TimeWindow, usize)> {
        let (period, took) = match (self.at(i)?, self.at(i + 1), self.at(i + 2)) {
            ("this", Some(p), _) => (p, 2),
            ("start" | "beginning", Some("of"), Some("the" | "this")) => (self.at(i + 3)?, 4),
            _ => return None,
        };
        let today = self.today();
        let start = match period {
            "morning" | "afternoon" | "evening" => today,
            "week" => previous_weekday(today, Weekday::Mon, false)?,
            "month" => NaiveDate::from_ymd_opt(today.year(), today.month(), 1)?,
            "year" => NaiveDate::from_ymd_opt(today.year(), 1, 1)?,
            _ => return None,
        };
        Some((self.until_now(micros(start))?, took))
    }

    /// The most recent year in which `month`/`day` is not after today
    /// (`strict`: before this month).
    fn recent_year(&self, m: u32, day: Option<u32>, strict: bool) -> i32 {
        let today = self.today();
        let y = today.year();
        let later = match day {
            Some(d) => (m, d) > (today.month(), today.day()),
            None if strict => m >= today.month(),
            None => m > today.month(),
        };
        if later {
            y - 1
        } else {
            y
        }
    }

    /// "in March", "March 15th", "the 15th of March", "March 2023", "in
    /// March and April", "last March", "in 2022".
    fn calendar(&self, i: usize) -> Option<(TimeWindow, usize)> {
        let word = self.at(i)?;
        if let Some(y) = year(word) {
            if !matches!(
                self.before(i),
                Some("in" | "during" | "of" | "since" | "before" | "after" | "until" | "by")
            ) {
                return None;
            }
            // "after 2000 steps" is a count.
            if self.at(i + 1).is_some_and(|n| !YEAR_FOLLOWERS.contains(&n)) {
                return None;
            }
            return Some((
                date_range(
                    NaiveDate::from_ymd_opt(y, 1, 1)?,
                    NaiveDate::from_ymd_opt(y + 1, 1, 1)?,
                )?,
                1,
            ));
        }
        // "the 15th of March" / "15 March": day first.
        if let Some(d) = day_of_month(word) {
            let (k, m) = match (self.at(i + 1), self.at(i + 2)) {
                (Some("of"), Some(m)) => (3, month(m)?),
                (Some(m), _) => (2, month(m)?),
                _ => return None,
            };
            // "Option 1 may work": "may" is the verb unless the day is an
            // ordinal ("1st May") or the date is cued ("on 1 May").
            if m == 5
                && k == 2
                && !is_ordinal(word)
                && !matches!(self.before(i), Some(p) if MONTH_CUES.contains(&p))
            {
                return None;
            }
            let y = self
                .at(i + k)
                .and_then(year)
                .unwrap_or_else(|| self.recent_year(m, Some(d), false));
            return Some((day_window(NaiveDate::from_ymd_opt(y, m, d)?)?, k));
        }
        let m = month(word)?;
        let next = self.at(i + 1);
        let day = next.and_then(day_of_month);
        let explicit_year = next
            .and_then(year)
            .or_else(|| day.and_then(|_| self.at(i + 2)).and_then(year));
        let cues: &[&str] = if m == 5 { &MAY_CUES } else { &MONTH_CUES };
        let cued = matches!(self.before(i), Some(p) if cues.contains(&p));
        // "May 2nd" / "May 2023" are dates; "it may 2x" is not, so a plain
        // number after "may" needs a cue.
        let dated = explicit_year.is_some()
            || day.is_some() && (m != 5 || next.is_some_and(is_ordinal) || cued);
        if !cued && !dated {
            return None;
        }
        let strict = self.before(i) == Some("last");
        if let (Some(d), true) = (day, dated || cued) {
            let y = explicit_year.unwrap_or_else(|| self.recent_year(m, Some(d), false));
            let took = if explicit_year.is_some() { 3 } else { 2 };
            return Some((day_window(NaiveDate::from_ymd_opt(y, m, d)?)?, took));
        }
        let y = explicit_year.unwrap_or_else(|| self.recent_year(m, None, strict));
        let first = month_window(y, m)?;
        // "March and April", "March to May".
        if matches!(next, Some("and" | "or" | "to" | "through" | "until")) {
            if let Some(m2) = self.at(i + 2).and_then(month) {
                let y2 = if m2 >= m { y } else { y + 1 };
                let second = month_window(y2, m2)?;
                return Some((TimeWindow::new(first.from, second.to)?, 3));
            }
        }
        Some((first, if explicit_year.is_some() { 2 } else { 1 }))
    }

    /// "Valentine's day", "Christmas (eve)", "Halloween", "New Year's
    /// eve/day", "Thanksgiving", "the fourth of July": most recent one on or
    /// before today.
    fn holiday(&self, i: usize) -> Option<(TimeWindow, usize)> {
        // "christmas tree", "halloween costume": a thing, unless the name is
        // cued as a date ("on Christmas", "for Halloween"), says "day" /
        // "eve", or is "the fourth of July".
        let cued = matches!(self.before(i), Some(p) if HOLIDAY_CUES.contains(&p))
            || matches!(self.at(i + 1), Some("day" | "eve"))
            || matches!(self.at(i + 2), Some("day" | "eve"))
            || (self.at(i), self.at(i + 2)) == (Some("fourth"), Some("july"));
        if !cued {
            return None;
        }
        let (m, d, took) = match (self.at(i)?, self.at(i + 1), self.at(i + 2)) {
            ("valentine" | "valentines", Some("day"), _) => (2, 14, 2),
            ("valentine" | "valentines", _, _) => (2, 14, 1),
            ("christmas", Some("eve"), _) => (12, 24, 2),
            ("christmas", _, _) => (12, 25, 1),
            ("halloween", _, _) => (10, 31, 1),
            ("new", Some("year" | "years"), Some("eve")) => (12, 31, 3),
            ("new", Some("year" | "years"), Some("day")) => (1, 1, 3),
            ("fourth", Some("of"), Some("july")) => (7, 4, 3),
            ("thanksgiving", _, _) => {
                let mut y = self.today().year();
                loop {
                    let first = NaiveDate::from_ymd_opt(y, 11, 1)?;
                    let thu = (Weekday::Thu.num_days_from_monday() + 7
                        - first.weekday().num_days_from_monday())
                        % 7;
                    let day = first.checked_add_days(Days::new(u64::from(thu) + 21))?;
                    if day <= self.today() || y < self.today().year() {
                        return Some((day_window(day)?, 1));
                    }
                    y -= 1;
                }
            }
            _ => return None,
        };
        let y = self.recent_year(m, Some(d), false);
        Some((day_window(NaiveDate::from_ymd_opt(y, m, d)?)?, took))
    }

    /// "before March", "since January", "after 2022", "before the migration",
    /// "since I moved". Skipped in duration questions ("how many days before
    /// ...", "how long since ...").
    fn bound_at(&self, i: usize) -> Option<(Bound, usize)> {
        let (kind, skip) = match (self.at(i)?, self.at(i + 1)) {
            ("before", _) => ("before", 1),
            ("prior", Some("to")) => ("before", 2),
            ("after", _) => ("after", 1),
            ("since", _) => ("since", 1),
            ("until" | "till", _) => ("until", 1),
            _ => return None,
        };
        let j = i + skip;
        // "since Monday", "before Friday": the most recent such day.
        let weekday_at = |k: usize| {
            let wd = weekday(self.at(k)?)?;
            Some((day_window(previous_weekday(self.today(), wd, false)?)?, 1))
        };
        let dated = self.date_at(j).or_else(|| weekday_at(j)).or_else(|| {
            (self.at(j) == Some("the"))
                .then(|| self.date_at(j + 1).or_else(|| weekday_at(j + 1)))
                .flatten()
                .map(|(d, n)| (d, n + 1))
        });
        // "how many days before Christmas": a duration, not a window; skip
        // the date too, so it is not read as a window of its own.
        if self.is_duration_question() {
            let n = dated.map_or(0, |(_, n)| n);
            return Some((Bound::Nothing, skip + n));
        }
        if let Some((count, u)) = self.offset_before(i) {
            // "two days before Christmas": the date moved by the offset.
            // No date after it ("two days before the migration"): nothing.
            let (d, n) = dated?;
            let w = self.offset(d, count, u, kind);
            return Some((w.map_or(Bound::Nothing, Bound::Window), skip + n));
        }
        if matches!(self.at(j), Some("today" | "now" | "then")) {
            return Some((Bound::Nothing, skip + 1));
        }
        if let Some((d, n)) = dated {
            let w = match kind {
                "before" => TimeWindow::new(Micros::MIN, d.from),
                "until" => TimeWindow::new(Micros::MIN, d.to),
                "after" => self.until_now(d.to),
                _ => self.until_now(d.from),
            };
            // An empty window ("after April" in April) names no time; the
            // date is not read on its own either.
            return Some((w.map_or(Bound::Nothing, Bound::Window), skip + n));
        }
        let mut k = j;
        while matches!(
            self.at(k),
            Some(
                "the"
                    | "a"
                    | "an"
                    | "i"
                    | "we"
                    | "my"
                    | "our"
                    | "its"
                    | "his"
                    | "her"
                    | "their"
                    | "your"
                    | "this"
                    | "that"
            )
        ) {
            k += 1;
        }
        let start = k;
        // "before bed", "after work", "before I leave": habits, not events.
        // Without a determiner or possessive, an event starts with a verb form ("after
        // moving", "since graduating", "after we started").
        let head = self.at(start)?;
        let pronoun = matches!(self.at(start.checked_sub(1)?), Some("i" | "we"));
        let bare = start == j;
        if HABITUAL.contains(&head)
            || pronoun && HABITUAL_VERBS.contains(&head)
            || bare && !(head.ends_with("ed") || head.ends_with("ing"))
        {
            return None;
        }
        while k < self.w.len()
            && k - start < MAX_EVENT_WORDS
            && !CLAUSE_END.contains(&self.w[k].as_str())
        {
            k += 1;
        }
        // An event needs at least one real word ("after 27" is not one).
        let wordy = self.w[start..k]
            .iter()
            .any(|t| t.chars().filter(|c| c.is_alphabetic()).count() >= 3);
        if !wordy {
            return None;
        }
        let side = if matches!(kind, "before" | "until") {
            Side::Before
        } else {
            Side::After
        };
        Some((
            Bound::Event(EventBound {
                side,
                words: self.w[start..k].join(" "),
            }),
            k - i,
        ))
    }

    /// The "two days" / "a week" right before word `i`: how many of which
    /// unit. A unit with no number before it counts as one.
    fn offset_before(&self, i: usize) -> Option<(u32, Unit)> {
        let (u, mult) = unit(self.before(i)?)?;
        let unit_at = i - 1;
        let count = (1..=3)
            .filter_map(|len| unit_at.checked_sub(len))
            .find_map(|start| match number(self.w, start) {
                Some((n, len)) if start + len == unit_at => Some(n),
                _ => None,
            })
            .unwrap_or(1);
        Some((count.checked_mul(mult)?, u))
    }

    /// The window `d` moved `count` units earlier ("before") or later
    /// ("after"), keeping its width; never past the reference time.
    fn offset(&self, d: TimeWindow, count: u32, u: Unit, kind: &str) -> Option<TimeWindow> {
        let from = DateTime::from_timestamp_micros(d.from)?.naive_utc();
        let shifted = match kind {
            "before" | "until" => shift_back(from, count, u)?,
            _ => shift_forward(from, count, u)?,
        }
        .and_utc()
        .timestamp_micros();
        let to = shifted
            .saturating_add(d.width())
            .min(self.reference.saturating_add(1));
        TimeWindow::new(shifted, to)
    }

    /// "how long ...", "how many days/weeks/months/years ...".
    fn is_duration_question(&self) -> bool {
        self.w.windows(3).any(|t| {
            t[0] == "how"
                && DURATION_CUES.contains(&t[1].as_str())
                && (t[1] == "long" || unit(&t[2]).is_some())
        })
    }

    /// "latest", "most recent(ly)", "newest", "current(ly)", "now",
    /// "nowadays", "these days", "the last time", "recently".
    fn prefer_latest(&self) -> bool {
        (0..self.w.len()).any(|i| {
            let prev = self.before(i);
            match self.w[i].as_str() {
                // Not "from earliest to latest" or "her latest novel".
                "latest" => !matches!(prev, Some("to" | "her" | "his" | "their" | "its" | "your")),
                "newest" | "current" | "currently" | "nowadays" | "recent" | "recently" => true,
                // "until now", "before now", "since now" are bounds that name
                // nothing, not a wish for the latest.
                "now" => !matches!(
                    prev,
                    Some("until" | "till" | "to" | "before" | "after" | "since" | "prior")
                ),
                "days" => prev == Some("these"),
                "time" => i >= 2 && prev == Some("last") && self.at(i - 2) == Some("the"),
                _ => false,
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 2023-04-18T12:00:00Z, a Tuesday.
    fn reference() -> Micros {
        micros(NaiveDate::from_ymd_opt(2023, 4, 18).unwrap()) + DAY / 2
    }

    fn d(y: i32, m: u32, day: u32) -> Micros {
        micros(NaiveDate::from_ymd_opt(y, m, day).unwrap())
    }

    fn window(q: &str) -> TimeWindow {
        parse(q, reference())
            .and_then(|t| t.window)
            .unwrap_or_else(|| panic!("no window for {q:?}"))
    }

    #[test]
    fn no_time_phrase_parses_to_none() {
        for q in [
            "What degree did I graduate with?",
            "Where did I park the blue car",
            "How many days ago did I attend a networking event?",
            "How many weeks ago did I start using the cashback app 'Ibotta'?",
            "How many days passed between the day I fixed my bike and the day I sold it?",
            "How long had I been taking guitar lessons when I bought the new guitar amp?",
            "What time do I wake up on Tuesdays and Thursdays?",
            "Which event happened first, the gala or the bake sale?",
            "I may visit Paris",
            "Can you recommend a movie to watch tonight?",
            "What time do I wake up on Saturday mornings?",
            "what was the move you made after 27. Kg2 Bd5+?",
            "Did Jan march in the parade?",
            "Do you think this may help my sleep?",
            "this may be the one",
            "What did I buy on the last day of my trip?",
            "How many days before Christmas did I buy the tree?",
            "How many weeks after Valentine's day did we meet?",
            "",
        ] {
            assert_eq!(parse(q, reference()), None, "{q}");
        }
    }

    #[test]
    fn ago_is_centred_with_slack() {
        let w = window("What gardening-related activity did I do two weeks ago?");
        let centre = reference() - 14 * DAY;
        assert!(w.from < centre && centre < w.to);
        assert_eq!(w.to - centre, (14 * DAY) / 4);
        let w = window("I mentioned cooking something a couple of days ago.");
        assert_eq!((w.from, w.to), (reference() - 3 * DAY, reference() - DAY));
        let w = window("What kitchen appliance did I buy 10 days ago?");
        assert!(w.from < reference() - 10 * DAY && reference() - 10 * DAY < w.to);
        let w = window("What charity event did I participate in a month ago?");
        assert!(w.overlaps(d(2023, 3, 18), None));
        assert!(!w.overlaps(d(2023, 4, 10), None));
    }

    #[test]
    fn weekdays_and_weekends() {
        // Tuesday 2023-04-18: last Saturday is the 15th, last Tuesday the 11th.
        let w = window("music event last Saturday");
        assert_eq!((w.from, w.to), (d(2023, 4, 15), d(2023, 4, 16)));
        assert_eq!(window("lunch last Tuesday").from, d(2023, 4, 11));
        assert_eq!(window("this past Friday").from, d(2023, 4, 14));
        assert_eq!(window("what I did on Tuesday").from, d(2023, 4, 18));
        let w = window("Which bike did I fix the past weekend?");
        assert_eq!((w.from, w.to), (d(2023, 4, 15), d(2023, 4, 17)));
        assert_eq!(window("last weekend").from, d(2023, 4, 15));
    }

    #[test]
    fn named_days_and_periods() {
        assert_eq!(window("yesterday").from, d(2023, 4, 17));
        assert_eq!(window("last night").from, d(2023, 4, 17));
        assert_eq!(window("the day before yesterday").from, d(2023, 4, 16));
        assert_eq!(window("today").from, d(2023, 4, 18));
        assert_eq!(window("earlier this week").from, d(2023, 4, 17));
        assert_eq!(window("this month").from, d(2023, 4, 1));
        assert_eq!(window("this year").from, d(2023, 1, 1));
        let w = window("Which shoes did I clean last month?");
        assert_eq!((w.from, w.to), (d(2023, 3, 1), d(2023, 4, 1)));
        let w = window("last week");
        assert_eq!((w.from, w.to), (d(2023, 4, 10), d(2023, 4, 17)));
        let w = window("last year");
        assert_eq!((w.from, w.to), (d(2022, 1, 1), d(2023, 1, 1)));
        let w = window("concerts in the past two months");
        assert_eq!(
            (w.from, w.to),
            (reference() - (31 + 28) * DAY, reference() + 1)
        );
        let w = window("sports events during the past month");
        assert_eq!(w.from, reference() - 31 * DAY);
        let w = window("the last two weeks");
        assert_eq!(w.from, reference() - 14 * DAY);
        assert_eq!(window("in the last fortnight").from, reference() - 14 * DAY);
    }

    #[test]
    fn months_days_years_and_holidays() {
        let w = window("What sports events did I watch in January?");
        assert_eq!((w.from, w.to), (d(2023, 1, 1), d(2023, 2, 1)));
        // A month after the reference month is last year's.
        assert_eq!(window("in June").from, d(2022, 6, 1));
        assert_eq!(window("in April").from, d(2023, 4, 1));
        assert_eq!(window("last April").from, d(2022, 4, 1));
        let w = window("Which airline did I fly with the most in March and April?");
        assert_eq!((w.from, w.to), (d(2023, 3, 1), d(2023, 5, 1)));
        assert_eq!(window("the March 15th issue").from, d(2023, 3, 15));
        assert_eq!(window("on the 3rd of March").from, d(2023, 3, 3));
        assert_eq!(window("May 2021").from, d(2021, 5, 1));
        assert_eq!(window("December 24 2022").from, d(2022, 12, 24));
        let w = window("trips in 2022");
        assert_eq!((w.from, w.to), (d(2022, 1, 1), d(2023, 1, 1)));
        assert_eq!(window("on Valentine's day").from, d(2023, 2, 14));
        assert_eq!(window("at Christmas").from, d(2022, 12, 25));
        assert_eq!(window("on Christmas eve").from, d(2022, 12, 24));
        assert_eq!(window("on halloween").from, d(2022, 10, 31));
        assert_eq!(window("new year's eve").from, d(2022, 12, 31));
        assert_eq!(window("New Year's day").from, d(2023, 1, 1));
        assert_eq!(window("the fourth of July").from, d(2022, 7, 4));
        assert_eq!(window("for thanksgiving").from, d(2022, 11, 24));
    }

    /// Phrases the review found misread: weekdays after a bound, "may" and
    /// numbers that are not dates, habits and things that are not events,
    /// "before now", and double-quoted event names.
    #[test]
    fn everyday_phrases_are_not_misread() {
        let p = |q: &str| parse(q, reference());
        // Tuesday 2023-04-18: "since Monday" is the day before.
        let w = window("What have I done since Monday?");
        assert_eq!((w.from, w.to), (d(2023, 4, 17), reference() + 1));
        assert_eq!(window("before Friday").to, d(2023, 4, 14));
        assert!(p("What have I done since Monday?").unwrap().event.is_none());
        for q in [
            "Option 1 may work better, which did I pick?",
            "What did I eat after 2000 steps?",
            "What do I usually read before bed?",
            "What did I eat after work?",
            "Which podcast do I play after dinner?",
            "What do I check before I leave?",
            "Which ornaments did I buy for the christmas tree?",
            "What should my halloween costume be?",
        ] {
            assert_eq!(p(q), None, "{q}");
        }
        // Still dates.
        assert_eq!(window("on 1 May").from, d(2022, 5, 1));
        assert_eq!(window("1st May").from, d(2022, 5, 1));
        assert_eq!(window("May 2nd").from, d(2022, 5, 2));
        assert_eq!(window("after 2020 I moved").from, d(2021, 1, 1));
        assert_eq!(window("what did I buy for christmas").from, d(2022, 12, 25));
        // Still events.
        for (q, words) in [
            ("What did I do after moving to Berlin?", "moving to berlin"),
            (
                "What did I cook before I started the new job?",
                "started the new job",
            ),
            (
                "What was the first issue with my car after its first service?",
                "first service",
            ),
            (
                "How many events did I join before the \"Run for the Cure\" event?",
                "run for the cure event",
            ),
        ] {
            let e = p(q).and_then(|t| t.event).unwrap_or_else(|| panic!("{q}"));
            assert_eq!(e.words, words, "{q}");
        }
        assert!(!p("Which airlines did I fly with before now?").is_some_and(|t| t.prefer_latest));
        assert!(!p("What have I read since now?").is_some_and(|t| t.prefer_latest));
    }

    #[test]
    fn bounds_by_date_and_by_event() {
        let w = window("What did I buy before March?");
        assert_eq!((w.from, w.to), (Micros::MIN, d(2023, 3, 1)));
        let w = window("everything since January");
        assert_eq!((w.from, w.to), (d(2023, 1, 1), reference() + 1));
        let w = window("after March");
        assert_eq!(w.from, d(2023, 4, 1));
        let w = window("money spent since the start of the year");
        assert_eq!((w.from, w.to), (d(2023, 1, 1), reference() + 1));
        let w = window("since the beginning of the month");
        assert_eq!(w.from, d(2023, 4, 1));
        let w = window("since January 2022");
        assert_eq!(w.from, d(2022, 1, 1));
        let w = window("until 2022");
        assert_eq!(w.to, d(2023, 1, 1));
        let t = parse("What changed before the migration?", reference()).unwrap();
        assert_eq!(
            t.event,
            Some(EventBound {
                side: Side::Before,
                words: "migration".into()
            })
        );
        assert_eq!(t.window, None);
        assert_eq!(t.phrase, "before the migration");
        let t = parse(
            "How many charity events did I join before the 'Run for the Cure' event?",
            reference(),
        )
        .unwrap();
        assert_eq!(t.event.unwrap().words, "run for the cure event");
        let t = parse("What did I cook after I moved to Berlin?", reference()).unwrap();
        assert_eq!(
            t.event,
            Some(EventBound {
                side: Side::After,
                words: "moved to berlin".into()
            })
        );
        // Duration questions and empty bounds name no window.
        for q in [
            "How many days before the team meeting did I attend the workshop?",
            "How long have I been working before I started my current job at NovaTech?",
            "What is the order of airlines I flew with before today?",
            "before?",
        ] {
            assert_eq!(parse(q, reference()).and_then(|t| t.event), None, "{q}");
            assert_eq!(parse(q, reference()).and_then(|t| t.window), None, "{q}");
        }
    }

    #[test]
    fn the_last_unit_of_something_is_not_rolling() {
        let w = window("What did I do in the last week of March?");
        assert_eq!((w.from, w.to), (d(2023, 3, 1), d(2023, 4, 1)));
        assert_eq!(window("the last month of 2022").from, d(2022, 1, 1));
    }

    #[test]
    fn offsets_shift_the_date() {
        // Christmas 2022 was the 25th: two days before is the 23rd.
        let w = window("What did I do two days before Christmas?");
        assert_eq!((w.from, w.to), (d(2022, 12, 23), d(2022, 12, 24)));
        let w = window("a week after March 3rd");
        assert_eq!((w.from, w.to), (d(2023, 3, 10), d(2023, 3, 11)));
        let w = window("three months before last year");
        assert_eq!(w.from, d(2021, 10, 1));
        // No date after the offset: neither a window nor an event.
        let t = parse("two days before the migration", reference());
        assert!(t
            .as_ref()
            .is_none_or(|t| t.window.is_none() && t.event.is_none()));
    }

    #[test]
    fn empty_bounded_windows_name_no_time() {
        // In April 2023, "after April" and "after this week" end in the future.
        for q in ["after April", "after this week", "since tomorrow"] {
            assert_eq!(parse(q, reference()).and_then(|t| t.window), None, "{q}");
        }
    }

    #[test]
    fn event_window_includes_the_event_day() {
        let at = d(2023, 3, 10);
        let before = EventBound {
            side: Side::Before,
            words: "x".into(),
        };
        let w = before.window(at, reference()).unwrap();
        assert_eq!((w.from, w.to), (Micros::MIN, at + DAY));
        let after = EventBound {
            side: Side::After,
            words: "x".into(),
        };
        let w = after.window(at, reference()).unwrap();
        assert_eq!((w.from, w.to), (at, reference() + 1));
        assert_eq!(after.window(reference() + DAY, reference()), None);
    }

    #[test]
    fn prefer_latest() {
        for q in [
            "What is my latest project?",
            "Which streaming service did I start using most recently?",
            "Where do I currently live?",
            "What's my current job?",
            "What car do I drive now?",
            "What do I eat these days?",
            "When was the last time I went hiking?",
            "the newest phone",
        ] {
            let t = parse(q, reference()).unwrap_or_else(|| panic!("{q}"));
            assert!(t.prefer_latest, "{q}");
            assert_eq!(t.window, None, "{q}");
        }
        for q in [
            "What is the order of the trips from earliest to latest?",
            "the author discussing her latest thriller novel",
            "Where did I live until now",
        ] {
            assert!(
                !parse(q, reference()).is_some_and(|t| t.prefer_latest),
                "{q}"
            );
        }
        let t = parse("What did I buy most recently, last week?", reference()).unwrap();
        assert!(t.prefer_latest && t.window.is_some());
    }

    #[test]
    fn proximity_and_overlap() {
        let w = TimeWindow::new(d(2023, 4, 10), d(2023, 4, 17)).unwrap();
        assert_eq!(w.proximity(d(2023, 4, 12), None), 1.0);
        assert!(w.overlaps(d(2023, 4, 12), None));
        // Fourteen-day window: half its width away decays to about 1/e.
        let w = TimeWindow::new(d(2023, 4, 3), d(2023, 4, 17)).unwrap();
        let p = w.proximity(d(2023, 4, 24), None);
        assert!((p - (-1.0f64).exp()).abs() < 1e-6, "{p}");
        assert!(w.proximity(d(2023, 3, 26), None) < p);
        let w = TimeWindow::new(d(2023, 4, 10), d(2023, 4, 17)).unwrap();
        // A closed fact counts over its whole interval.
        assert!(w.overlaps(d(2022, 1, 1), Some(d(2023, 4, 11))));
        assert!(!w.overlaps(d(2022, 1, 1), Some(d(2023, 4, 10))));
        // An open fact counts at valid_from only.
        assert!(!w.overlaps(d(2022, 1, 1), None));
        // Half-open: `to` itself is outside.
        assert!(!w.overlaps(d(2023, 4, 17), None));
        assert_eq!(TimeWindow::new(5, 5), None);
        let unbounded = TimeWindow::new(Micros::MIN, d(2023, 1, 1)).unwrap();
        assert!(unbounded.proximity(d(2023, 3, 2), None) < 0.2);
        assert_eq!(unbounded.width(), Micros::MAX);
    }

    #[test]
    fn words_split_and_normalise() {
        assert_eq!(
            words("Valentine's day, 'Run for the Cure' event? don't"),
            [
                "valentine",
                "day",
                ".",
                "run",
                "for",
                "the",
                "cure",
                "event",
                ".",
                "dont"
            ]
        );
    }

    #[test]
    fn out_of_range_reference_is_none() {
        assert_eq!(parse("yesterday", Micros::MAX), None);
    }
}
