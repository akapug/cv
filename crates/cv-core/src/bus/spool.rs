//! The operations a place has promised to deliver, on disk in the order it took them.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde_json::Value;

use super::wire::{Frame, Kept};
use super::{Request, PROTOCOL};

const MAX_BYTES: u64 = 64 << 20;

/// The file in `bus`. Its name has the protocol in it: a cv that speaks another one would read the lines by
/// other rules, and cannot be trusted to leave alone what it opens.
pub(super) fn file(bus: &Path) -> PathBuf {
    named(bus, PROTOCOL)
}

fn named(bus: &Path, protocol: u32) -> PathBuf {
    bus.join(format!("spool-{protocol}.jsonl"))
}

/// What an earlier cv may have left. Up to 2 every protocol had the first name.
fn earlier_files(bus: &Path) -> impl Iterator<Item = PathBuf> + '_ {
    std::iter::once(bus.join("spool.jsonl")).chain((2..PROTOCOL).map(|protocol| named(bus, protocol)))
}

/// The file is appended to, and written anew without what was delivered once nothing more can go to
/// the hub at hand. After a crash the delivered part is sent again, and the hub knows each operation by
/// its `op_id`.
///
/// Each operation is for the one database its agent joined. One that cannot be delivered there now, for
/// whatever reason, stays: somebody was told that it is kept.
pub(super) struct Spool {
    path: PathBuf,
    file: File,
    len: u64,
    /// Stable slots until the file is rewritten. A delivery leaves a hole.
    waiting: Vec<Option<Entry>>,
    delivered: usize,
    /// Count copies because legacy files can repeat an ID, even across hubs.
    op_ids: HashMap<String, usize>,
    /// Built once per link, in file order. Only its front can be in flight.
    db: Option<String>,
    eligible: VecDeque<usize>,
    /// `file` has the name `path` by a rename that a power cut may still undo.
    unsettled: bool,
    /// Makes the names in a file's directory last. A test has it fail.
    pub(super) sync_dir: fn(&Path) -> io::Result<()>,
}

struct Entry {
    /// As it was written, whichever cv wrote it.
    line: Vec<u8>,
    /// Or why this cv cannot send it.
    request: Result<Request, String>,
    /// The hub at hand would not have it, and there was no inbox to return it to.
    refused: Option<String>,
}

