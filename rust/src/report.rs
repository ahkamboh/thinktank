//! The daily report (approved items not live past their ETA, the to-confirm
//! queue, and what got done per project) and the "done on a day" feed the
//! UI's Team and Board views read.
//!
//! `thinktank report` prints it on demand (`--write` also saves
//! `reports/<day>.md` next to the database). The UI shows the same data
//! live through `ui.report`.

use crate::daemon::Paths;
use crate::format::clip;
use crate::items::{self, Item, ITEM_COLS};
use crate::js::now_ms;
use crate::ledger::{self, Ident};
use crate::store::{Res, Store};
use rusqlite::Connection;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

const DAY: i64 = 86_400_000;

fn e<E: std::fmt::Display>(err: E) -> String {
    err.to_string()
}

fn civil(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let (y2, m2) = if m <= 2 { (y - 1, m + 9) } else { (y, m - 3) };
    let era = y2.div_euclid(400);
    let yoe = y2 - era * 400;
    let doy = (153 * m2 + 2) / 5 + d - 1;
    era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719_468
}

/// A local day: its name (YYYY-MM-DD) and [start, end) in epoch ms.
#[derive(Debug, Clone, PartialEq)]
pub struct Day {
    pub name: String,
    pub start: i64,
    pub end: i64,
}

pub fn day_of(at: i64) -> Day {
    let off = items::local_offset_ms(at);
    let local_days = (at + off).div_euclid(DAY);
    let (y, m, d) = civil(local_days);
    let start = local_days * DAY - off;
    Day { name: format!("{y:04}-{m:02}-{d:02}"), start, end: start + DAY }
}

/// `day` as YYYY-MM-DD, or today.
pub fn parse_day(day: Option<&str>, now: i64) -> Res<Day> {
    let Some(s) = day.filter(|s| !s.trim().is_empty()) else { return Ok(day_of(now)) };
    let p: Vec<i64> = s.trim().split('-').filter_map(|x| x.parse().ok()).collect();
    let [y, m, d] = p[..] else { return Err(format!("day must be YYYY-MM-DD, not {s}")) };
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return Err(format!("day must be YYYY-MM-DD, not {s}"));
    }
    let noon = days_from_civil(y, m, d) * DAY + DAY / 2;
    Ok(day_of(noon - items::local_offset_ms(noon)))
}

/// Items that reached their goal on a day: decisions live or verified,
/// tasks done, asks answered.
pub fn done(conn: &Connection, day: &Day, project: Option<&str>, areas: &[String]) -> Res<Vec<Item>> {
    let mut sql = format!(
        "SELECT {ITEM_COLS} FROM items WHERE status_at >= ? AND status_at < ?
           AND ((kind = 'decision' AND status IN ('live', 'verified')) OR (kind = 'task' AND status = 'done') OR (kind = 'ask' AND status IN ('answered', 'done')))"
    );
    let mut binds: Vec<rusqlite::types::Value> = vec![day.start.into(), day.end.into()];
    if let Some(p) = project {
        sql.push_str(" AND project = ?");
        binds.push(p.to_string().into());
    }
    if !areas.is_empty() {
        sql.push_str(&format!(" AND area IN ({})", vec!["?"; areas.len()].join(",")));
        binds.extend(areas.iter().map(|a| rusqlite::types::Value::from(a.clone())));
    }
    sql.push_str(" ORDER BY COALESCE(project, ''), status_at LIMIT 1000");
    let mut st = conn.prepare(&sql).map_err(e)?;
    let rows = st.query_map(rusqlite::params_from_iter(binds), items::row_to_item).map_err(e)?.collect::<Result<Vec<_>, _>>().map_err(e)?;
    Ok(rows)
}

