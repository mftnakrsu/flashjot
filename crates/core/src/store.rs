//! Notes on disk. Plain Markdown files under one root folder.
//! This module has no Tauri dependency so it can be unit-tested.

use chrono::NaiveDateTime;
use serde::Serialize;
use std::fmt;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

pub const INBOX: &str = "Inbox";
pub const TRASH: &str = ".trash";

#[derive(Debug)]
pub enum StoreError {
    Empty,
    InvalidPath,
    InvalidName,
    /// A name Windows can't use (CON, NUL, COM1…, or one ending in a dot).
    ReservedName,
    NotFound,
    /// The file changed on disk since it was read, e.g. another app saved it.
    Conflict,
    Io(io::Error),
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StoreError::Empty => write!(f, "note is empty"),
            StoreError::InvalidPath => write!(f, "invalid path"),
            StoreError::InvalidName => write!(f, "invalid name"),
            // Matched by the UI (RESERVED_NAME in src/lib/api.ts).
            StoreError::ReservedName => write!(f, "reserved name"),
            StoreError::NotFound => write!(f, "note not found"),
            // Matched by the UI (CONFLICT in src/lib/api.ts).
            StoreError::Conflict => write!(f, "note changed on disk"),
            StoreError::Io(e) => write!(f, "{e}"),
        }
    }
}

impl From<io::Error> for StoreError {
    fn from(e: io::Error) -> Self {
        if e.kind() == io::ErrorKind::NotFound {
            StoreError::NotFound
        } else {
            StoreError::Io(e)
        }
    }
}

#[derive(Debug, Serialize, Clone, PartialEq)]
pub struct NoteMeta {
    /// Path relative to the root, always '/'-separated.
    pub path: String,
    pub title: String,
    pub folder: String,
    /// Modification time, milliseconds since the Unix epoch.
    pub modified: i64,
    /// Start of the text; only read for the Inbox list, where it is shown.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preview: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct Note {
    pub content: String,
    /// Modification time when read; pass it back to `write` to detect changes made elsewhere.
    pub modified: i64,
}

#[derive(Debug, Serialize)]
pub struct Folder {
    pub name: String,
    pub pages: Vec<NoteMeta>,
}

#[derive(Debug, Serialize)]
pub struct Tree {
    pub folders: Vec<Folder>,
    pub root_pages: Vec<NoteMeta>,
}

#[derive(Debug, Serialize)]
pub struct Hit {
    pub path: String,
    pub title: String,
    pub snippet: String,
}

#[derive(Debug, Serialize, PartialEq)]
pub struct Task {
    /// 0-based line in the file; with `text`, identifies the task for `set_task`.
    pub line: usize,
    pub text: String,
}

#[derive(Debug, Serialize)]
pub struct TaskGroup {
    pub path: String,
    pub title: String,
    pub modified: i64,
    pub tasks: Vec<Task>,
}

pub struct Store {
    root: PathBuf,
}

