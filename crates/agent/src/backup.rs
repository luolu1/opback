//! The backup engine: scan, stage, upload and reconcile.

use crate::manifest::Manifest;
use opback_openlist::{Cancel, Client, PutOptions};
use opback_types::Job;
use std::collections::HashSet;
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::SystemTime;
use time::OffsetDateTime;

/// Accumulates the outcome of one backup run.
#[derive(Clone, Copy, Debug, Default)]
pub struct Stats {
    pub files_total: i64,
    pub files_done: i64,
    pub files_skipped: i64,
    pub files_failed: i64,
    pub bytes_total: i64,
    pub bytes_done: i64,
}

/// One file selected for upload.
#[derive(Clone, Debug)]
pub struct SourceFile {
    /// forward-slash path relative to the source root
    pub rel: String,
    /// absolute path on disk (or the staged copy)
    pub abs: PathBuf,
    pub size: i64,
    /// Unix seconds
    pub mtime: i64,
    /// A staged copy whose source kept changing while it was copied. It is
    /// still uploaded but kept out of the incremental manifest.
    pub unstable: bool,
}

/// Bounded collector for per-file error messages.
pub struct ErrSink {
    inner: Mutex<Vec<String>>,
}

impl ErrSink {
    pub fn new() -> Self {
        Self { inner: Mutex::new(Vec::new()) }
    }
    /// Appends `msg` unless the cap of 50 messages is reached.
    pub fn add(&self, msg: String) {
        let mut g = self.inner.lock().unwrap();
        if g.len() < 50 {
            g.push(msg);
        }
    }
    pub fn into_vec(self) -> Vec<String> {
        self.inner.into_inner().unwrap()
    }
}

impl Default for ErrSink {
    fn default() -> Self {
        Self::new()
    }
}