/// Approved decisions not live past their ETA (or past the audit window with no ETA).
pub fn late(conn: &Connection, now: i64) -> Res<Vec<Item>> {
    let window = ledger::meta_num(conn, "audit_approved_hours", 48) * 3_600_000;
    let mut st = conn
        .prepare(&format!(
            "SELECT {ITEM_COLS} FROM items WHERE kind = 'decision' AND status IN ('approved', 'building', 'in_release')
               AND ((eta IS NOT NULL AND eta < ?1) OR (eta IS NULL AND COALESCE(decided_at, created_at) < ?2))
             ORDER BY COALESCE(eta, decided_at, created_at) LIMIT 200"
        ))
        .map_err(e)?;
    let rows = st.query_map(rusqlite::params![now, now - window], items::row_to_item).map_err(e)?.collect::<Result<Vec<_>, _>>().map_err(e)?;
    Ok(rows)
}

pub fn to_confirm(conn: &Connection, project: Option<&str>, limit: i64, offset: i64) -> Res<(Vec<Item>, i64)> {
    captures(conn, project, "to_confirm", &[], limit, offset)
}

/// Captures in a status, newest first, optionally only these kinds of find;
/// the total counts every match, not just the page.
pub fn captures(conn: &Connection, project: Option<&str>, status: &str, guesses: &[&str], limit: i64, offset: i64) -> Res<(Vec<Item>, i64)> {
    let guess_clause = if guesses.is_empty() { String::new() } else { format!(" AND detail IN ({})", vec!["?"; guesses.len()].join(",")) };
    let wh = format!("kind = 'capture' AND status = ?1 AND (?2 IS NULL OR project = ?2){guess_clause}");
    let mut binds: Vec<rusqlite::types::Value> = vec![status.to_string().into(), project.map(str::to_string).into()];
    binds.extend(guesses.iter().map(|g| rusqlite::types::Value::from(g.to_string())));
    let total: i64 = conn
        .query_row(&format!("SELECT COUNT(*) FROM items WHERE {wh}"), rusqlite::params_from_iter(binds.iter()), |r| r.get(0))
        .map_err(e)?;
    let mut page = binds.clone();
    page.push(limit.into());
    page.push(offset.into());
    let n = binds.len();
    let mut st = conn
        .prepare(&format!("SELECT {ITEM_COLS} FROM items WHERE {wh} ORDER BY created_at DESC, num DESC LIMIT ?{} OFFSET ?{}", n + 1, n + 2))
        .map_err(e)?;
    let rows = st.query_map(rusqlite::params_from_iter(page.iter()), items::row_to_item).map_err(e)?.collect::<Result<Vec<_>, _>>().map_err(e)?;
    Ok((rows, total))
}

fn by_project(rows: &[Item]) -> Vec<(String, Vec<&Item>)> {
    let mut out: Vec<(String, Vec<&Item>)> = Vec::new();
    for it in rows {
        let p = it.project.clone().unwrap_or_else(|| "(no project)".into());
        match out.iter_mut().find(|x| x.0 == p) {
            Some(x) => x.1.push(it),
            None => out.push((p, vec![it])),
        }
    }
    out
}

fn done_line(it: &Item) -> String {
    format!(
        "- {} {}{}: {}",
        it.short,
        it.status,
        it.release.as_deref().map(|r| format!(" ({})", clip(r, 40))).unwrap_or_default(),
        clip(&it.title, 140)
    )
}

/// The report for a day as markdown, with its counts.
pub fn render(conn: &Connection, day: &Day, now: i64) -> Res<(String, Value)> {
    let late = late(conn, now)?;
    let (caps, n_caps) = to_confirm(conn, None, 30, 0)?;
    let prev = Day { name: day_of(day.start - DAY / 2).name, start: day.start - DAY, end: day.start };
    let done_prev = done(conn, &prev, None, &[])?;
    let done_today = done(conn, day, None, &[])?;
    let mut md = format!(
        "# thinktank daily report: {}\n\n{} late, {} to confirm, {} done yesterday, {} done today so far.\n",
        day.name,
        late.len(),
        n_caps,
        done_prev.len(),
        done_today.len()
    );
    md.push_str(&format!("\n## Approved, not live past the ETA ({})\n\n", late.len()));
    if late.is_empty() {
        md.push_str("Nothing late.\n");
    }
    for it in &late {
        md.push_str(&items::line(it, now));
        md.push('\n');
    }
    md.push_str(&format!("\n## To confirm ({n_caps})\n\n"));
    if caps.is_empty() {
        md.push_str("Nothing waiting.\n");
    }
    for c in &caps {
        md.push_str(&items::capture_line(c));
        md.push('\n');
    }
    for (title, rows) in [(format!("Done yesterday ({})", prev.name), &done_prev), ("Done today so far".to_string(), &done_today)] {
        md.push_str(&format!("\n## {title}, per project ({})\n", rows.len()));
        if rows.is_empty() {
            md.push_str("\nNothing yet.\n");
        }
        for (p, items) in by_project(rows) {
            md.push_str(&format!("\n### {p} ({})\n\n", items.len()));
            for it in items {
                md.push_str(&done_line(it));
                md.push('\n');
            }
        }
    }
    let counts = json!({ "late": late.len(), "to_confirm": n_caps, "done_yesterday": done_prev.len(), "done_today": done_today.len() });
    Ok((md, counts))
}