impl Store {
    pub fn new(root: PathBuf) -> Self {
        Store { root }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn ensure(&self) -> io::Result<()> {
        fs::create_dir_all(self.root.join(INBOX))
    }

    pub fn add_inbox(&self, text: &str, now: NaiveDateTime) -> Result<NoteMeta, StoreError> {
        let text = text.trim();
        if text.is_empty() {
            return Err(StoreError::Empty);
        }
        let stem = now.format("%Y-%m-%d-%H%M%S").to_string();
        let path = unique_path(&self.root.join(INBOX), &stem, "-", None);
        atomic_write(&path, &format!("{text}\n"))?;
        self.meta(&path)
    }

    /// Appends one "- [ ] task" line per task to the Tasks page and returns its path. `stored`
    /// is the page remembered in settings; when it is unset or gone, `<root>/<default_title>.md`
    /// is used, and created if it doesn't exist yet.
    pub fn add_tasks(&self, stored: Option<&str>, default_title: &str, tasks: &[String]) -> Result<String, StoreError> {
        if tasks.is_empty() {
            return Err(StoreError::Empty);
        }
        let path = match stored.and_then(|rel| self.existing(rel).ok()) {
            Some(path) => path,
            None => self.resolve(&format!("{}.md", valid_name(default_title)?))?,
        };
        let mut content = match fs::read_to_string(&path) {
            Ok(c) => c,
            Err(e) if e.kind() == io::ErrorKind::NotFound => String::new(),
            Err(e) => return Err(e.into()),
        };
        if !content.is_empty() && !content.ends_with('\n') {
            content.push('\n');
        }
        for task in tasks {
            content.push_str(&format!("- [ ] {task}\n"));
        }
        atomic_write(&path, &content)?;
        Ok(rel_string(&self.root, &path))
    }

    pub fn list_inbox(&self) -> Result<Vec<NoteMeta>, StoreError> {
        let mut items = self.pages_in(&self.root.join(INBOX))?;
        for item in &mut items {
            let content = fs::read_to_string(self.root.join(&item.path))?;
            item.preview = Some(truncate(content.trim(), 200));
        }
        // Newest first by the time in the name; renamed notes fall back to the file time.
        items.sort_by_cached_key(|n| std::cmp::Reverse(inbox_order(n)));
        Ok(items)
    }

    pub fn tree(&self) -> Result<Tree, StoreError> {
        let mut folders = Vec::new();
        let mut dirs = Vec::new();
        collect_dirs(&self.root, &mut dirs)?;
        for dir in dirs {
            let name = rel_string(&self.root, &dir);
            if name == INBOX {
                continue;
            }
            let mut pages = self.pages_in(&dir)?;
            sort_pages(&mut pages);
            folders.push(Folder { name, pages });
        }
        folders.sort_by_key(|f| f.name.to_lowercase());
        let mut root_pages = self.pages_in(&self.root)?;
        sort_pages(&mut root_pages);
        Ok(Tree { folders, root_pages })
    }

    pub fn read(&self, rel: &str) -> Result<Note, StoreError> {
        let path = self.resolve(rel)?;
        // Time first: a change landing in between then looks like a conflict, never the reverse.
        let modified = modified_ms(&path);
        Ok(Note { content: fs::read_to_string(path)?, modified })
    }

    /// With `expected` (the `modified` from `read`), refuses to overwrite a file that
    /// changed on disk since. Returns the new modification time.
    pub fn write(&self, rel: &str, content: &str, expected: Option<i64>) -> Result<i64, StoreError> {
        let path = self.resolve(rel)?;
        if expected.is_some_and(|m| m != modified_ms(&path)) {
            return Err(StoreError::Conflict);
        }
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        atomic_write(&path, content)?;
        Ok(modified_ms(&path))
    }

    pub fn create_folder(&self, name: &str) -> Result<(), StoreError> {
        let dir = self.folder_dir(name)?;
        fs::create_dir_all(dir)?;
        Ok(())
    }

    /// The check `create_page` and `move_to` make on `folder`, without creating anything, so a
    /// caller can tell a refused folder from a refused title or note path.
    pub fn check_folder(&self, folder: &str) -> Result<(), StoreError> {
        self.folder_dir(folder).map(|_| ())
    }

    pub fn create_page(&self, folder: &str, title: &str) -> Result<NoteMeta, StoreError> {
        let dir = self.folder_dir(folder)?;
        let title = valid_name(title)?;
        fs::create_dir_all(&dir)?;
        let path = unique_path(&dir, title, " ", None);
        atomic_write(&path, "")?;
        self.meta(&path)
    }

    pub fn rename(&self, rel: &str, new_title: &str) -> Result<NoteMeta, StoreError> {
        let from = self.existing(rel)?;
        let title = valid_name(new_title)?;
        let dir = from.parent().ok_or(StoreError::InvalidPath)?;
        if from.file_stem().is_some_and(|s| s == title) {
            return self.meta(&from);
        }
        let to = unique_path(dir, title, " ", Some(&from));
        fs::rename(&from, &to)?;
        self.meta(&to)
    }

    pub fn move_to(&self, rel: &str, folder: &str) -> Result<NoteMeta, StoreError> {
        let from = self.existing(rel)?;
        let dir = self.folder_dir(folder)?;
        if from.parent() == Some(&dir) {
            return self.meta(&from);
        }
        fs::create_dir_all(&dir)?;
        let mut stem = from.file_stem().unwrap_or_default().to_string_lossy().into_owned();
        // Quick notes are named by timestamp; once filed they get a readable title.
        let from_inbox = from.parent() == Some(&self.root.join(INBOX)) && dir != self.root.join(INBOX);
        if from_inbox && let Some(title) = title_from_text(&fs::read_to_string(&from)?) {
            stem = title;
        }
        let to = unique_path(&dir, &stem, " ", Some(&from));
        fs::rename(&from, &to)?;
        self.meta(&to)
    }

    pub fn trash(&self, rel: &str) -> Result<String, StoreError> {
        let from = self.existing(rel)?;
        let trash = self.root.join(TRASH);
        fs::create_dir_all(&trash)?;
        let stamp = chrono::Local::now().format("%Y%m%d%H%M%S%3f");
        let stem = from.file_stem().unwrap_or_default().to_string_lossy();
        let to = unique_path(&trash, &format!("{stamp} {stem}"), " ", None);
        fs::rename(&from, &to)?;
        Ok(rel_string(&self.root, &to))
    }

    pub fn restore(&self, trash_rel: &str, original_rel: &str) -> Result<(), StoreError> {
        let from = self.root.join(check_rel(trash_rel, true)?);
        if !from.starts_with(self.root.join(TRASH)) {
            return Err(StoreError::InvalidPath);
        }
        let original = self.resolve(original_rel)?;
        let dir = original.parent().ok_or(StoreError::InvalidPath)?;
        fs::create_dir_all(dir)?;
        let stem = original.file_stem().unwrap_or_default().to_string_lossy().into_owned();
        fs::rename(&from, unique_path(dir, &stem, " ", None))?;
        Ok(())
    }

    /// Number of deleted notes waiting in `.trash`.
    pub fn trash_count(&self) -> Result<usize, StoreError> {
        Ok(self.trash_files()?.len())
    }

    /// Deletes notes in `.trash` for good: all of them, or only those deleted before
    /// `older_than` (local time). Returns how many were removed.
    pub fn empty_trash(&self, older_than: Option<NaiveDateTime>) -> Result<usize, StoreError> {
        let mut removed = 0;
        for path in self.trash_files()? {
            if older_than.is_some_and(|cutoff| deleted_at(&path) >= cutoff) {
                continue;
            }
            fs::remove_file(&path)?;
            removed += 1;
        }
        Ok(removed)
    }

    fn trash_files(&self) -> Result<Vec<PathBuf>, StoreError> {
        let entries = match fs::read_dir(self.root.join(TRASH)) {
            Ok(e) => e,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e.into()),
        };
        // file_type() does not follow symlinks, so a link never deletes what it points to.
        Ok(entries.flatten().filter(|e| e.file_type().is_ok_and(|t| t.is_file())).map(|e| e.path()).collect())
    }

    pub fn search(&self, q: &str) -> Result<Vec<Hit>, StoreError> {
        let needle = fold(q.trim());
        if needle.is_empty() {
            return Ok(Vec::new());
        }
        let mut files = Vec::new();
        collect_md(&self.root, &mut files)?;
        let mut hits: Vec<(i64, Hit)> = Vec::new();
        for path in files {
            let title = path.file_stem().unwrap_or_default().to_string_lossy().into_owned();
            let content = fs::read_to_string(&path).unwrap_or_default();
            let line = content.lines().find(|l| fold(l).contains(&needle));
            if line.is_none() && !fold(&title).contains(&needle) {
                continue;
            }
            let snippet = line
                .or_else(|| content.lines().find(|l| !l.trim().is_empty()))
                .map(|l| truncate(l.trim(), 120))
                .unwrap_or_default();
            hits.push((modified_ms(&path), Hit { path: rel_string(&self.root, &path), title, snippet }));
        }
        hits.sort_by_key(|h| std::cmp::Reverse(h.0));
        Ok(hits.into_iter().take(50).map(|(_, h)| h).collect())
    }

    /// Every page with unchecked tasks: `first` (the Tasks page) first, then newest first.
    pub fn open_tasks(&self, first: Option<&str>) -> Result<Vec<TaskGroup>, StoreError> {
        let mut files = Vec::new();
        collect_md(&self.root, &mut files)?;
        let mut groups = Vec::new();
        for path in files {
            let tasks = open_tasks_in(&fs::read_to_string(&path).unwrap_or_default());
            if tasks.is_empty() {
                continue;
            }
            let meta = self.meta(&path)?;
            groups.push(TaskGroup { path: meta.path, title: meta.title, modified: meta.modified, tasks });
        }
        groups.sort_by_key(|g| (Some(g.path.as_str()) != first, std::cmp::Reverse(g.modified)));
        Ok(groups)
    }