/// Copies every selected file from the job's source into OpenList. Reports
/// progress through the callback and returns the final statistics together
/// with any per-file error messages.
pub fn run_backup(
    ol: &Client,
    job: &Job,
    mf: &Manifest,
    cancel: &Cancel,
    progress: &(dyn Fn(Stats) + Sync),
    logf: &(dyn Fn(&str) + Sync),
) -> (Stats, Vec<String>) {
    let sink = Arc::new(ErrSink::new());
    let mut stats = Stats::default();
    let mut staged_dir: Option<PathBuf> = None;

    {
        // Inner closure so staged-directory cleanup always runs.
        let mut body = || {
            let root = PathBuf::from(&job.source);
            logf(&format!("开始扫描源路径：{}", root.display()));
            let info = match fs::metadata(&root) {
                Ok(i) => i,
                Err(e) => {
                    sink.add(format!("无法访问源路径 {}: {}", job.source, e));
                    progress(stats);
                    return;
                }
            };

            let mut destination_root = job.dest.clone();
            if info.is_dir() {
                destination_root = join_openlist(&destination_root, &file_base(&root));
                logf(&format!("目录源的目标根目录：{}", destination_root));
            } else {
                logf(&format!(
                    "文件源的目标路径：{}",
                    join_openlist(&destination_root, &file_base(&root))
                ));
            }

            // Collect the file list.
            let files: Vec<SourceFile> = if !info.is_dir() {
                vec![SourceFile {
                    rel: file_base(&root),
                    abs: root.clone(),
                    size: info.len() as i64,
                    mtime: mtime_unix(&info),
                    unstable: false,
                }]
            } else {
                collect_files(&root, &job.options, logf)
            };
            logf(&format!(
                "扫描完成：发现 {} 个文件，共 {} 字节",
                files.len(),
                total_file_bytes(&files)
            ));

            for f in &files {
                stats.files_total += 1;
                stats.bytes_total += f.size;
            }
            progress(stats);

            // Optional staging: copy the selection to a temporary directory
            // first, then upload from that stable copy.
            let mut upload_files = files.clone();
            let mut staging_ran = false;
            if job.options.staging && !files.is_empty() {
                let mut to_stage = files.clone();
                if job.options.incremental {
                    to_stage.clear();
                    for f in &files {
                        if mf.matches(&f.rel, f.size, f.mtime) {
                            stats.files_skipped += 1;
                            logf(&format!("增量跳过：{}", f.rel));
                            continue;
                        }
                        to_stage.push(f.clone());
                    }
                    if to_stage.is_empty() {
                        upload_files.clear();
                    }
                }
                if !to_stage.is_empty() {
                    staging_ran = true;
                    let (staged, root_opt) = stage_files(
                        job, &root, info.is_dir(), &to_stage, &mut stats, &sink, logf, cancel,
                    );
                    if let Some(r) = root_opt {
                        staged_dir = Some(r);
                    }
                    upload_files = staged;
                }
                progress(stats);
            }

            if files.is_empty() {
                logf("源目录中没有需要备份的文件");
            } else {
                logf(&format!(
                    "发现 {} 个文件，共 {} 字节",
                    stats.files_total, stats.bytes_total
                ));
                if upload_files.is_empty() {
                    if staging_ran {
                        logf("复制阶段没有可上传的文件");
                    }
                } else {
                    let upload_dest = destination_root.clone();
                    // Make sure the destination root exists.
                    if let Err(e) = ol.ensure_dir(&destination_root) {
                        sink.add(format!("创建目标目录 {} 失败: {}", destination_root, e));
                        return;
                    }
                    logf(&format!("目标目录已确认：{}", destination_root));

                    // Create every needed sub-directory in depth order.
                    for d in needed_dirs(&upload_files) {
                        if cancel.is_cancelled() {
                            break;
                        }
                        match ol.mkdir(&join_openlist(&destination_root, &d)) {
                            Ok(()) => logf(&format!(
                                "创建目标子目录：{}",
                                join_openlist(&destination_root, &d)
                            )),
                            Err(e) => sink.add(format!(
                                "创建目录 {} 失败: {}",
                                join_openlist(&destination_root, &d),
                                e
                            )),
                        }
                    }

                    // Upload files with a bounded worker pool.
                    let mut concurrency = job.options.concurrency;
                    if concurrency <= 0 {
                        concurrency = 2;
                    }
                    let concurrency = (concurrency as usize).min(upload_files.len()).max(1);

                    let stats_shared = Arc::new(Mutex::new(stats));
                    let (tx, rx) = mpsc::channel::<SourceFile>();
                    let rx = Arc::new(Mutex::new(rx));

                    std::thread::scope(|scope| {
                        for _ in 0..concurrency {
                            let rx = Arc::clone(&rx);
                            let stats_shared = Arc::clone(&stats_shared);
                            let sink = Arc::clone(&sink);
                            let dest = upload_dest.clone();
                            scope.spawn(move || loop {
                                let item = {
                                    let guard = rx.lock().unwrap();
                                    guard.recv()
                                };
                                let f = match item {
                                    Ok(f) => f,
                                    Err(_) => return,
                                };
                                if cancel.is_cancelled() {
                                    return;
                                }
                                upload_one_file(
                                    ol,
                                    job,
                                    &dest,
                                    mf,
                                    &f,
                                    &stats_shared,
                                    &sink,
                                    logf,
                                    cancel,
                                );
                                let snapshot = *stats_shared.lock().unwrap();
                                progress(snapshot);
                            });
                        }

                        for f in &upload_files {
                            if cancel.is_cancelled() {
                                break;
                            }
                            if tx.send(f.clone()).is_err() {
                                break;
                            }
                        }
                        drop(tx);
                    });

                    stats = *stats_shared.lock().unwrap();
                }
            }

            if cancel.is_cancelled() {
                sink.add("任务已取消".to_string());
                logf("任务收到取消信号");
            }

            // Reconcile the destination with the source selection.
            if job.options.delete_extra && !cancel.is_cancelled() {
                let mut expected: HashSet<String> = HashSet::with_capacity(files.len());
                for f in &files {
                    expected.insert(f.rel.clone());
                }
                let now = OffsetDateTime::now_utc();
                crate::cleanup::cleanup_destination(
                    ol,
                    job,
                    &destination_root,
                    &expected,
                    now,
                    cancel,
                    &sink,
                    logf,
                );
            }

            if let Err(e) = mf.save() {
                sink.add(format!("保存增量索引失败: {}", e));
            }
        };
        body();
    }

    if let Some(dir) = staged_dir {
        let _ = fs::remove_dir_all(dir);
    }
    (stats, Arc::try_unwrap(sink).map(|s| s.into_vec()).unwrap_or_default())
}