#[cfg(test)]
thread_local! {
    pub(super) static INSPECTED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

impl Entry {
    fn read(line: &[u8]) -> Self {
        let v = serde_json::from_slice::<Value>(line)
            .ok()
            .and_then(|value| value.get("v")?.as_u64());
        let request = match (v, Frame::decode(line)) {
            (Some(v), _) if v != u64::from(PROTOCOL) => {
                Err(format!("it is of protocol {v}, and this cv speaks {PROTOCOL}"))
            }
            (_, Ok(Frame::Request(request))) => Ok(request),
            (_, Ok(_)) => Err("it is not an operation".into()),
            (_, Err(unread)) => Err(unread.reason),
        };
        Self {
            line: line.to_vec(),
            request,
            refused: None,
        }
    }

    fn eligible(&self, db: &str) -> bool {
        #[cfg(test)]
        INSPECTED.set(INSPECTED.get() + 1);
        self.refused.is_none()
            && self
                .request
                .as_ref()
                .is_ok_and(|r| r.op.actor().is_some_and(|actor| actor.db == db))
    }

    /// Why it cannot go to `db`; `None` if it can.
    fn obstacle(&self, db: Option<&str>) -> Option<String> {
        let request = match &self.request {
            Ok(request) => request,
            Err(why) => return Some(why.clone()),
        };
        let its = request.op.actor().map(|actor| actor.db.as_str());
        match db {
            Some(db) if its != Some(db) => Some("it was said to another hub".into()),
            _ => self.refused.clone(),
        }
    }
}

impl Spool {
    /// The spool in `bus`, with what an earlier cv kept there.
    pub(super) fn open(bus: &Path) -> Result<Self> {
        let path = file(bus);
        for earlier in earlier_files(bus) {
            carry_over(&earlier, &path).with_context(|| format!("the spool {}", earlier.display()))?;
        }
        Self::read(&path).with_context(|| format!("the spool {}", path.display()))
    }

    fn read(path: &Path) -> Result<Self> {
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(path)?;
        sync_dir(path)?;
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        let whole = whole_lines(&bytes);
        let waiting: Vec<_> = whole
            .split_inclusive(|b| *b == b'\n')
            .map(|line| Some(Entry::read(line)))
            .collect();
        let mut op_ids = HashMap::new();
        for entry in waiting.iter().flatten() {
            if let Ok(request) = &entry.request {
                *op_ids.entry(request.op_id.clone()).or_default() += 1;
            }
        }
        Ok(Self {
            path: path.to_owned(),
            file,
            len: whole.len() as u64,
            waiting,
            op_ids,
            delivered: 0,
            db: None,
            eligible: VecDeque::new(),
            unsettled: false,
            sync_dir,
        })
    }

    /// Keep `request` for good before returning. One already kept is not kept twice.
    pub(super) fn keep(&mut self, mut request: Request) -> io::Result<()> {
        self.settle()?;
        if self.op_ids.contains_key(&request.op_id) {
            return Ok(());
        }
        request.spooled = true;
        let line = Frame::Request(request.clone()).encode().map_err(io::Error::other)?;
        let end = self.len + line.len() as u64;
        if end > MAX_BYTES {
            return Err(io::Error::other(format!("{MAX_BYTES} bytes are waiting already")));
        }
        let written = self
            .file
            .set_len(self.len)
            .and_then(|()| self.file.write_all_at(&line, self.len))
            .and_then(|()| self.file.sync_data());
        if let Err(error) = written {
            // The agent is told it failed, so a restart must not find it.
            self.file.set_len(self.len)?;
            return Err(error);
        }
        self.len = end;
        self.op_ids.insert(request.op_id.clone(), 1);
        let entry = Entry {
            line,
            request: Ok(request),
            refused: None,
        };
        if self.db.as_deref().is_some_and(|db| entry.eligible(db)) {
            self.eligible.push_back(self.waiting.len());
        }
        self.waiting.push(Some(entry));
        Ok(())
    }

    /// The first operation that can go to this hub. Repeated ticks only peek.
    pub(super) fn next(&mut self, db: &str) -> Option<&Request> {
        if self.db.as_deref() != Some(db) {
            self.db = Some(db.to_owned());
            self.eligible.clear();
            for (at, slot) in self.waiting.iter().enumerate() {
                if slot.as_ref().is_some_and(|entry| entry.eligible(db)) {
                    self.eligible.push_back(at);
                }
            }
        }
        self.waiting[*self.eligible.front()?].as_ref()?.request.as_ref().ok()
    }

    pub(super) fn len(&self) -> usize {
        self.waiting.len() - self.delivered
    }

    /// What cannot go to `db`.
    pub(super) fn kept(&self, db: Option<&str>) -> impl Iterator<Item = Kept> + '_ {
        let db = db.map(str::to_owned);
        self.waiting.iter().flatten().filter_map(move |entry| {
            let why = entry.obstacle(db.as_deref())?;
            let request = entry.request.as_ref().ok();
            let said = request.and_then(|request| request.op.said());
            Some(Kept {
                who: said.map(|(actor, _)| actor.into()),
                said_at: request.and_then(|request| request.said_at),
                text: match said {
                    Some((_, text)) => text.chars().take(200).collect(),
                    None => String::from_utf8_lossy(&entry.line).chars().take(200).collect(),
                },
                why,
            })
        })
    }

    /// A new link: what the hub refused before may be welcome now.
    pub(super) fn try_again(&mut self) {
        self.db = None;
        self.eligible.clear();
        self.waiting.iter_mut().flatten().for_each(|entry| entry.refused = None);
    }

    fn answered(&mut self, op_id: &str, db: &str) -> io::Result<usize> {
        if self.next(db).is_none_or(|request| request.op_id != op_id) {
            return Err(io::Error::other("answer does not match the pending spool operation"));
        }
        Ok(self.eligible.pop_front().expect("checked front"))
    }

    /// `op_id` has the answer of the hub that has `db`.
    pub(super) fn delivered(&mut self, op_id: &str, db: &str) -> io::Result<()> {
        let at = self.answered(op_id, db)?;
        self.waiting[at] = None;
        self.delivered += 1;
        let count = self.op_ids.get_mut(op_id).expect("indexed operation");
        *count -= 1;
        if *count == 0 {
            self.op_ids.remove(op_id);
        }
        self.tidy()
    }

    /// The hub that has `db` refused `op_id`, and nobody there can be told.
    pub(super) fn refused(&mut self, op_id: &str, db: &str, why: String) -> io::Result<()> {
        let at = self.answered(op_id, db)?;
        self.waiting[at].as_mut().expect("pending entry").refused = Some(why);
        self.tidy()
    }

    /// Take what was delivered out of the file, once, when nothing more can go to `db`.
    fn tidy(&mut self) -> io::Result<()> {
        if self.delivered == 0 || !self.eligible.is_empty() {
            return Ok(());
        }
        if self.len() == 0 {
            self.file.set_len(0)?;
            self.len = 0;
        } else {
            let lines: Vec<u8> = self
                .waiting
                .iter()
                .flatten()
                .flat_map(|entry| &entry.line)
                .copied()
                .collect();
            // From the rename on this is the file, whatever fails after it.
            self.file = replace(&self.path, &lines)?;
            self.len = lines.len() as u64;
            self.unsettled = true;
        }
        self.waiting.retain(Option::is_some);
        self.delivered = 0;
        self.settle()
    }

    /// Until this succeeds a restart may find the file from before the rename, so nothing is promised.
    fn settle(&mut self) -> io::Result<()> {
        if self.unsettled {
            (self.sync_dir)(&self.path)?;
            self.unsettled = false;
        }
        Ok(())
    }
}