    /// Ticks (`done`) or unticks the task on `line`. Refuses with `Conflict` unless that line is
    /// still the open (or done) task with this `text`, e.g. after the file changed elsewhere.
    pub fn set_task(&self, rel: &str, line: usize, text: &str, done: bool) -> Result<(), StoreError> {
        let path = self.existing(rel)?;
        let content = fs::read_to_string(&path)?;
        // split_inclusive keeps each line's own ending ("\n" or "\r\n").
        let mut lines: Vec<&str> = content.split_inclusive('\n').collect();
        let current = *lines.get(line).ok_or(StoreError::Conflict)?;
        let trimmed = current.trim_start();
        let indent = &current[..current.len() - trimmed.len()];
        let bullet = trimmed.chars().next().filter(|c| matches!(c, '-' | '*' | '+')).ok_or(StoreError::Conflict)?;
        let boxes: &[&str] = if done { &[" [ ] "] } else { &[" [x] ", " [X] "] };
        let rest = boxes.iter().find_map(|b| trimmed[1..].strip_prefix(b)).ok_or(StoreError::Conflict)?;
        if rest.trim() != text {
            return Err(StoreError::Conflict);
        }
        let updated = format!("{indent}{bullet} [{}] {rest}", if done { "x" } else { " " });
        lines[line] = &updated;
        atomic_write(&path, &lines.concat())?;
        Ok(())
    }

    // ---- helpers ----

    /// Resolve a UI-supplied relative `.md` path to an absolute path inside the root.
    fn resolve(&self, rel: &str) -> Result<PathBuf, StoreError> {
        let rel = check_rel(rel, false)?;
        if rel.extension().is_none_or(|e| e != "md") {
            return Err(StoreError::InvalidPath);
        }
        let path = self.root.join(rel);
        self.check_no_escape(&path)?;
        Ok(path)
    }

    fn existing(&self, rel: &str) -> Result<PathBuf, StoreError> {
        let path = self.resolve(rel)?;
        if !path.is_file() {
            return Err(StoreError::NotFound);
        }
        Ok(path)
    }

    /// "" means the root; otherwise a folder path made of valid names.
    fn folder_dir(&self, folder: &str) -> Result<PathBuf, StoreError> {
        let folder = folder.trim().trim_matches('/');
        if folder.is_empty() {
            return Ok(self.root.clone());
        }
        let mut dir = self.root.clone();
        for part in folder.split('/') {
            dir.push(valid_name(part)?);
        }
        if dir == self.root.join(TRASH) {
            return Err(StoreError::InvalidName);
        }
        self.check_no_escape(&dir)?;
        Ok(dir)
    }

    /// Reject paths whose nearest existing ancestor resolves outside the root (symlinks).
    fn check_no_escape(&self, path: &Path) -> Result<(), StoreError> {
        let root = self.root.canonicalize()?;
        let mut probe = path;
        while !probe.exists() {
            probe = probe.parent().ok_or(StoreError::InvalidPath)?;
        }
        if probe.canonicalize()?.starts_with(&root) {
            Ok(())
        } else {
            Err(StoreError::InvalidPath)
        }
    }

    fn pages_in(&self, dir: &Path) -> Result<Vec<NoteMeta>, StoreError> {
        let mut out = Vec::new();
        let entries = match fs::read_dir(dir) {
            Ok(e) => e,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(out),
            Err(e) => return Err(e.into()),
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if is_page(&path) {
                out.push(self.meta(&path)?);
            }
        }
        Ok(out)
    }

    fn meta(&self, path: &Path) -> Result<NoteMeta, StoreError> {
        let rel = rel_string(&self.root, path);
        let folder = match rel.rfind('/') {
            Some(i) => rel[..i].to_string(),
            None => String::new(),
        };
        Ok(NoteMeta {
            title: path.file_stem().unwrap_or_default().to_string_lossy().into_owned(),
            folder,
            modified: modified_ms(path),
            preview: None,
            path: rel,
        })
    }
}

/// Validate a relative path: only normal components, no hidden ones unless `allow_trash`.
fn check_rel(rel: &str, allow_trash: bool) -> Result<PathBuf, StoreError> {
    if rel.is_empty() || rel.starts_with('/') || rel.starts_with('\\') || rel.contains('\\') {
        return Err(StoreError::InvalidPath);
    }
    let mut out = PathBuf::new();
    for (i, part) in rel.split('/').enumerate() {
        let hidden_ok = allow_trash && i == 0 && part == TRASH;
        // ':' is legal in file names on Linux and macOS, so pages named that way must open;
        // on Windows it would name a drive or an alternate data stream.
        if part.is_empty() || part == "." || part == ".." || (cfg!(windows) && part.contains(':')) {
            return Err(StoreError::InvalidPath);
        }
        if part.starts_with('.') && !hidden_ok {
            return Err(StoreError::InvalidPath);
        }
        out.push(part);
    }
    Ok(out)
}

/// A file or folder name typed by the user.
fn valid_name(name: &str) -> Result<&str, StoreError> {
    let name = name.trim();
    let bad = |c: char| matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|') || c.is_control();
    if name.is_empty() || name.starts_with('.') || name.chars().any(bad) || name.len() > 200 {
        return Err(StoreError::InvalidName);
    }
    // Rejected everywhere so notes stay portable when the folder is synced to Windows.
    if is_reserved_on_windows(name) {
        return Err(StoreError::ReservedName);
    }
    Ok(name)
}

/// CON, PRN, AUX, NUL, COM1–9 and LPT1–9, with or without an extension, and names ending
/// in a dot, which Windows silently strips.
fn is_reserved_on_windows(name: &str) -> bool {
    if name.ends_with('.') {
        return true;
    }
    let base = name.split('.').next().unwrap_or(name).trim_end().to_ascii_uppercase();
    match base.as_str() {
        "CON" | "PRN" | "AUX" | "NUL" => true,
        _ => {
            let b = base.as_bytes();
            b.len() == 4 && (base.starts_with("COM") || base.starts_with("LPT")) && (b'1'..=b'9').contains(&b[3])
        }
    }
}

/// Sort key for the Inbox: (creation ms, same-second suffix). Quick notes are named
/// "YYYY-MM-DD-HHMMSS" or "YYYY-MM-DD-HHMMSS-N"; any other name uses the file time.
fn inbox_order(n: &NoteMeta) -> (i64, u32) {
    use chrono::TimeZone;
    let stamp = n.title.get(..17).and_then(|s| NaiveDateTime::parse_from_str(s, "%Y-%m-%d-%H%M%S").ok());
    let suffix = match n.title.get(17..) {
        Some("") => Some(0),
        Some(rest) => rest.strip_prefix('-').and_then(|d| d.parse::<u32>().ok()),
        None => None,
    };
    match (stamp, suffix) {
        (Some(t), Some(k)) => {
            let ms = chrono::Local.from_local_datetime(&t).earliest().map_or(0, |t| t.timestamp_millis());
            (ms, k)
        }
        _ => (n.modified, 0),
    }
}