// ---- staging -------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn stage_files(
    job: &Job,
    source_root: &Path,
    source_is_dir: bool,
    files: &[SourceFile],
    stats: &mut Stats,
    sink: &ErrSink,
    logf: &(dyn Fn(&str) + Sync),
    cancel: &Cancel,
) -> (Vec<SourceFile>, Option<PathBuf>) {
    let dir = if job.options.staging_dir.trim().is_empty() {
        std::env::temp_dir()
    } else {
        PathBuf::from(job.options.staging_dir.trim())
    };

    // Refuse a staging directory inside the source.
    if source_is_dir {
        let abs_source = fs::canonicalize(source_root).ok();
        let abs_dir = fs::canonicalize(&dir).ok().or_else(|| {
            // The directory may not exist yet; canonicalize its parent chain.
            let parent = dir.parent()?;
            let p = fs::canonicalize(parent).ok()?;
            Some(p.join(dir.file_name()?))
        });
        if let (Some(src), Some(d)) = (abs_source, abs_dir) {
            if d == src || d.starts_with(&src) {
                sink.add(format!(
                    "临时目录 {} 不能位于源目录 {} 内",
                    d.display(),
                    src.display()
                ));
                stats.files_failed += files.len() as i64;
                return (Vec::new(), None);
            }
        }
    }

    let root = match mkdtemp(&dir, "opback-stage-") {
        Ok(r) => r,
        Err(e) => {
            sink.add(format!("创建临时目录失败（{}）: {}", dir.display(), e));
            stats.files_failed += files.len() as i64;
            return (Vec::new(), None);
        }
    };
    logf(&format!("正在复制 {} 个文件到临时目录 {}", files.len(), root.display()));

    let mut staged = Vec::with_capacity(files.len());
    for f in files {
        if cancel.is_cancelled() {
            break;
        }
        let dst = root.join(f.rel.replace('/', std::path::MAIN_SEPARATOR_STR));
        if let Some(parent) = dst.parent() {
            if let Err(e) = fs::create_dir_all(parent) {
                stats.files_failed += 1;
                sink.add(format!("创建临时子目录失败（{}）: {}", f.rel, e));
                continue;
            }
        }
        match copy_to_staging(cancel, &f.abs, &dst, job.options.verify_consistency) {
            Ok((info, changed)) => {
                if changed {
                    sink.add(format!(
                        "文件 {} 在复制期间仍被修改，临时副本可能不是一致快照",
                        f.rel
                    ));
                }
                staged.push(SourceFile {
                    rel: f.rel.clone(),
                    abs: dst,
                    size: info.len() as i64,
                    mtime: mtime_unix(&info),
                    unstable: changed,
                });
            }
            Err(e) => {
                if cancel.is_cancelled() {
                    break;
                }
                if e.kind() == io::ErrorKind::NotFound {
                    stats.files_skipped += 1;
                    logf(&format!("跳过已消失的文件 {}", f.rel));
                    continue;
                }
                stats.files_failed += 1;
                sink.add(format!("复制 {} 到临时目录失败: {}", f.rel, e));
            }
        }
    }
    (staged, Some(root))
}

