//! Text shown in the UI: dates, previews, initials, search matching.
//! Kept free of Slint so it can be tested on its own.

use chrono::{DateTime, Datelike, Local, NaiveDate, TimeZone};

use crate::store::{Chat, Data, Msg};

const DAYS: [&str; 7] = ["Pazartesi", "Salı", "Çarşamba", "Perşembe", "Cuma", "Cumartesi", "Pazar"];

pub fn local(ts: i64) -> Option<DateTime<Local>> {
    Local.timestamp_opt(ts, 0).single()
}

pub fn today() -> NaiveDate {
    Local::now().date_naive()
}

fn weekday(date: NaiveDate) -> &'static str {
    DAYS[date.weekday().num_days_from_monday() as usize]
}

/// Separator shown above the first message of a day.
pub fn day_label(date: NaiveDate, today: NaiveDate) -> String {
    match (today - date).num_days() {
        0 => "Bugün".into(),
        1 => "Dün".into(),
        2..=6 => weekday(date).into(),
        _ => date.format("%d.%m.%Y").to_string(),
    }
}

/// Time of the last message in the chat list.
pub fn short_time(dt: DateTime<Local>, today: NaiveDate) -> String {
    let date = dt.date_naive();
    match (today - date).num_days() {
        0 => dt.format("%H:%M").to_string(),
        1 => "Dün".into(),
        2..=6 => weekday(date).into(),
        _ => date.format("%d.%m.%y").to_string(),
    }
}

/// First line of the last message, with the sender where it matters.
pub fn preview(chat: &Chat, data: &Data) -> String {
    let Some(m) = chat.msgs.last() else { return String::new() };
    let summary = m.summary();
    let line = summary.lines().next().unwrap_or("");
    if m.from_me {
        format!("Sen: {line}")
    } else if chat.is_group() {
        format!("{}: {line}", data.sender_label(m))
    } else {
        line.to_string()
    }
}

/// A file size the Turkish way: "850 KB", "1,2 MB".
pub fn file_size(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    let b = bytes as f64;
    let text = if b < KB {
        format!("{bytes} B")
    } else if b < KB * KB {
        format!("{:.0} KB", b / KB)
    } else if b < KB * KB * KB {
        format!("{:.1} MB", b / KB / KB)
    } else {
        format!("{:.1} GB", b / KB / KB / KB)
    };
    text.replace('.', ",")
}

/// Letter shown in the avatar.
pub fn initial(name: &str) -> String {
    name.trim_start_matches('+')
        .chars()
        .find(|c| !c.is_whitespace())
        .map(|c| c.to_uppercase().collect())
        .unwrap_or_default()
}

/// Line under the chat title.
pub fn subtitle(chat: &Chat) -> String {
    if chat.is_group() { "Grup".into() } else { chat.phone().unwrap_or_default() }
}

/// Status of an own message as shown under the bubble.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SendState {
    Sent,
    Pending,
    Failed,
}

pub fn send_state(m: &Msg) -> SendState {
    if m.failed {
        SendState::Failed
    } else if m.pending() {
        SendState::Pending
    } else {
        SendState::Sent
    }
}

/// Palette index for a chat's avatar colour. FNV-1a rather than the std
/// hasher, whose output may change between Rust versions and would recolour
/// every avatar after an update.
pub fn tint_index(id: &str, colors: usize) -> usize {
    let hash =
        id.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |h, b| (h ^ b as u64).wrapping_mul(0x0100_0000_01b3));
    (hash % colors as u64) as usize
}

/// Lowercases and drops Turkish diacritics, so "ayse" finds "Ayşe" and
/// "istanbul" finds "İSTANBUL". Plain `to_lowercase` turns "İ" into "i̇"
/// (with a combining dot), which then matches nothing typed by hand.
pub fn fold(s: &str) -> String {
    s.chars()
        .flat_map(char::to_lowercase)
        .filter_map(|c| match c {
            '\u{307}' => None,
            'ı' => Some('i'),
            'ş' => Some('s'),
            'ğ' => Some('g'),
            'ç' => Some('c'),
            'ö' => Some('o'),
            'ü' => Some('u'),
            'â' => Some('a'),
            'î' => Some('i'),
            'û' => Some('u'),
            c => Some(c),
        })
        .collect()
}