/// Tasks from quick-box text that starts with "[]" or "[ ]"; `None` when it doesn't, so the
/// text is saved as an Inbox note instead. Every non-empty line becomes one task, without a
/// leading "- [ ]", "[ ]", "[]" (space optional) or "- ".
pub fn parse_tasks(text: &str) -> Option<Vec<String>> {
    // A box marker needs nothing after it ("[]milk" is a task); a bare "-" counts only when a
    // space or the end of the line follows it, so "-5 derece" keeps its minus sign.
    fn strip_box(s: &str) -> Option<&str> {
        ["- [ ]", "[ ]", "[]"].iter().find_map(|m| s.strip_prefix(m))
    }
    fn strip_dash(s: &str) -> Option<&str> {
        s.strip_prefix('-').filter(|r| r.is_empty() || r.starts_with(char::is_whitespace))
    }
    let first = text.trim_start();
    first.strip_prefix("[]").or_else(|| first.strip_prefix("[ ]"))?;
    let tasks = text
        .lines()
        .filter_map(|line| {
            let line = line.trim_start();
            let rest = strip_box(line).or_else(|| strip_dash(line)).unwrap_or(line);
            let rest = rest.trim();
            (!rest.is_empty()).then(|| rest.to_string())
        })
        .collect();
    Some(tasks)
}

/// Unchecked task lines ("- [ ] text", also with * or + and indentation), skipping fenced code.
pub fn open_tasks_in(text: &str) -> Vec<Task> {
    let mut out = Vec::new();
    let mut fence: Option<&str> = None;
    for (line, raw) in text.lines().enumerate() {
        let trimmed = raw.trim_start();
        if let Some(f) = fence {
            if trimmed.starts_with(f) {
                fence = None;
            }
            continue;
        }
        if let Some(f) = ["```", "~~~"].into_iter().find(|f| trimmed.starts_with(f)) {
            fence = Some(f);
            continue;
        }
        if let Some(text) = task_text(trimmed) {
            out.push(Task { line, text: text.to_string() });
        }
    }
    out
}

fn task_text(trimmed: &str) -> Option<&str> {
    let rest = trimmed.strip_prefix(['-', '*', '+'])?.strip_prefix(" [ ] ")?.trim();
    (!rest.is_empty()).then_some(rest)
}

/// A file-name-safe title from the first non-empty line: Markdown markers and characters
/// not allowed in file names are dropped, and it is cut to 60 characters at a word boundary.
fn title_from_text(text: &str) -> Option<String> {
    let line = text.lines().map(str::trim).find(|l| !l.is_empty())?;
    // Drop leading Markdown block markers: "# ", "> ", "- ", "1. ", "[ ]", "[x]".
    let mut rest = line;
    loop {
        let mut next = rest.trim_start_matches(['#', '>', '-', '*', '+', ' ']);
        let digits = next.len() - next.trim_start_matches(|c: char| c.is_ascii_digit()).len();
        if digits > 0 && next[digits..].starts_with(['.', ')']) {
            next = next[digits + 1..].trim_start();
        }
        let next = ["[ ]", "[x]", "[X]"].iter().fold(next, |r, m| r.strip_prefix(m).unwrap_or(r));
        if next == rest {
            break;
        }
        rest = next;
    }
    let cleaned: String = rest
        .chars()
        .map(|c| if c.is_alphanumeric() || matches!(c, ' ' | '\'' | '(' | ')' | '&' | '+' | ',' | '!') { c } else { ' ' })
        .collect();
    let words: Vec<&str> = cleaned.split_whitespace().collect();
    let mut title = String::new();
    for w in words {
        if title.chars().count() + w.chars().count() + 1 > 60 {
            break;
        }
        if !title.is_empty() {
            title.push(' ');
        }
        title.push_str(w);
    }
    let title = title.trim_matches(|c: char| c == ',' || c == ' ').to_string();
    (!title.is_empty()).then_some(title)
}

/// `dir/stem.md`, or `dir/stem{sep}2.md`, `…3.md` if taken. The file being renamed
/// (`from`) does not count as taken, e.g. "idea" → "Idea" on a case-insensitive disk.
fn unique_path(dir: &Path, stem: &str, sep: &str, from: Option<&Path>) -> PathBuf {
    let taken = |p: &Path| p.exists() && !from.is_some_and(|f| same_file(p, f));
    let first = dir.join(format!("{stem}.md"));
    if !taken(&first) {
        return first;
    }
    (2..)
        .map(|n| dir.join(format!("{stem}{sep}{n}.md")))
        .find(|p| !taken(p))
        .expect("unbounded range")
}

#[cfg(unix)]
fn same_file(a: &Path, b: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    match (fs::metadata(a), fs::metadata(b)) {
        (Ok(a), Ok(b)) => a.dev() == b.dev() && a.ino() == b.ino(),
        _ => false,
    }
}

/// Windows resolves a path to the name stored on disk, so equal canonical paths are one file.
#[cfg(not(unix))]
fn same_file(a: &Path, b: &Path) -> bool {
    matches!((a.canonicalize(), b.canonicalize()), (Ok(a), Ok(b)) if a == b)
}

/// Write to a temp file in the same folder, flush to disk, then rename over the target.
pub(crate) fn atomic_write(path: &Path, content: &str) -> io::Result<()> {
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    {
        let mut f = fs::File::create(&tmp)?;
        f.write_all(content.as_bytes())?;
        f.sync_all()?;
    }
    fs::rename(&tmp, path).inspect_err(|_| {
        let _ = fs::remove_file(&tmp);
    })
}

/// When a note in `.trash` was deleted: the "YYYYmmddHHMMSSmmm " stamp `trash()` puts in
/// front of its name, or else its file time.
fn deleted_at(path: &Path) -> NaiveDateTime {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let stamp = name.get(..18).filter(|s| s.ends_with(' ') && s[..17].bytes().all(|b| b.is_ascii_digit()));
    if let Some(t) = stamp.and_then(|s| NaiveDateTime::parse_from_str(&s[..14], "%Y%m%d%H%M%S").ok()) {
        return t;
    }
    let modified = fs::metadata(path).and_then(|m| m.modified()).unwrap_or(std::time::SystemTime::now());
    chrono::DateTime::<chrono::Local>::from(modified).naive_local()
}

fn is_page(path: &Path) -> bool {
    path.is_file()
        && path.extension().is_some_and(|e| e == "md")
        && !path.file_name().unwrap_or_default().to_string_lossy().starts_with('.')
}

fn is_hidden(path: &Path) -> bool {
    path.file_name().unwrap_or_default().to_string_lossy().starts_with('.')
}