fn copy_to_staging(cancel: &Cancel, src: &Path, dst: &Path, verify: bool) -> io::Result<(Metadata, bool)> {
    const ATTEMPTS: usize = 2; // one retry for truncation races and verification
    let mut last: Option<Metadata> = None;
    for attempt in 1..=ATTEMPTS {
        match copy_once(cancel, src, dst) {
            Ok((info, changed)) => {
                if !verify || !changed {
                    return Ok((info, false));
                }
                last = Some(info);
            }
            Err(e) => {
                if is_truncated(&e) && attempt < ATTEMPTS {
                    continue;
                }
                let _ = fs::remove_file(dst);
                return Err(e);
            }
        }
    }
    Ok((last.expect("at least one attempt ran"), true))
}

fn copy_once(cancel: &Cancel, src: &Path, dst: &Path) -> io::Result<(Metadata, bool)> {
    let mut input = File::open(src)?;
    let before = input.metadata()?;

    let mut output = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(dst)?;
    let size = before.len();
    let mut remaining = size;
    let mut buf = vec![0u8; 64 * 1024];
    while remaining > 0 {
        if cancel.is_cancelled() {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "run cancelled"));
        }
        let want = remaining.min(buf.len() as u64) as usize;
        let n = input.read(&mut buf[..want])?;
        if n == 0 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "source truncated"));
        }
        output.write_all(&buf[..n])?;
        remaining -= n as u64;
    }
    drop(output);
    let _ = fs::set_permissions(dst, before.permissions());
    if let Ok(mtime) = before.modified() {
        set_mtime(dst, mtime);
    }

    match fs::metadata(src) {
        Ok(after) => {
            let changed = after.len() != before.len() || after.modified().ok() != before.modified().ok();
            Ok((before, changed))
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            // Removed while copying: the copy itself is complete.
            Ok((before, true))
        }
        Err(e) => Err(e),
    }
}

/// Preserves the source modification time on the staged copy.
#[allow(deprecated)]
fn set_mtime(path: &Path, mtime: SystemTime) {
    let _ = filetime::set_file_mtime(path, filetime::FileTime::from_system_time(mtime));
}

fn is_truncated(e: &io::Error) -> bool {
    e.kind() == io::ErrorKind::UnexpectedEof || e.kind() == io::ErrorKind::Interrupted && false
}

