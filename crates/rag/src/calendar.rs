//! Indexes calendar events from Thunderbird (read-only calls), one document per
//! event. A repeating event is one document that lists its nearest dates, so a
//! weekly meeting does not fill a result with fifty copies of itself.

use std::collections::{BTreeMap, HashSet};
use std::time::Duration;

use anyhow::{Result, anyhow};
use chrono::{DateTime, Local, NaiveDate, NaiveDateTime, TimeZone, Utc};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tools::mcp::McpServer;

use crate::RagConfig;
use crate::chunk::{self, Passage};
use crate::index::{Doc, RagIndex, Source};

const CALL_TIMEOUT: Duration = Duration::from_secs(60);
/// The most listEvents returns; a range that reaches it is asked again in halves.
const MAX_EVENTS: usize = 500;
const NOTES_CHARS: usize = 3000;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct CalendarReport {
    pub calendars: usize,
    pub events: usize,
    pub changed: usize,
    pub removed: usize,
    pub errors: Vec<String>,
}

/// One pass over every calendar that holds events. Err only when Thunderbird does not answer.
pub async fn sync(ix: &RagIndex, cfg: &RagConfig, server: &McpServer, now: DateTime<Utc>) -> Result<CalendarReport> {
    let list = server.call_json("listCalendars", json!({}), CALL_TIMEOUT).await.map_err(|e| anyhow!("Thunderbird is not answering: {e}"))?;
    let list = match list {
        Value::Array(a) => a,
        other => other["calendars"].as_array().cloned().unwrap_or_default(),
    };
    let have = ix.stamps(Source::Calendar)?;
    let mut rep = CalendarReport::default();
    let mut present: HashSet<String> = HashSet::new();
    let mut unread: Vec<String> = Vec::new();
    for cal in list.iter().filter(|c| c["supportsEvents"] != json!(false) && c["enabled"] != json!(false)) {
        let id = cal["id"].as_str().unwrap_or_default();
        let name = cal["name"].as_str().unwrap_or(id);
        let (from, to) = (now - chrono::Duration::days(cfg.calendar_days_back.into()), now + chrono::Duration::days(cfg.calendar_days_ahead.into()));
        match events(server, id, from, to).await {
            Ok(evs) => {
                rep.calendars += 1;
                for d in documents(&evs, id, name, now) {
                    rep.events += 1;
                    if have.get(&d.key) != Some(&d.stamp) {
                        ix.put(&d)?;
                        rep.changed += 1;
                    }
                    present.insert(d.key);
                }
            }
            Err(e) => {
                rep.errors.push(format!("{name}: {e}"));
                unread.push(format!("{id}|"));
            }
        }
    }
    // A calendar that could not be read keeps its events.
    let gone: Vec<String> = have.into_keys().filter(|k| !present.contains(k) && !unread.iter().any(|u| k.starts_with(u))).collect();
    rep.removed = ix.remove(Source::Calendar, &gone)?;
    Ok(rep)
}

async fn events(server: &McpServer, calendar: &str, from: DateTime<Utc>, to: DateTime<Utc>) -> Result<Vec<Value>, String> {
    let mut out = Vec::new();
    let mut ranges = vec![(from, to)];
    while let Some((a, b)) = ranges.pop() {
        let day = |t: DateTime<Utc>| t.to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        let args = json!({"calendarId": calendar, "startDate": day(a), "endDate": day(b), "maxResults": MAX_EVENTS});
        let v = server.call_json("listEvents", args, CALL_TIMEOUT).await?;
        let got = match v {
            Value::Array(a) => a,
            other => other["events"].as_array().cloned().unwrap_or_default(),
        };
        if got.len() >= MAX_EVENTS && b - a > chrono::Duration::days(1) {
            let mid = a + (b - a) / 2;
            ranges.extend([(mid, b), (a, mid)]);
        } else {
            out.extend(got);
        }
    }
    Ok(out)
}

fn parse_time(s: &str) -> Option<DateTime<Local>> {
    if let Ok(t) = DateTime::parse_from_rfc3339(s) {
        return Some(t.with_timezone(&Local));
    }
    let naive = s.parse::<NaiveDateTime>().ok().or_else(|| s.parse::<NaiveDate>().ok()?.and_hms_opt(0, 0, 0))?;
    Local.from_local_datetime(&naive).earliest()
}

/// Links and HTML in a description are noise to a search, and invitation links run to thousands of characters.
fn clean(s: &str) -> String {
    let tags = regex::Regex::new(r"<[^>]*>").expect("valid");
    let links = regex::Regex::new(r"(https?://[^\s/?#]+)[^\s]{60,}").expect("valid");
    let s = s.replace("<br>", "\n").replace("</p>", "\n").replace("&nbsp;", " ").replace("&amp;", "&");
    links.replace_all(&tags.replace_all(&s, " "), "$1/…").chars().take(NOTES_CHARS).collect()
}

fn when(e: &Value) -> Option<(DateTime<Local>, String)> {
    let start = parse_time(e["startDate"].as_str()?)?;
    if e["allDay"] == json!(true) {
        return Some((start, start.format("%A %Y-%m-%d (all day)").to_string()));
    }
    let end = e["endDate"].as_str().and_then(parse_time);
    let to = match end {
        Some(x) if x.date_naive() == start.date_naive() => format!(" to {}", x.format("%H:%M")),
        Some(x) => format!(" to {}", x.format("%A %Y-%m-%d %H:%M")),
        None => String::new(),
    };
    Some((start, format!("{}{to}", start.format("%A %Y-%m-%d %H:%M"))))
}