fn collect_dirs(dir: &Path, out: &mut Vec<PathBuf>) -> io::Result<()> {
    for entry in fs::read_dir(dir)?.flatten() {
        let path = entry.path();
        // file_type() does not follow symlinks: skips links out of the root and loops.
        let is_dir = entry.file_type().is_ok_and(|t| t.is_dir());
        if is_dir && !is_hidden(&path) {
            out.push(path.clone());
            collect_dirs(&path, out)?;
        }
    }
    Ok(())
}

fn collect_md(dir: &Path, out: &mut Vec<PathBuf>) -> io::Result<()> {
    for entry in fs::read_dir(dir)?.flatten() {
        let path = entry.path();
        // file_type() does not follow symlinks: skips links out of the root and loops.
        let is_dir = entry.file_type().is_ok_and(|t| t.is_dir());
        if is_dir && !is_hidden(&path) {
            collect_md(&path, out)?;
        } else if is_page(&path) {
            out.push(path);
        }
    }
    Ok(())
}

fn sort_pages(pages: &mut [NoteMeta]) {
    pages.sort_by_key(|p| p.title.to_lowercase());
}

fn rel_string(root: &Path, path: &Path) -> String {
    let rel = path.strip_prefix(root).unwrap_or(path);
    rel.components()
        .map(|c| c.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/")
}

/// Modification time in milliseconds since the Unix epoch, as `read` and `write` report it; 0 if unknown.
pub fn modified_ms(path: &Path) -> i64 {
    fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_millis() as i64)
}

/// Lowercase for search, with the Turkish I/İ/ı/i all folded to "i" so either spelling
/// finds the other ("istanbul" finds "İstanbul", "ılık" finds "ILIK").
fn fold(s: &str) -> String {
    s.chars()
        .flat_map(|c| match c {
            'I' | 'İ' | 'ı' => 'i'.to_lowercase(),
            c => c.to_lowercase(),
        })
        .collect()
}