/// Creates a unique temporary directory under `parent` with `prefix`.
fn mkdtemp(parent: &Path, prefix: &str) -> io::Result<PathBuf> {
    use rand::RngCore;
    for _ in 0..100 {
        let mut b = [0u8; 8];
        rand::thread_rng().fill_bytes(&mut b);
        let candidate = parent.join(format!("{}{}", prefix, hex::encode(b)));
        match fs::create_dir(&candidate) {
            Ok(()) => return Ok(candidate),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::new(io::ErrorKind::AlreadyExists, "could not create temp dir"))
}

// ---- upload --------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn upload_one_file(
    ol: &Client,
    job: &Job,
    destination_root: &str,
    mf: &Manifest,
    f: &SourceFile,
    stats: &Mutex<Stats>,
    sink: &ErrSink,
    logf: &(dyn Fn(&str) + Sync),
    cancel: &Cancel,
) {
    logf(&format!("准备处理文件：{}", f.rel));
    if job.options.incremental && mf.matches(&f.rel, f.size, f.mtime) {
        stats.lock().unwrap().files_skipped += 1;
        logf(&format!("增量跳过：{}", f.rel));
        return;
    }

    let attempts = if job.options.verify_consistency { 2 } else { 1 };
    let dest = join_openlist(destination_root, &f.rel);

    let mut uploaded: i64 = 0;
    let mut final_size: i64 = 0;
    let mut final_mtime: i64 = 0;
    let mut consistent = false;
    let mut have_final = false;

    for attempt in 1..=attempts {
        logf(&format!("开始上传：{}（第 {}/{} 次）", f.rel, attempt, attempts));
        let mut file = match File::open(&f.abs) {
            Ok(fh) => fh,
            Err(e) => {
                if e.kind() == io::ErrorKind::NotFound {
                    stats.lock().unwrap().files_skipped += 1;
                    logf(&format!("跳过已消失的文件 {}", f.rel));
                    return;
                }
                stats.lock().unwrap().files_failed += 1;
                sink.add(format!("打开 {} 失败: {}", f.rel, e));
                logf(&format!("上传失败，无法打开：{}", f.rel));
                return;
            }
        };
        let fi = match file.metadata() {
            Ok(m) => m,
            Err(e) => {
                stats.lock().unwrap().files_failed += 1;
                sink.add(format!("读取 {} 元数据失败: {}", f.rel, e));
                logf(&format!("上传失败，无法读取元数据：{}", f.rel));
                return;
            }
        };

        let opts = PutOptions {
            overwrite: job.options.overwrite,
            last_modified: fi.modified().ok().and_then(system_time_to_offset),
            ..Default::default()
        };
        let size = fi.len() as i64;
        if let Err(e) = ol.put(&dest, &mut file, size, &opts, cancel) {
            if cancel.is_cancelled() {
                return;
            }
            stats.lock().unwrap().files_failed += 1;
            sink.add(format!("上传 {} 失败: {}", f.rel, e));
            logf(&format!("上传失败：{}（{}）", f.rel, e));
            return;
        }

        uploaded = size;
        final_size = size;
        final_mtime = mtime_unix(&fi);
        have_final = true;
        if !job.options.verify_consistency {
            consistent = true;
            break;
        }

        // Re-stat after the upload to detect a file still being written to.
        let after = fs::metadata(&f.abs);
        if let Ok(after) = after {
            if after.len() == fi.len() && after.modified().ok() == fi.modified().ok() {
                consistent = true;
                break;
            }
        }
        if attempt < attempts {
            logf(&format!(
                "文件 {} 在上传期间发生变化，重试上传（{}/{}）",
                f.rel, attempt, attempts
            ));
        }
    }

    {
        let mut s = stats.lock().unwrap();
        s.files_done += 1;
        s.bytes_done += uploaded;
        if consistent && have_final && !f.unstable {
            mf.set(&f.rel, final_size, final_mtime);
        }
    }

    if !consistent {
        sink.add(format!(
            "文件 {} 在上传期间持续被修改，已保存当时内容但可能不是一致快照；可启用「先复制到临时目录再上传」，或先用数据库工具生成一致性转储再备份该转储",
            f.rel
        ));
    }
    logf(&format!("上传完成：{}（{} 字节）", f.rel, uploaded));
}

// ---- scanning ------------------------------------------------------------

/// Walks the source root, honouring the include/exclude options. Follows
/// symlinks when requested and guards against cycles.
pub fn collect_files(root: &Path, opt: &opback_types::JobOptions, logf: &(dyn Fn(&str) + Sync)) -> Vec<SourceFile> {
    let mut files = Vec::new();
    let mut visited: HashSet<PathBuf> = HashSet::new();
    walk(root, "", opt, &mut files, &mut visited, logf);
    files
}