/// A line without its end was being written when the place died, and was promised to nobody.
fn whole_lines(bytes: &[u8]) -> &[u8] {
    &bytes[..bytes.iter().rposition(|b| *b == b'\n').map_or(0, |at| at + 1)]
}

/// Put the lines of `earlier` behind those of `path`, and take that file away. Cut short, the next start
/// does it again, and a line that is there already is not taken twice.
fn carry_over(earlier: &Path, path: &Path) -> io::Result<()> {
    let read = |path: &Path| match std::fs::read(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        read => read.map(Some),
    };
    let Some(theirs) = read(earlier)? else { return Ok(()) };
    let ours = read(path)?.unwrap_or_default();
    let ours = whole_lines(&ours);
    let there: HashSet<&[u8]> = ours.split_inclusive(|b| *b == b'\n').collect();
    let mut lines = ours.to_vec();
    for line in whole_lines(&theirs).split_inclusive(|b| *b == b'\n') {
        if !there.contains(line) {
            lines.extend(line);
        }
    }
    replace(path, &lines)?;
    sync_dir(path)?;
    std::fs::remove_file(earlier)?;
    sync_dir(path)
}

/// Give `path` this content, whole or not at all. The name lasts once its directory is synced.
fn replace(path: &Path, lines: &[u8]) -> io::Result<File> {
    let new = path.with_extension("new");
    let _ = std::fs::remove_file(&new);
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&new)?;
    file.write_all(lines)?;
    file.sync_all()?;
    std::fs::rename(&new, path)?;
    Ok(file)
}

fn sync_dir(path: &Path) -> io::Result<()> {
    match path.parent() {
        Some(dir) => File::open(dir)?.sync_all(),
        None => Ok(()),
    }
}