fn truncate(s: &str, max_chars: usize) -> String {
    match s.char_indices().nth(max_chars) {
        Some((i, _)) => format!("{}…", &s[..i]),
        None => s.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::NaiveDate;
    use std::fs;

    fn store() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let s = Store::new(dir.path().to_path_buf());
        s.ensure().unwrap();
        (dir, s)
    }

    fn at(h: u32, m: u32, sec: u32) -> NaiveDateTime {
        NaiveDate::from_ymd_opt(2026, 10, 19).unwrap().and_hms_opt(h, m, sec).unwrap()
    }

    #[test]
    fn add_inbox_writes_timestamped_file() {
        let (_d, s) = store();
        let meta = s.add_inbox("step motor idea", at(14, 32, 5)).unwrap();
        assert_eq!(meta.path, "Inbox/2026-10-19-143205.md");
        assert_eq!(meta.folder, "Inbox");
        assert_eq!(s.read(&meta.path).unwrap().content, "step motor idea\n");
    }

    #[test]
    fn add_inbox_same_second_gets_suffix() {
        let (_d, s) = store();
        s.add_inbox("one", at(14, 32, 5)).unwrap();
        let second = s.add_inbox("two", at(14, 32, 5)).unwrap();
        assert_eq!(second.path, "Inbox/2026-10-19-143205-2.md");
    }

    #[test]
    fn add_inbox_rejects_blank() {
        let (_d, s) = store();
        assert!(matches!(s.add_inbox("  \n\t ", at(1, 2, 3)), Err(StoreError::Empty)));
    }

    #[test]
    fn list_inbox_newest_first_with_preview() {
        let (_d, s) = store();
        s.add_inbox("older", at(10, 0, 0)).unwrap();
        s.add_inbox("newer\nsecond line", at(11, 0, 0)).unwrap();
        let items = s.list_inbox().unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].path, "Inbox/2026-10-19-110000.md");
        assert_eq!(items[0].preview.as_deref(), Some("newer\nsecond line"));
    }

    #[test]
    fn tree_does_not_read_previews() {
        let (_d, s) = store();
        s.write("Ideas/a.md", "body", None).unwrap();
        s.write("b.md", "body", None).unwrap();
        let t = s.tree().unwrap();
        assert_eq!(t.folders[0].pages[0].preview, None);
        assert_eq!(t.root_pages[0].preview, None);
    }

    #[test]
    fn write_is_atomic_and_round_trips() {
        let (d, s) = store();
        s.write("Ideas/a.md", "# A\nbody", None).unwrap();
        assert_eq!(s.read("Ideas/a.md").unwrap().content, "# A\nbody");
        let leftovers: Vec<_> = fs::read_dir(d.path().join("Ideas"))
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty());
    }

    #[test]
    fn write_returns_the_new_mtime_for_the_next_save() {
        let (_d, s) = store();
        let first = s.write("Ideas/a.md", "v1", None).unwrap();
        let note = s.read("Ideas/a.md").unwrap();
        assert_eq!((note.content.as_str(), note.modified), ("v1", first));
        let second = s.write("Ideas/a.md", "v2", Some(first)).unwrap();
        assert_eq!(s.read("Ideas/a.md").unwrap().modified, second);
    }

    #[test]
    fn write_refuses_to_overwrite_a_file_changed_on_disk() {
        let (d, s) = store();
        s.write("Ideas/a.md", "mine", None).unwrap();
        let seen = s.read("Ideas/a.md").unwrap().modified;
        // Another app saves the file a little later.
        let file = d.path().join("Ideas/a.md");
        fs::write(&file, "theirs").unwrap();
        let later = std::time::UNIX_EPOCH + std::time::Duration::from_millis(seen as u64 + 5000);
        fs::File::options().write(true).open(&file).unwrap().set_modified(later).unwrap();
        assert!(matches!(s.write("Ideas/a.md", "mine again", Some(seen)), Err(StoreError::Conflict)));
        assert_eq!(s.read("Ideas/a.md").unwrap().content, "theirs");
    }

    #[test]
    fn rejects_paths_outside_root() {
        let (_d, s) = store();
        assert!(matches!(s.read("../x.md"), Err(StoreError::InvalidPath)));
        assert!(matches!(s.read("/etc/passwd"), Err(StoreError::InvalidPath)));
        assert!(matches!(s.write("a/../../x.md", "x", None), Err(StoreError::InvalidPath)));
        assert!(matches!(s.write("Ideas/notes.txt", "x", None), Err(StoreError::InvalidPath)));
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlink_escape() {
        let (d, s) = store();
        let outside = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(outside.path(), d.path().join("Link")).unwrap();
        assert!(matches!(s.write("Link/evil.md", "x", None), Err(StoreError::InvalidPath)));
        assert!(!outside.path().join("evil.md").exists());
    }

    #[test]
    fn read_missing_is_not_found() {
        let (_d, s) = store();
        assert!(matches!(s.read("nope.md"), Err(StoreError::NotFound)));
    }

    #[test]
    fn create_page_and_duplicate_suffix() {
        let (_d, s) = store();
        let a = s.create_page("Ideas", "Robot arm").unwrap();
        assert_eq!(a.path, "Ideas/Robot arm.md");
        assert_eq!(a.title, "Robot arm");
        let b = s.create_page("Ideas", "Robot arm").unwrap();
        assert_eq!(b.path, "Ideas/Robot arm 2.md");
        let root = s.create_page("", "Top").unwrap();
        assert_eq!(root.path, "Top.md");
        assert_eq!(root.folder, "");
    }

    #[test]
    fn create_page_rejects_bad_titles() {
        let (_d, s) = store();
        assert!(matches!(s.create_page("Ideas", "a/b"), Err(StoreError::InvalidName)));
        assert!(matches!(s.create_page("Ideas", "a\\b"), Err(StoreError::InvalidName)));
        assert!(matches!(s.create_page("Ideas", "  "), Err(StoreError::InvalidName)));
        assert!(matches!(s.create_page("Ideas", ".hidden"), Err(StoreError::InvalidName)));
        assert!(matches!(s.create_page("../up", "x"), Err(StoreError::InvalidName)));
    }

    #[test]
    fn check_folder_validates_without_creating_anything() {
        let (d, s) = store();
        assert!(s.check_folder("").is_ok());
        assert!(s.check_folder("Ideas/Sub").is_ok());
        assert!(matches!(s.check_folder("../up"), Err(StoreError::InvalidName)));
        assert!(matches!(s.check_folder(TRASH), Err(StoreError::InvalidName)));
        assert!(matches!(s.check_folder("con"), Err(StoreError::ReservedName)));
        assert!(!d.path().join("Ideas").exists());
    }

    #[test]
    fn tree_sorted_and_filtered() {
        let (d, s) = store();
        s.create_page("Work", "Meeting").unwrap();
        s.create_page("Ideas", "b").unwrap();
        s.create_page("Ideas", "A").unwrap();
        s.create_page("", "Loose").unwrap();
        s.create_folder("Empty").unwrap();
        s.add_inbox("x", at(1, 1, 1)).unwrap();
        fs::write(d.path().join("Ideas/readme.txt"), "x").unwrap();
        fs::create_dir_all(d.path().join(".trash")).unwrap();
        fs::create_dir_all(d.path().join(".git")).unwrap();
        let t = s.tree().unwrap();
        let names: Vec<_> = t.folders.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(names, ["Empty", "Ideas", "Work"]);
        let ideas: Vec<_> = t.folders[1].pages.iter().map(|p| p.title.as_str()).collect();
        assert_eq!(ideas, ["A", "b"]);
        assert_eq!(t.root_pages.len(), 1);
        assert_eq!(t.root_pages[0].title, "Loose");
    }

    #[test]
    fn rename_and_move() {
        let (_d, s) = store();
        let p = s.create_page("Ideas", "Old").unwrap();
        s.write(&p.path, "body", None).unwrap();
        let r = s.rename(&p.path, "New").unwrap();
        assert_eq!(r.path, "Ideas/New.md");
        assert_eq!(s.read("Ideas/New.md").unwrap().content, "body");
        s.create_page("Work", "New").unwrap();
        let m = s.move_to(&r.path, "Work").unwrap();
        assert_eq!(m.path, "Work/New 2.md");
        assert!(matches!(s.read("Ideas/New.md"), Err(StoreError::NotFound)));
    }

    #[test]
    fn move_into_current_folder_is_a_no_op() {
        let (_d, s) = store();
        let p = s.create_page("Ideas", "Same").unwrap();
        assert_eq!(s.move_to(&p.path, "Ideas").unwrap().path, "Ideas/Same.md");
        let r = s.create_page("", "Top").unwrap();
        assert_eq!(s.move_to(&r.path, "").unwrap().path, "Top.md");
        let n = s.add_inbox("idea", at(9, 0, 0)).unwrap();
        assert_eq!(s.move_to(&n.path, "Inbox").unwrap().path, n.path);
    }

    /// A hard link stands in for a case-insensitive file system, where "Idea.md" already
    /// "exists" as the very file being renamed. On a case-insensitive disk (macOS) the link
    /// fails with AlreadyExists because that is already the case under test.
    #[cfg(unix)]
    #[test]
    fn rename_onto_the_same_file_does_not_add_suffix() {
        let (d, s) = store();
        let p = s.create_page("Ideas", "idea").unwrap();
        match fs::hard_link(d.path().join("Ideas/idea.md"), d.path().join("Ideas/Idea.md")) {
            Err(e) if e.kind() != io::ErrorKind::AlreadyExists => panic!("{e}"),
            _ => {}
        }
        assert_eq!(s.rename(&p.path, "Idea").unwrap().path, "Ideas/Idea.md");
        assert!(!d.path().join("Ideas/Idea 2.md").exists());
    }

    #[test]
    fn move_inbox_note_into_new_folder() {
        let (_d, s) = store();
        let n = s.add_inbox("idea", at(9, 0, 0)).unwrap();
        let m = s.move_to(&n.path, "Ideas").unwrap();
        assert_eq!(m.path, "Ideas/idea.md");
        assert!(s.list_inbox().unwrap().is_empty());
    }

    #[test]
    fn moving_inbox_note_titles_it_from_first_line() {
        let (_d, s) = store();
        let n = s.add_inbox("- [ ] Use a *step* motor: base/arm?\nmore", at(9, 0, 0)).unwrap();
        let m = s.move_to(&n.path, "Ideas").unwrap();
        assert_eq!(m.path, "Ideas/Use a step motor base arm.md");
        let long = "word ".repeat(30);
        let n = s.add_inbox(&long, at(9, 0, 1)).unwrap();
        let m = s.move_to(&n.path, "Ideas").unwrap();
        assert!(m.title.chars().count() <= 60, "{}", m.title);
        assert!(!m.title.ends_with(' '));
        let n = s.add_inbox("### ***", at(9, 0, 2)).unwrap();
        let m = s.move_to(&n.path, "Ideas").unwrap();
        assert_eq!(m.title, "2026-10-19-090002");
    }

    #[test]
    fn title_from_text_cases() {
        assert_eq!(title_from_text("# Robot arm\nbody"), Some("Robot arm".into()));
        assert_eq!(title_from_text("\n\n  > quoted: idea  "), Some("quoted idea".into()));
        assert_eq!(title_from_text(".hidden"), Some("hidden".into()));
        assert_eq!(title_from_text("   "), None);
        assert_eq!(title_from_text("3D printer idea"), Some("3D printer idea".into()));
        assert_eq!(title_from_text("2. second step"), Some("second step".into()));
    }

    #[test]
    fn trash_and_restore() {
        let (_d, s) = store();
        let p = s.create_page("Ideas", "Gone").unwrap();
        let t = s.trash(&p.path).unwrap();
        assert!(t.starts_with(".trash/"));
        assert!(matches!(s.read(&p.path), Err(StoreError::NotFound)));
        s.restore(&t, &p.path).unwrap();
        assert!(s.read(&p.path).is_ok());
    }

    #[test]
    fn search_case_insensitive_with_snippet() {
        let (_d, s) = store();
        s.write("Ideas/Robot.md", "# Robot\nuse a Step Motor here", None).unwrap();
        s.write("Work/Other.md", "nothing", None).unwrap();
        s.add_inbox("step by step", at(2, 0, 0)).unwrap();
        let hits = s.search("STEP").unwrap();
        assert_eq!(hits.len(), 2);
        let robot = hits.iter().find(|h| h.title == "Robot").unwrap();
        assert!(robot.snippet.contains("Step Motor"));
    }

    #[test]
    fn search_ignores_turkish_dotted_and_dotless_i() {
        let (_d, s) = store();
        s.write("Trips/İstanbul.md", "ILIK bir gün", None).unwrap();
        s.write("Work/Plan.md", "Ship it", None).unwrap();
        let titles = |q: &str| s.search(q).unwrap().into_iter().map(|h| h.title).collect::<Vec<_>>();
        assert_eq!(titles("istanbul"), ["İstanbul"]);
        assert_eq!(titles("İSTANBUL"), ["İstanbul"]);
        assert_eq!(titles("ılık"), ["İstanbul"]);
        assert_eq!(titles("ilik"), ["İstanbul"]);
        assert_eq!(titles("SHIP"), ["Plan"]);
    }

    #[test]
    fn search_matches_title_and_limits() {
        let (_d, s) = store();
        for i in 0..60 {
            s.write(&format!("Many/n{i}.md"), "needle", None).unwrap();
        }
        s.write("Ideas/Needle title.md", "", None).unwrap();
        let hits = s.search("needle").unwrap();
        assert_eq!(hits.len(), 50);
        assert!(s.search("title").unwrap().iter().any(|h| h.title == "Needle title"));
        assert!(s.search("  ").unwrap().is_empty());
    }

    #[test]
    fn parse_tasks_needs_the_prefix() {
        assert_eq!(parse_tasks("milk"), None);
        assert_eq!(parse_tasks("[x] milk"), None);
        assert_eq!(parse_tasks("[]milk"), Some(vec!["milk".to_string()]));
        assert_eq!(parse_tasks("[ ]milk"), Some(vec!["milk".to_string()]));
        assert_eq!(parse_tasks("[] milk"), Some(vec!["milk".to_string()]));
        assert_eq!(parse_tasks("  [ ] milk  "), Some(vec!["milk".to_string()]));
        assert_eq!(parse_tasks("[]"), Some(vec![]));
    }

    #[test]
    fn parse_tasks_makes_one_task_per_line() {
        let got = parse_tasks("[] süt al\n\nekmek\n- [ ] Ali'yi ara\n- yumurta\n[] -5 derece").unwrap();
        assert_eq!(got, ["süt al", "ekmek", "Ali'yi ara", "yumurta", "-5 derece"]);
    }

    #[test]
    fn parse_tasks_takes_stacked_boxes_without_spaces() {
        let got = parse_tasks("[]kalman + lstm \n[]kalman+gru\n[]kalman + attention\n[]kalman + rl").unwrap();
        assert_eq!(got, ["kalman + lstm", "kalman+gru", "kalman + attention", "kalman + rl"]);
    }

    #[test]
    fn add_tasks_creates_the_page_then_appends() {
        let (d, s) = store();
        let p = s.add_tasks(None, "Görevler", &["süt".into()]).unwrap();
        assert_eq!(p, "Görevler.md");
        let p2 = s.add_tasks(Some(p.as_str()), "Tasks", &["ekmek".into(), "çay".into()]).unwrap();
        assert_eq!(p2, "Görevler.md", "the stored page wins over the title of the new language");
        assert_eq!(fs::read_to_string(d.path().join("Görevler.md")).unwrap(), "- [ ] süt\n- [ ] ekmek\n- [ ] çay\n");
        assert!(!d.path().join("Tasks.md").exists());
    }

    #[test]
    fn add_tasks_reuses_a_users_page_and_adds_a_missing_newline() {
        let (d, s) = store();
        fs::write(d.path().join("Tasks.md"), "# My tasks\n- [x] done").unwrap();
        let p = s.add_tasks(None, "Tasks", &["new".into()]).unwrap();
        assert_eq!(p, "Tasks.md");
        assert_eq!(fs::read_to_string(d.path().join("Tasks.md")).unwrap(), "# My tasks\n- [x] done\n- [ ] new\n");
    }

    #[test]
    fn add_tasks_falls_back_when_the_stored_page_is_gone() {
        let (d, s) = store();
        let p = s.add_tasks(Some("Old/Gone.md"), "Tasks", &["a".into()]).unwrap();
        assert_eq!(p, "Tasks.md");
        assert!(d.path().join("Tasks.md").is_file());
    }

    #[test]
    fn add_tasks_rejects_an_empty_list() {
        let (_d, s) = store();
        assert!(matches!(s.add_tasks(None, "Tasks", &[]), Err(StoreError::Empty)));
    }

    /// The default Tasks page gets the same symlink check as every other path.
    #[cfg(unix)]
    #[test]
    fn add_tasks_refuses_a_default_page_linked_outside_the_root() {
        let (d, s) = store();
        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("Tasks.md"), "theirs\n").unwrap();
        std::os::unix::fs::symlink(outside.path().join("Tasks.md"), d.path().join("Tasks.md")).unwrap();
        assert!(matches!(s.add_tasks(None, "Tasks", &["a".into()]), Err(StoreError::InvalidPath)));
        assert_eq!(fs::read_to_string(outside.path().join("Tasks.md")).unwrap(), "theirs\n");
    }

    #[test]
    fn open_tasks_in_finds_unchecked_tasks_outside_code() {
        let text = "# T\n- [ ] one\n  * [ ] nested\n+ [ ] plus\n- [x] done\n- [X] done too\n```\n- [ ] in code\n```\n~~~\n- [ ] tilde code\n~~~\n- [ ]   \n-[ ] no space\n- [ ] last";
        let tasks = open_tasks_in(text);
        let got: Vec<(usize, &str)> = tasks.iter().map(|t| (t.line, t.text.as_str())).collect();
        assert_eq!(got, [(1, "one"), (2, "nested"), (3, "plus"), (14, "last")]);
    }

    #[test]
    fn open_tasks_groups_by_page_with_the_tasks_page_first() {
        let (d, s) = store();
        fs::create_dir_all(d.path().join("Work")).unwrap();
        fs::write(d.path().join("Work/Plan.md"), "- [ ] ship\n").unwrap();
        fs::write(d.path().join("Tasks.md"), "- [ ] milk\n- [x] bread\n").unwrap();
        fs::write(d.path().join("Notes.md"), "no tasks here\n").unwrap();
        fs::create_dir_all(d.path().join(".trash")).unwrap();
        fs::write(d.path().join(".trash/Old.md"), "- [ ] deleted\n").unwrap();
        let groups = s.open_tasks(Some("Tasks.md")).unwrap();
        let paths: Vec<&str> = groups.iter().map(|g| g.path.as_str()).collect();
        assert_eq!(paths, ["Tasks.md", "Work/Plan.md"]);
        assert_eq!(groups[0].tasks, [Task { line: 0, text: "milk".into() }]);
        assert_eq!(groups[1].title, "Plan");
    }

    #[test]
    fn set_task_ticks_and_unticks_the_right_line() {
        let (d, s) = store();
        let p = d.path().join("Tasks.md");
        fs::write(&p, "- [ ] a\r\n  - [ ] b\n- [ ] c").unwrap();
        s.set_task("Tasks.md", 1, "b", true).unwrap();
        assert_eq!(fs::read_to_string(&p).unwrap(), "- [ ] a\r\n  - [x] b\n- [ ] c");
        s.set_task("Tasks.md", 1, "b", false).unwrap();
        s.set_task("Tasks.md", 2, "c", true).unwrap();
        assert_eq!(fs::read_to_string(&p).unwrap(), "- [ ] a\r\n  - [ ] b\n- [x] c");
    }

    #[test]
    fn set_task_refuses_when_the_line_changed() {
        let (d, s) = store();
        fs::write(d.path().join("Tasks.md"), "- [ ] a\n- [ ] b\n").unwrap();
        assert!(matches!(s.set_task("Tasks.md", 0, "b", true), Err(StoreError::Conflict)));
        assert!(matches!(s.set_task("Tasks.md", 9, "a", true), Err(StoreError::Conflict)));
        assert!(matches!(s.set_task("Tasks.md", 0, "a", false), Err(StoreError::Conflict)), "already open");
        assert!(matches!(s.set_task("../x.md", 0, "a", true), Err(StoreError::InvalidPath)));
    }

    #[test]
    fn list_inbox_keeps_renamed_notes_in_time_order() {
        let (d, s) = store();
        let a = s.add_inbox("first", at(10, 0, 0)).unwrap();
        s.add_inbox("second", at(11, 0, 0)).unwrap();
        s.add_inbox("third", at(12, 0, 0)).unwrap();
        // A renamed note keeps no timestamp in its name, so its file time decides.
        s.rename(&a.path, "Zebra").unwrap();
        let old = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1);
        fs::File::options().write(true).open(d.path().join("Inbox/Zebra.md")).unwrap().set_modified(old).unwrap();
        let titles: Vec<_> = s.list_inbox().unwrap().into_iter().map(|n| n.title).collect();
        assert_eq!(titles, ["2026-10-19-120000", "2026-10-19-110000", "Zebra"]);
    }

    #[test]
    fn list_inbox_orders_same_second_suffixes_numerically() {
        let (_d, s) = store();
        for _ in 0..11 {
            s.add_inbox("x", at(10, 0, 0)).unwrap();
        }
        let items = s.list_inbox().unwrap();
        assert_eq!(items[0].title, "2026-10-19-100000-11");
        assert_eq!(items[1].title, "2026-10-19-100000-10");
        assert_eq!(items[10].title, "2026-10-19-100000");
    }

    #[cfg(unix)]
    #[test]
    fn pages_with_a_colon_open_on_unix() {
        let (d, s) = store();
        fs::write(d.path().join("Meeting 10:30.md"), "agenda\n").unwrap();
        let tree = s.tree().unwrap();
        let page = tree.root_pages.iter().find(|p| p.title == "Meeting 10:30").expect("listed");
        assert_eq!(s.read(&page.path).unwrap().content, "agenda\n");
    }

    #[test]
    fn rejects_windows_reserved_names() {
        let (_d, s) = store();
        for name in ["CON", "nul", "Com1", "lpt9", "aux.txt", "PRN ", "name."] {
            assert!(matches!(s.create_page("", name), Err(StoreError::ReservedName)), "{name}");
        }
        assert!(s.create_page("", "Console").is_ok());
        assert!(s.create_page("", "COM10").is_ok());
        assert!(matches!(s.create_folder("con"), Err(StoreError::ReservedName)));
    }

    #[test]
    fn empty_trash_removes_everything_and_counts() {
        let (d, s) = store();
        assert_eq!(s.trash_count().unwrap(), 0);
        assert_eq!(s.empty_trash(None).unwrap(), 0, "no .trash folder yet");
        for name in ["A", "B"] {
            let p = s.create_page("", name).unwrap();
            s.trash(&p.path).unwrap();
        }
        assert_eq!(s.trash_count().unwrap(), 2);
        assert_eq!(s.empty_trash(None).unwrap(), 2);
        assert_eq!(s.trash_count().unwrap(), 0);
        assert!(d.path().join(TRASH).is_dir(), "folder itself stays");
    }

    #[test]
    fn empty_trash_older_than_uses_the_deletion_time_in_the_name() {
        let (d, s) = store();
        let trash = d.path().join(TRASH);
        fs::create_dir_all(&trash).unwrap();
        fs::write(trash.join("20260901120000000 Old.md"), "x").unwrap();
        fs::write(trash.join("20261015120000000 New.md"), "x").unwrap();
        // No stamp in the name: the file time (now) decides, so it is kept.
        fs::write(trash.join("Odd.md"), "x").unwrap();
        let cutoff = NaiveDateTime::parse_from_str("2026-10-01 00:00:00", "%Y-%m-%d %H:%M:%S").unwrap();
        assert_eq!(s.empty_trash(Some(cutoff)).unwrap(), 1);
        assert!(!trash.join("20260901120000000 Old.md").exists());
        assert!(trash.join("20261015120000000 New.md").exists());
        assert!(trash.join("Odd.md").exists());
    }
}