fn walk(
    dir: &Path,
    rel_dir: &str,
    opt: &opback_types::JobOptions,
    files: &mut Vec<SourceFile>,
    visited: &mut HashSet<PathBuf>,
    logf: &(dyn Fn(&str) + Sync),
) {
    let entries = match fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) => {
            logf(&format!("无法读取目录 {}: {}", dir.display(), e));
            return;
        }
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        let abs = dir.join(&name);
        let rel = if rel_dir.is_empty() {
            name.clone()
        } else {
            format!("{}/{}", rel_dir, name)
        };

        let ft = match entry.file_type() {
            Ok(t) => t,
            Err(_) => continue,
        };
        if ft.is_symlink() && !opt.follow_symlinks {
            logf(&format!("跳过符号链接 {}", rel));
            continue;
        }

        // `metadata` follows symlinks so linked directories are traversed.
        let fi = match fs::metadata(&abs) {
            Ok(m) => m,
            Err(e) => {
                logf(&format!("无法访问 {}: {}", rel, e));
                continue;
            }
        };

        if fi.is_dir() {
            if match_any(&opt.exclude, &rel, true) {
                continue;
            }
            if let Ok(real) = fs::canonicalize(&abs) {
                if !visited.insert(real) {
                    continue;
                }
            }
            walk(&abs, &rel, opt, files, visited, logf);
            continue;
        }

        if match_any(&opt.exclude, &rel, false) {
            continue;
        }
        if !opt.include.is_empty() && !match_any(&opt.include, &rel, false) {
            continue;
        }

        files.push(SourceFile {
            rel,
            abs,
            size: fi.len() as i64,
            mtime: mtime_unix(&fi),
            unstable: false,
        });
    }
}

/// Returns every directory that must exist at the destination, shallowest
/// first so parents are created before their children.
pub fn needed_dirs(files: &[SourceFile]) -> Vec<String> {
    let mut set: HashSet<String> = HashSet::new();
    for f in files {
        let parts: Vec<&str> = f.rel.split('/').collect();
        for i in (1..parts.len()).rev() {
            set.insert(parts[..i].join("/"));
        }
    }
    let mut out: Vec<String> = set.into_iter().collect();
    out.sort_by(|a, b| {
        let ca = a.matches('/').count();
        let cb = b.matches('/').count();
        ca.cmp(&cb).then_with(|| a.cmp(b))
    });
    out
}

/// Reports whether `rel` matches any of the glob patterns. Patterns are
/// matched against the full relative path, its base name, and each path
/// segment (so "node_modules" excludes it at any depth).
pub fn match_any(patterns: &[String], rel: &str, _is_dir: bool) -> bool {
    let base = rel.rsplit('/').next().unwrap_or(rel);
    for p in patterns {
        let p = p.trim();
        if p.is_empty() {
            continue;
        }
        let glob = match globset::GlobBuilder::new(p).literal_separator(true).build() {
            Ok(g) => g,
            Err(_) => continue,
        };
        let m = glob.compile_matcher();
        if m.is_match(rel) || m.is_match(base) {
            return true;
        }
        for seg in rel.split('/') {
            if m.is_match(seg) {
                return true;
            }
        }
    }
    false
}

/// Joins an OpenList base path with a relative path.
pub fn join_openlist(dest: &str, rel: &str) -> String {
    let dest = format!("/{}", dest.trim_matches('/'));
    let rel = rel.trim_matches('/');
    if rel.is_empty() || rel == "." {
        return dest;
    }
    format!("{}/{}", dest, rel)
}

fn total_file_bytes(files: &[SourceFile]) -> i64 {
    files.iter().map(|f| f.size).sum()
}

fn file_base(p: &Path) -> String {
    p.file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| p.to_string_lossy().to_string())
}