fn documents(events: &[Value], calendar_id: &str, calendar: &str, now: DateTime<Utc>) -> Vec<Doc> {
    let mut by_id: BTreeMap<&str, Vec<(DateTime<Local>, String, &Value)>> = BTreeMap::new();
    for e in events {
        if let (Some(id), Some((t, text))) = (e["id"].as_str(), when(e)) {
            let dates = by_id.entry(id).or_default();
            if !dates.iter().any(|(x, ..)| *x == t) {
                dates.push((t, text, e));
            }
        }
    }
    by_id
        .into_iter()
        .map(|(id, mut dates)| {
            dates.sort_by_key(|(t, ..)| *t);
            let next = dates.iter().position(|(t, ..)| *t >= now).unwrap_or(dates.len() - 1);
            let (start, text, e) = &dates[next];
            let title = e["title"].as_str().filter(|t| !t.trim().is_empty()).unwrap_or("(no title)").trim();
            let head = format!("Event: {title}\nWhen: {text}");
            let mut body = vec![head.clone()];
            if dates.len() > 1 {
                let near: Vec<&str> = dates[next.saturating_sub(3)..(next + 7).min(dates.len())].iter().map(|(_, s, _)| s.as_str()).collect();
                body.push(format!("Repeats, {} dates in the calendar. Nearest: {}", dates.len(), near.join("; ")));
            }
            let person = |v: &Value| v["commonName"].as_str().filter(|s| !s.is_empty()).map(String::from).or_else(|| v["id"].as_str().map(|s| s.trim_start_matches("mailto:").to_string()));
            let with: Vec<String> = e["attendees"].as_array().into_iter().flatten().take(20).filter_map(person).collect();
            for (label, value) in [
                ("Where", clean(e["location"].as_str().unwrap_or(""))),
                ("Calendar", calendar.to_string()),
                ("Organizer", person(&e["organizer"]).unwrap_or_default()),
                ("With", with.join(", ")),
            ] {
                if !value.trim().is_empty() {
                    body.push(format!("{label}: {}", value.trim()));
                }
            }
            let mut passages = vec![];
            // Notes go in the first passage when they fit; every later one repeats what the event is.
            let notes = clean(e["description"].as_str().unwrap_or(""));
            let (rest, _) = chunk::split(&notes, 4);
            let mut rest = rest.into_iter();
            if let Some(p) = rest.next() {
                body.push(format!("Notes: {}", p.text));
            }
            passages.push(Passage { line: 1, text: body.join("\n") });
            passages.extend(rest.map(|p| Passage { line: 1, text: format!("{head}\nNotes, continued: {}", p.text) }));
            let mut h = Sha256::new();
            passages.iter().for_each(|p| h.update(p.text.as_bytes()));
            let stamp = h.finalize()[..8].iter().map(|b| format!("{b:02x}")).collect();
            Doc { source: Source::Calendar, key: format!("{calendar_id}|{id}"), title: title.to_string(), stamp, date: start.format("%Y-%m-%d").to_string(), passages, cut: false }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_repeating_event_is_one_document_around_today() {
        let evs: Vec<Value> = (1..=28)
            .step_by(7)
            .map(|d| json!({"id": "w", "title": "Team sync", "startDate": format!("2026-12-{d:02}T17:00:00"), "endDate": format!("2026-12-{d:02}T18:00:00")}))
            .chain([json!({"id": "x", "title": "Dentist", "startDate": "2026-12-20", "allDay": true, "location": "12 Main St", "attendees": [{"id": "mailto:a@b.test", "commonName": ""}],
                "description": format!("Bring the card<https://t.test/{}> and <b>arrive</b> early https://z.test/{}", "x".repeat(900), "y".repeat(300))})])
            .collect();
        let now = Local.with_ymd_and_hms(2026, 12, 10, 12, 0, 0).unwrap().with_timezone(&Utc);
        let d = documents(&evs, "cal", "Home", now);
        assert_eq!(d.len(), 2);
        let w = &d[0];
        assert_eq!((w.key.as_str(), w.date.as_str(), w.passages.len()), ("cal|w", "2026-12-15", 1));
        assert!(w.passages[0].text.contains("When: Tuesday 2026-12-15 17:00 to 18:00") && w.passages[0].text.contains("4 dates"));
        let x = &d[1].passages[0].text;
        assert!(x.contains("Sunday 2026-12-20 (all day)") && x.contains("Where: 12 Main St") && x.contains("With: a@b.test"), "{x}");
        assert!(x.contains("Bring the card") && x.contains("https://z.test/…") && !x.contains("xxx") && !x.contains("yyy"), "{x}");
    }

    #[test]
    fn long_notes_repeat_the_event_in_every_passage() {
        let e = json!({"id": "i", "title": "Interview", "startDate": "2026-12-15T09:00:00", "description": "Prepare the systems design round. ".repeat(80)});
        let d = documents(&[e], "c", "Work", Utc::now());
        assert!(d[0].passages.len() > 1);
        assert!(d[0].passages.iter().all(|p| p.text.starts_with("Event: Interview\nWhen: Tuesday 2026-12-15 09:00")));
    }
}