/// Whether a chat matches the search box. `query` must already be folded.
/// Digits also match the phone number, ignoring spaces and `+`.
pub fn matches(chat: &Chat, query: &str) -> bool {
    let query = query.trim();
    if query.is_empty() || fold(&chat.display_name()).contains(query) {
        return true;
    }
    let digits: String = query.chars().filter(char::is_ascii_digit).collect();
    let only_number = query.chars().all(|c| c.is_ascii_digit() || " +-()".contains(c));
    only_number && !digits.is_empty() && chat.phone().is_some_and(|p| p.contains(&digits))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn date(y: i32, m: u32, d: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, d).unwrap()
    }

    fn chat(id: &str, name: Option<&str>, last: Option<(bool, &str, &str)>) -> Chat {
        Chat {
            id: id.into(),
            name: name.map(Into::into),
            msgs: last
                .map(|(me, sender, text)| Msg {
                    id: "1".into(),
                    from_me: me,
                    sender: sender.into(),
                    sender_id: String::new(),
                    text: text.into(),
                    ts: 1,
                    failed: false,
                    media: None,
                    ..Default::default()
                })
                .into_iter()
                .collect(),
            ..Default::default()
        }
    }

    #[test]
    fn day_labels() {
        let today = date(2026, 12, 5); // Saturday
        assert_eq!(day_label(today, today), "Bugün");
        assert_eq!(day_label(date(2026, 12, 4), today), "Dün");
        assert_eq!(day_label(date(2026, 12, 1), today), "Salı");
        assert_eq!(day_label(date(2026, 11, 29), today), "Pazar");
        assert_eq!(day_label(date(2026, 11, 28), today), "28.11.2026");
        // Clock skew: a date after today is written out.
        assert_eq!(day_label(date(2026, 12, 6), today), "06.12.2026");
    }

    #[test]
    fn short_times() {
        let today = date(2026, 12, 5);
        let at = |d: NaiveDate, h, m| Local.from_local_datetime(&d.and_hms_opt(h, m, 0).unwrap()).unwrap();
        assert_eq!(short_time(at(today, 9, 5), today), "09:05");
        assert_eq!(short_time(at(date(2026, 12, 4), 23, 0), today), "Dün");
        assert_eq!(short_time(at(date(2026, 12, 2), 1, 0), today), "Çarşamba");
        assert_eq!(short_time(at(date(2025, 1, 2), 1, 0), today), "02.01.25");
    }

    #[test]
    fn file_sizes() {
        assert_eq!(file_size(0), "0 B");
        assert_eq!(file_size(850 * 1024), "850 KB");
        assert_eq!(file_size(1_258_291), "1,2 MB");
        assert_eq!(file_size(3 * 1024 * 1024 * 1024), "3,0 GB");
    }

    #[test]
    fn previews() {
        let d = Data::default();
        assert_eq!(preview(&chat("1@s.whatsapp.net", None, None), &d), "");
        assert_eq!(preview(&chat("1@s.whatsapp.net", None, Some((false, "A", "hi\nthere"))), &d), "hi");
        assert_eq!(preview(&chat("1@s.whatsapp.net", None, Some((true, "Sen", "ok"))), &d), "Sen: ok");
        assert_eq!(preview(&chat("1@g.us", None, Some((false, "Mert", "kim var"))), &d), "Mert: kim var");
    }

    #[test]
    fn initials() {
        assert_eq!(initial("ayşe"), "A");
        assert_eq!(initial("+905551112233"), "9");
        assert_eq!(initial("ıspanak"), "I");
        assert_eq!(initial("  şule"), "Ş");
        assert_eq!(initial(""), "");
    }

    #[test]
    fn subtitles() {
        assert_eq!(subtitle(&chat("905@s.whatsapp.net", Some("A"), None)), "+905");
        assert_eq!(subtitle(&chat("1@g.us", None, None)), "Grup");
        assert_eq!(subtitle(&chat("1@lid", None, None)), "");
    }

    #[test]
    fn folding_handles_turkish_letters() {
        assert_eq!(fold("İSTANBUL"), "istanbul");
        assert_eq!(fold("Işık Çağrı Öğüt"), "isik cagri ogut");
        assert_eq!(fold("Ayşe"), "ayse");
    }

    #[test]
    fn search_matches() {
        let c = chat("905551112233@s.whatsapp.net", Some("Ayşe Yılmaz"), None);
        for q in ["", "ayse", "ayşe", "yilmaz", "AYŞE YIL"] {
            assert!(matches(&c, &fold(q)), "{q}");
        }
        for q in ["555 111", "+90555", "2233"] {
            assert!(matches(&c, &fold(q)), "{q}");
        }
        assert!(!matches(&c, &fold("mehmet")));
        assert!(!matches(&c, &fold("a1")));
        let g = chat("120363@g.us", Some("Halı saha"), None);
        assert!(matches(&g, &fold("hali")));
        assert!(!matches(&g, &fold("120363")));
    }

    #[test]
    fn tint_is_stable_and_in_range() {
        assert_eq!(tint_index("a@s.whatsapp.net", 8), tint_index("a@s.whatsapp.net", 8));
        assert!((0..100).all(|i| tint_index(&i.to_string(), 8) < 8));
    }
}
