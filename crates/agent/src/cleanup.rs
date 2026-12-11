//! Destination reconciliation: DeleteExtra, the trash folder and retention.

use crate::backup::{join_openlist, ErrSink};
use opback_openlist::{Cancel, Client};
use opback_types::Job;
use std::collections::{HashMap, HashSet};
use time::format_description::FormatItem;
use time::macros::format_description;
use time::OffsetDateTime;

/// Managed trash folder created inside a job's destination root.
const TRASH_DIR_NAME: &str = ".olb-trash";

/// Snapshot folder name format, parseable and lexicographically sortable.
const TRASH_TIME_FMT: &[FormatItem<'_>] = format_description!("[year][month][day]T[hour][minute][second]Z");

/// One entry found under the destination root.
struct DestEntry {
    rel: String,
    is_dir: bool,
}

/// Reconciles the job's destination with the set of files expected from the
/// source. Files present at the destination but absent from `expected` are
/// "extra": moved into a timestamped trash folder (when a retention window is
/// configured) or deleted immediately. Trash snapshots older than the
/// retention window are then purged.
pub fn cleanup_destination(
    ol: &Client,
    _job: &Job,
    dest: &str,
    expected: &HashSet<String>,
    now: OffsetDateTime,
    cancel: &Cancel,
    sink: &ErrSink,
    logf: &(dyn Fn(&str) + Sync),
) {
    if let Err(e) = ol.ensure_dir(dest) {
        sink.add(format!("创建目标目录 {} 失败: {}", dest, e));
        return;
    }

    let entries = match list_dest(ol, dest, cancel) {
        Ok(e) => e,
        Err(e) => {
            sink.add(format!("列举目标目录 {} 失败: {}", dest, e));
            return;
        }
    };

    // Group extra files by their parent directory so each directory can be
    // moved with a single API call.
    let mut by_dir: HashMap<String, Vec<String>> = HashMap::new();
    let mut extras = 0;
    for e in &entries {
        if e.is_dir || expected.contains(&e.rel) {
            continue;
        }
        extras += 1;
        let (dir, name) = match e.rel.rsplit_once('/') {
            Some((d, n)) => (d.to_string(), n.to_string()),
            None => (String::new(), e.rel.clone()),
        };
        by_dir.entry(dir).or_default().push(name);
    }

    let trash_root = join_openlist(dest, TRASH_DIR_NAME);

    if extras > 0 {
        if _job.options.retention_days > 0 {
            move_to_trash(ol, dest, &trash_root, now, &by_dir, cancel, sink, logf);
        } else {
            for dir in sorted_keys(&by_dir) {
                let src_dir = join_openlist(dest, &dir);
                if let Err(e) = ol.remove(&src_dir, &by_dir[&dir]) {
                    sink.add(format!("删除目标端多余文件失败 ({}): {}", src_dir, e));
                }
            }
            logf(&format!("清理目标端多余文件：永久删除 {} 个文件", extras));
        }

        // Directories that just became empty are no longer needed.
        if let Err(e) = ol.remove_empty_dirs(dest) {
            logf(&format!("清理空目录失败（忽略）：{}", e));
        }
    }

    // Purge expired snapshots. Runs even when nothing moved so previously
    // retained files eventually expire on idle runs.
    if _job.options.retention_days > 0 && has_trash(ol, &trash_root) {
        prune_trash(
            ol,
            &trash_root,
            now,
            _job.options.retention_days,
            cancel,
            sink,
            logf,
        );
    }
}

fn move_to_trash(
    ol: &Client,
    dest: &str,
    trash_root: &str,
    now: OffsetDateTime,
    by_dir: &HashMap<String, Vec<String>>,
    cancel: &Cancel,
    sink: &ErrSink,
    logf: &(dyn Fn(&str) + Sync),
) {
    let snap_name = now
        .format(TRASH_TIME_FMT)
        .unwrap_or_else(|_| "00000000T000000Z".to_string());
    let snap_root = join_openlist(trash_root, &snap_name);
    let mut moved = 0;
    for dir in sorted_keys(by_dir) {
        if cancel.is_cancelled() {
            break;
        }
        let mut names = by_dir[&dir].clone();
        names.sort();
        let dst_dir = join_openlist(&snap_root, &dir);
        if let Err(e) = ol.ensure_dir(&dst_dir) {
            sink.add(format!("创建回收站目录 {} 失败: {}", dst_dir, e));
            continue;
        }
        let src_dir = join_openlist(dest, &dir);
        match ol.move_names(&src_dir, &dst_dir, &names) {
            Ok(()) => moved += names.len(),
            Err(e) => sink.add(format!("移动到回收站失败 ({}): {}", src_dir, e)),
        }
    }
    if moved > 0 {
        logf(&format!(
            "清理目标端多余文件：移动 {} 个文件到回收站 {}",
            moved, snap_root
        ));
    }
}

fn prune_trash(
    ol: &Client,
    trash_root: &str,
    now: OffsetDateTime,
    retention_days: i64,
    cancel: &Cancel,
    sink: &ErrSink,
    logf: &(dyn Fn(&str) + Sync),
) {
    let res = match ol.list(trash_root, false) {
        Ok(r) => r,
        Err(e) => {
            sink.add(format!("读取回收站 {} 失败: {}", trash_root, e));
            return;
        }
    };
    let cutoff = now - time::Duration::days(retention_days);
    let mut purged = 0;
    for o in &res.content {
        if cancel.is_cancelled() {
            break;
        }
        if !o.is_dir {
            continue;
        }
        let ts = match parse_trash_time(&o.name) {
            Some(t) => t,
            None => continue,
        };
        if ts > cutoff {
            continue;
        }
        if let Err(e) = ol.remove(trash_root, std::slice::from_ref(&o.name)) {
            sink.add(format!("清理过期回收站 {}/{} 失败: {}", trash_root, o.name, e));
            continue;
        }
        purged += 1;
    }
    if purged > 0 {
        logf(&format!("清理回收站：删除 {} 个过期快照", purged));
    }
}

fn parse_trash_time(name: &str) -> Option<OffsetDateTime> {
    time::PrimitiveDateTime::parse(name, TRASH_TIME_FMT)
        .ok()
        .map(|p| p.assume_utc())
}

fn list_dest(ol: &Client, root: &str, cancel: &Cancel) -> Result<Vec<DestEntry>, String> {
    let mut out = Vec::new();
    walk_list(ol, root, "", cancel, &mut out)?;
    Ok(out)
}

fn walk_list(
    ol: &Client,
    dir: &str,
    rel_dir: &str,
    cancel: &Cancel,
    out: &mut Vec<DestEntry>,
) -> Result<(), String> {
    if cancel.is_cancelled() {
        return Err("cancelled".to_string());
    }
    let res = ol.list(dir, false).map_err(|e| e.to_string())?;
    for o in res.content {
        if rel_dir.is_empty() && o.name == TRASH_DIR_NAME {
            continue;
        }
        let rel = if rel_dir.is_empty() {
            o.name.clone()
        } else {
            format!("{}/{}", rel_dir, o.name)
        };
        let is_dir = o.is_dir;
        out.push(DestEntry { rel: rel.clone(), is_dir });
        if is_dir {
            walk_list(ol, &join_openlist(dir, &o.name), &rel, cancel, out)?;
        }
    }
    Ok(())
}

fn has_trash(ol: &Client, trash_root: &str) -> bool {
    matches!(ol.get(trash_root), Ok(obj) if obj.is_dir)
}

fn sorted_keys(m: &HashMap<String, Vec<String>>) -> Vec<String> {
    let mut out: Vec<String> = m.keys().cloned().collect();
    out.sort();
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trash_time_roundtrip() {
        let t = time::macros::datetime!(2026-01-02 03:04:05 UTC);
        let name = t.format(TRASH_TIME_FMT).unwrap();
        assert_eq!(name, "20260102T030405Z");
        assert_eq!(parse_trash_time(&name), Some(t));
        assert_eq!(parse_trash_time("not-a-snapshot"), None);
    }

    #[test]
    fn empty_dir_join() {
        assert_eq!(join_openlist("", "a.txt"), "//a.txt"); // matches Go joinOpenList
    }
}