fn mtime_unix(m: &Metadata) -> i64 {
    m.modified()
        .ok()
        .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn system_time_to_offset(t: SystemTime) -> Option<OffsetDateTime> {
    match t.duration_since(SystemTime::UNIX_EPOCH) {
        Ok(d) => OffsetDateTime::from_unix_timestamp_nanos(d.as_nanos() as i128).ok(),
        Err(e) => {
            let d = e.duration();
            OffsetDateTime::from_unix_timestamp_nanos(-(d.as_nanos() as i128)).ok()
        }
    }
}

// ---- tests ---------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn join_and_normalize() {
        assert_eq!(join_openlist("/backups", "a/b.txt"), "/backups/a/b.txt");
        assert_eq!(join_openlist("backups/", "/a/"), "/backups/a");
        assert_eq!(join_openlist("/b", ""), "/b");
        assert_eq!(join_openlist("/b", "."), "/b");
        assert_eq!(join_openlist("/", "a"), "//a"); // same as Go: "/" + Trim("/") then + "/a"
    }

    #[test]
    fn needed_dirs_depth_order() {
        let files = vec![
            SourceFile { rel: "a/b/c.txt".into(), abs: PathBuf::new(), size: 1, mtime: 0, unstable: false },
            SourceFile { rel: "a/d.txt".into(), abs: PathBuf::new(), size: 1, mtime: 0, unstable: false },
            SourceFile { rel: "e.txt".into(), abs: PathBuf::new(), size: 1, mtime: 0, unstable: false },
        ];
        assert_eq!(needed_dirs(&files), vec!["a", "a/b"]);
    }

    #[test]
    fn glob_matching_any_depth() {
        let pats = vec!["node_modules".to_string(), "*.tmp".to_string(), "build/*".to_string()];
        assert!(match_any(&pats, "a/node_modules/x.js", false));
        assert!(match_any(&pats, "deep/node_modules", true));
        assert!(match_any(&pats, "a/b.tmp", false));
        assert!(!match_any(&pats, "a/b.txt", false));
        assert!(match_any(&pats, "build/out.js", false));
        assert!(!match_any(&pats, "builds/out.js", false));
        // Blank patterns are ignored.
        assert!(!match_any(&["  ".to_string()], "x", false));
    }

    #[test]
    fn collect_honours_include_exclude_and_skips_symlinks() {
        let root = std::env::temp_dir().join("opback-agent-collect");
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("sub")).unwrap();
        fs::create_dir_all(root.join("node_modules")).unwrap();
        fs::write(root.join("a.txt"), b"a").unwrap();
        fs::write(root.join("b.log"), b"b").unwrap();
        fs::write(root.join("sub/c.txt"), b"c").unwrap();
        fs::write(root.join("node_modules/x.js"), b"x").unwrap();

        let mut opt = opback_types::JobOptions::default();
        opt.include = vec!["*.txt".to_string()];
        let log = |_: &str| {};
        let mut files = collect_files(&root, &opt, &log);
        files.sort_by(|a, b| a.rel.cmp(&b.rel));
        let rels: Vec<&str> = files.iter().map(|f| f.rel.as_str()).collect();
        assert_eq!(rels, vec!["a.txt", "sub/c.txt"]);

        let mut opt2 = opback_types::JobOptions::default();
        opt2.exclude = vec!["node_modules".to_string(), "*.log".to_string()];
        let rels2: HashSet<String> = collect_files(&root, &opt2, &log).into_iter().map(|f| f.rel).collect();
        assert!(rels2.contains("a.txt"));
        assert!(rels2.contains("sub/c.txt"));
        assert!(!rels2.contains("b.log"));
        assert!(!rels2.iter().any(|r| r.starts_with("node_modules")));
    }

    #[test]
    fn stage_copy_preserves_mtime_and_detects_changes() {
        let root = std::env::temp_dir().join("opback-agent-stage");
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let src = root.join("src.txt");
        fs::write(&src, b"hello").unwrap();
        let dst = root.join("dst.txt");
        let cancel = Cancel::new();
        let (meta, changed) = copy_to_staging(&cancel, &src, &dst, true).unwrap();
        assert!(!changed);
        assert_eq!(meta.len(), 5);
        assert_eq!(fs::read(&dst).unwrap(), b"hello");
        let s = fs::metadata(&src).unwrap().modified().unwrap();
        let d = fs::metadata(&dst).unwrap().modified().unwrap();
        assert_eq!(s, d);
    }

    #[test]
    fn cancel_aborts_staging_copy() {
        let root = std::env::temp_dir().join("opback-agent-cancel");
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let src = root.join("big.bin");
        fs::write(&src, vec![7u8; 200_000]).unwrap();
        let dst = root.join("out.bin");
        let cancel = Cancel::new();
        cancel.cancel();
        let err = copy_to_staging(&cancel, &src, &dst, false).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::Interrupted);
    }
}