pub fn reports_dir(db: &Path) -> PathBuf {
    db.parent().map(Path::to_path_buf).unwrap_or_default().join("reports")
}

pub fn report_path(db: &Path, day: &Day) -> PathBuf {
    reports_dir(db).join(format!("{}.md", day.name))
}

/// Write the day's report file (atomically) and log a `report.daily` event.
pub fn write(store: &mut Store, day: &Day, now: i64) -> Res<PathBuf> {
    let (md, counts) = render(&store.conn, day, now)?;
    let path = report_path(&store.db_path, day);
    std::fs::create_dir_all(path.parent().unwrap_or(Path::new("."))).map_err(e)?;
    let tmp = path.with_extension("md.tmp");
    std::fs::write(&tmp, md).map_err(e)?;
    std::fs::rename(&tmp, &path).map_err(e)?;
    let who = Ident { agent: Some("thinktank-report".into()), app: Some("thinktank".into()), ..Default::default() };
    let mut payload = counts;
    payload["day"] = json!(day.name);
    store.tx(|s| ledger::append(&s.conn, "report.daily", None, Some(&format!("r:{}", day.name)), &who, None, &payload))?;
    Ok(path)
}

fn arg<'a>(args: &'a [String], k: &str) -> Option<&'a str> {
    args.iter().position(|a| a == k).and_then(|i| args.get(i + 1)).map(String::as_str)
}

/// `thinktank report [--day YYYY-MM-DD] [--json] [--write [--if-missing]]`
pub fn run_cli(paths: &Paths, args: &[String]) -> i32 {
    let brain = match crate::daemon::open_brain(paths) {
        Ok(b) => b,
        Err(err) => {
            eprintln!("{err}");
            return 1;
        }
    };
    let now = now_ms();
    let day = match parse_day(arg(args, "--day"), now) {
        Ok(d) => d,
        Err(err) => {
            eprintln!("{err}");
            return 2;
        }
    };
    let mut store = brain.store();
    if args.iter().any(|a| a == "--write") {
        if args.iter().any(|a| a == "--if-missing") && report_path(&store.db_path, &day).exists() {
            println!("{} is already there", report_path(&store.db_path, &day).display());
            return 0;
        }
        return match write(&mut store, &day, now) {
            Ok(p) => {
                println!("wrote {}", p.display());
                0
            }
            Err(err) => {
                eprintln!("{err}");
                1
            }
        };
    }
    match render(&store.conn, &day, now) {
        Ok((md, counts)) => {
            if args.iter().any(|a| a == "--json") {
                println!("{}", json!({ "day": day.name, "counts": counts, "markdown": md }));
            } else {
                print!("{md}");
            }
            0
        }
        Err(err) => {
            eprintln!("{err}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn days_round_trip() {
        for days in [-1, 0, 19_000, 20_814, 25_000] {
            let (y, m, d) = civil(days);
            assert_eq!(days_from_civil(y, m, d), days);
        }
        assert_eq!(civil(0), (1970, 1, 1));
        let now = now_ms();
        let today = day_of(now);
        assert!(today.start <= now && now < today.end);
        assert_eq!(parse_day(Some(&today.name), now).unwrap(), today);
        assert!(parse_day(Some("2026-13-01"), now).is_err());
    }
}
