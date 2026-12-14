//! Disk-backed result storage: the persistent tier under the
//! in-memory result cache.
//!
//! Entries live one per file under a configured directory,
//! named by the SHA-256 of their cache key (keys contain
//! slashes and cannot be paths). A file is a small text header
//! (format, quality, and the original key, so purge-by-path
//! works after a restart) followed by the raw image bytes.
//! Writes go to a temporary file that is renamed into place,
//! so a process crash can leave an orphan temp file but never
//! a partial entry. Nothing is synced to disk first, so a
//! power loss or kernel crash can truncate an entry; the
//! header's length and MAC checks then fail it. A file that
//! fails to parse is a miss, is deleted, and is overwritten
//! by the next store. The byte budget evicts least recently
//! used entries, with recency tracked in memory and re-seeded
//! from file times by the boot scan. Each entry is charged its
//! file in whole blocks of its volume, with an allowance for
//! its inode (issue #777), and the record the in-memory index
//! keeps for it, so the budget bounds what the volume holds and
//! the index's memory. On a volume that runs out of room first,
//! as one of small renders runs out of inodes, a write that
//! finds no room evicts the oldest entries until it fits, so the
//! store holds what the volume holds, unless the deletes free
//! nothing it can use, when writes stop evicting after three
//! such writes. A boot on a full volume deletes the oldest
//! entries until it can write.
//!
//! The index is the authority on an entry's cache groups
//! (issue #572). A group learned on a hit goes into the index
//! at once, with no file I/O, and a background drain writes it
//! into the entry file later. Purges remove index records at
//! once and the drain deletes their files. Only one writer or
//! deleter works on an entry file at a time: it holds the
//! key's claim.
//!
//! The server opens the store with [`DiskStore::start`] (issue
//! #708): the directory check and the boot scan, which reads
//! every entry file's header (issue #803), run on a thread of
//! their own, so a slow or hung disk does not keep the server
//! from listening. Until the scan ends, an entry it has not
//! indexed is a miss, writes land and evict as always, and the
//! purges sent meanwhile are applied to the files it indexes
//! (see [`ScanState`]).

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};

use hmac::{Hmac, KeyInit, Mac};
use sha2::{Digest, Sha256};

use crate::cache::{CachedImage, PurgeCutoff, PurgeTarget, Tombstone, WriteStamp};
use crate::url::ImageFormat;

type HmacSha256 = Hmac<Sha256>;

/// An index record (issue #572).
#[derive(Debug)]
struct Record {
    /// The entry's file stem.
    stem: String,
    /// The length of the file as last written.
    file_bytes: usize,
    /// What the entry is charged (see [`entry_charge`]).
    charge: usize,
    /// The entry's cache groups: every group the entry has
    /// been served under since it was indexed. Purges match
    /// on these. The file may lack some until the drain
    /// writes them.
    groups: Vec<String>,
    /// The copy's write stamp, for the purge checks a learn
    /// runs.
    written: Option<WriteStamp>,
    /// The copy's identity, fresh at scan and at every write:
    /// a read whose record changed meanwhile is a miss.
    id: u64,
    /// Groups were added while the bucket write that carries
    /// them was skipped (issue #463): the next disk or shared
    /// hit writes them back.
    owes_shared: bool,
    /// When the entry was last used: its key's place in
    /// [`Inner::order`] (issue #708).
    stamp: u64,
}

/// Who works on a key's entry file right now (issue #572).
/// Only the holder renames into or unlinks the file.
#[derive(Debug)]
enum Claim {
    /// A fresh write in flight. The key is not indexed; the
    /// groups learned meanwhile land with it. A purge that
    /// covers it marks it doomed, and it then lands nothing.
    Write { groups: Vec<String>, doomed: bool },
    /// The drain or an inline delete owns the file.
    File,
}

/// One queued job for a key: a rewrite of its file's groups,
/// or the deletion of its file.
#[derive(Debug)]
struct Job {
    /// Order of queueing; a purge waits for its own range.
    seq: u64,
    /// The file to delete (deletions only).
    stem: String,
    /// Failed runs so far.
    attempts: u32,
    /// Not run again before this, after a failure: the job
    /// waits in [`KeyQueue::later`].
    not_before: Option<std::time::Instant>,
    /// Being run right now, since then.
    running: Option<std::time::Instant>,
}

/// Jobs by key, at most one per key. A job that can run waits
/// in `order`, in queueing order. One that failed waits out
/// its backoff in `later` instead, so a backlog that keeps
/// failing costs nothing until it is due. `order` can hold
/// stale entries: one whose job is gone, running, or has
/// another sequence number is dropped when it comes up, so
/// dropping a job costs no scan of the queue.
#[derive(Debug, Default)]
struct KeyQueue {
    order: VecDeque<(String, u64)>,
    later: BTreeMap<(std::time::Instant, u64), String>,
    jobs: HashMap<String, Job>,
    /// Every queued job's key by its sequence number, for the
    /// waits on one purge's deletions.
    by_seq: BTreeMap<u64, String>,
    /// The deletions queued outside a purge, which no purge
    /// holds its tombstones for yet (a lookup, a landing or a
    /// learn that found the copy under a purge, or an
    /// eviction), by key, with the groups of the copy each
    /// deletes, until a purge that covers the copy takes it
    /// over (see [`DiskStore::purge_waiting`]). Kept apart so
    /// a purge looks at these only, not the whole queue.
    unheld: HashMap<String, Vec<String>>,
    /// Jobs running now.
    running: usize,
    /// Jobs that failed at least once.
    failing: usize,
    /// The sequence numbers of jobs that stopped counting for
    /// the waits on them since those last heard: each job once,
    /// when it ends, goes, or first fails, with `track_ended`
    /// (deletions only).
    ended: Vec<u64>,
    track_ended: bool,
}

impl KeyQueue {
    /// Queue a job for `key` unless one is queued already.
    fn push(&mut self, key: &str, stem: &str, seq: &mut u64) {
        if self.jobs.contains_key(key) {
            return;
        }
        *seq += 1;
        self.jobs.insert(
            key.to_string(),
            Job {
                seq: *seq,
                stem: stem.to_string(),
                attempts: 0,
                not_before: None,
                running: None,
            },
        );
        self.by_seq.insert(*seq, key.to_string());
        self.order.push_back((key.to_string(), *seq));
    }

    /// [`KeyQueue::push`] for the deletion of a copy in
    /// `groups` that no purge holds its tombstones for.
    fn push_unheld(&mut self, key: &str, stem: &str, groups: &[String], seq: &mut u64) {
        if self.jobs.contains_key(key) {
            return;
        }
        self.push(key, stem, seq);
        self.unheld.insert(key.to_string(), groups.to_vec());
    }

    /// Drop `key`'s job. Returns whether there was one.
    fn remove(&mut self, key: &str) -> bool {
        let Some(job) = self.jobs.remove(key) else {
            return false;
        };
        self.by_seq.remove(&job.seq);
        self.unheld.remove(key);
        // A failed job was counted out when it first failed.
        if self.track_ended && job.attempts == 0 {
            self.ended.push(job.seq);
        }
        if let Some(at) = job.not_before {
            self.later.remove(&(at, job.seq));
        }
        if job.running.is_some() {
            self.running -= 1;
        }
        if job.attempts > 0 {
            self.failing -= 1;
        }
        true
    }

    /// Move the jobs whose backoff has passed, or all of them
    /// with `all`, back to the ready queue.
    fn wake_due(&mut self, now: std::time::Instant, all: bool) {
        while let Some(entry) = self.later.first_entry() {
            if !all && entry.key().0 > now {
                return;
            }
            let ((_, seq), key) = entry.remove_entry();
            if let Some(job) = self.jobs.get_mut(&key) {
                job.not_before = None;
            }
            self.order.push_back((key, seq));
        }
    }

    /// Take the next ready job off the queue: its key, its
    /// sequence number and its file stem. Stale entries are
    /// dropped on the way.
    fn pop_ready(&mut self) -> Option<(String, u64, String)> {
        while let Some((key, seq)) = self.order.pop_front() {
            if let Some(job) = self.jobs.get(&key)
                && job.seq == seq
                && job.running.is_none()
                && job.not_before.is_none()
            {
                let stem = job.stem.clone();
                return Some((key, seq, stem));
            }
        }
        None
    }

    /// Mark `key`'s job as running.
    fn start(&mut self, key: &str) {
        if let Some(job) = self.jobs.get_mut(key) {
            job.running = Some(std::time::Instant::now());
            self.running += 1;
        }
    }

    /// End a running job: drop it, or keep it queued to run
    /// again at once.
    fn finish(&mut self, key: &str, again: bool) {
        match self.jobs.get_mut(key) {
            Some(job) if again && job.running.is_some() => {
                job.running = None;
                self.running -= 1;
                if job.attempts > 0 {
                    job.attempts = 0;
                    self.failing -= 1;
                }
                self.order.push_back((key.to_string(), job.seq));
            }
            Some(_) => {
                self.remove(key);
            }
            None => {}
        }
    }

    /// Put a running job that failed back in the queue, to run
    /// again after a backoff.
    fn retry(&mut self, key: &str) {
        if let Some(job) = self.jobs.get_mut(key)
            && job.running.is_some()
        {
            job.running = None;
            self.running -= 1;
            if job.attempts == 0 {
                self.failing += 1;
                if self.track_ended {
                    self.ended.push(job.seq);
                }
            }
            job.attempts = job.attempts.saturating_add(1);
            let backoff =
                std::time::Duration::from_secs(1 << job.attempts.min(5).saturating_sub(1))
                    .min(DRAIN_RETRY_CAP);
            let at = std::time::Instant::now() + backoff;
            job.not_before = Some(at);
            self.later.insert((at, job.seq), key.to_string());
        }
    }

    fn len(&self) -> usize {
        self.jobs.len()
    }

    /// Jobs that can run now or once a claim is released: not
    /// running and not waiting out a backoff.
    fn ready(&self) -> usize {
        self.jobs
            .len()
            .saturating_sub(self.running + self.later.len())
    }

    /// Whether a job runs, or one that has not failed waits.
    fn busy(&self) -> bool {
        self.running > 0 || self.jobs.len() > self.failing
    }

    /// The earliest time a job waiting out a backoff is due.
    fn next_due(&self) -> Option<std::time::Instant> {
        self.later.first_key_value().map(|((at, _), _)| *at)
    }

    /// How many jobs in `seqs` are queued or running and have
    /// not failed. Walks the range: once per wait.
    fn count_in(&self, seqs: &Range<u64>) -> usize {
        self.by_seq
            .range(seqs.clone())
            .filter(|(_, key)| self.jobs.get(*key).is_some_and(|job| job.attempts == 0))
            .count()
    }

    /// Whether a job in `seqs` is queued or running, failed or
    /// not.
    fn any_in(&self, seqs: &Range<u64>) -> bool {
        self.by_seq.range(seqs.clone()).next().is_some()
    }

    /// Whether a job in `seqs` has been running since `since` or
    /// before. Walks the range: once per wait that runs out.
    fn running_since(&self, seqs: &Range<u64>, since: std::time::Instant) -> bool {
        self.by_seq.range(seqs.clone()).any(|(_, key)| {
            self.jobs
                .get(key)
                .and_then(|job| job.running)
                .is_some_and(|started| started <= since)
        })
    }
}

/// What a background job does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum JobKind {
    Rewrite,
    Delete,
}

/// The allocator's bookkeeping charged for each separate heap
/// allocation an index record makes: its header and size
/// rounding.
const ALLOCATION_OVERHEAD: usize = 16;

/// The length of an entry's file stem: a hex SHA-256.
const STEM_LEN: usize = 64;

/// What an index record costs besides its strings: its slot in
/// each of the two maps, doubled for the spare slots a hash map
/// keeps as it grows, and the allocations behind its two key
/// copies and its file stem. The two are counted as they were
/// when the recency order was a second hash map (issue #708): a
/// key with its record, and a key with a stamp. The stamp a
/// record now carries is not added, so an entry is charged what
/// it always was and a budget holds the entries it held.
const RECORD_OVERHEAD: usize = 2
    * (size_of::<(String, Record)>() - size_of::<u64>() + size_of::<(String, u64)>())
    + 3 * ALLOCATION_OVERHEAD;

/// Where the clock of last use starts (issue #708). The boot
/// scan stamps the entries it indexes below it, from 1 up in
/// the order of their files' times, so every entry it indexes
/// is older than every entry used since the store opened, a
/// write that landed while it ran included.
const SCAN_STAMPS: u64 = 1 << 62;

/// What an entry's file costs its volume besides its blocks
/// (issue #777): an inode, 256 bytes on ext4 and 512 on XFS,
/// and the directory entry that names it.
const FILE_OVERHEAD: usize = 512;

/// The block size entries are charged in when the volume's own
/// is not known (issue #777): 4 KiB, ext4's and XFS's.
const FALLBACK_BLOCK: usize = 4096;

/// The largest block size taken from the volume (issue #777).
/// Local filesystems give files blocks of 64 KiB at most. NFS
/// reports its transfer size instead, often 1 MiB, which no
/// file takes on the server, so a larger size counts as
/// [`FALLBACK_BLOCK`].
const MAX_BLOCK: usize = 64 * 1024;

/// The size of the blocks the volume that holds `dir` gives its
/// files (issue #777): its `statvfs` fragment size, or
/// [`FALLBACK_BLOCK`] when that is unknown or not a local
/// filesystem's.
#[cfg(unix)]
fn volume_block(dir: &Path) -> usize {
    rustix::fs::statvfs(dir)
        .ok()
        .and_then(|volume| usize::try_from(volume.f_frsize).ok())
        .filter(|block| (1..=MAX_BLOCK).contains(block))
        .unwrap_or(FALLBACK_BLOCK)
}

#[cfg(not(unix))]
fn volume_block(_dir: &Path) -> usize {
    FALLBACK_BLOCK
}

/// What one entry is charged against the store's budget: its
/// file of `file_bytes` in whole blocks of `block` bytes, and
/// [`FILE_OVERHEAD`], which is what the volume gives it (issue
/// #777), plus the record the index keeps for it in memory (the
/// key twice, as it keys both maps, the file stem, and each
/// group name). Charging the file alone let entries with tiny
/// bodies under long keys hold about twice the budget in index
/// memory, and charging its length let a store of small renders
/// take several times the budget in blocks.
fn entry_charge(key: &str, file_bytes: usize, groups: &[String], block: usize) -> usize {
    let groups: usize = groups
        .iter()
        .map(|group| group.len() + size_of::<String>() + ALLOCATION_OVERHEAD)
        .sum();
    in_blocks(file_bytes, block)
        + FILE_OVERHEAD
        + 2 * key.len()
        + STEM_LEN
        + groups
        + RECORD_OVERHEAD
}

/// What a file of `file_bytes` takes on a volume of `block`-byte
/// blocks (issue #777): its length in whole blocks.
fn in_blocks(file_bytes: usize, block: usize) -> usize {
    file_bytes.next_multiple_of(block)
}

/// Whether a write failed for want of room on the volume, or
/// under its quota (issue #777): `ENOSPC` or `EDQUOT`.
fn no_room(e: &std::io::Error) -> bool {
    matches!(
        e.kind(),
        std::io::ErrorKind::StorageFull | std::io::ErrorKind::QuotaExceeded
    )
}

/// How many deletes in a row may free no room before the store
/// stops deleting entries to make room for a file on a full volume
/// (issue #777): deletes that fail, and for the boot's probe file
/// also deletes after which the volume reports no more room. One
/// alone proves little: a file that another process holds open
/// keeps its room until it is closed.
const FRUITLESS_DELETES: usize = 3;

/// How many times a write that finds no room on the volume makes
/// room and runs again (issue #777). The room one write makes can
/// go to another written at the same moment: at the capacity of a
/// volume of 100 files, eight writers lost 380 of 1,600 writes
/// with one try, 95 with two and 35 with three.
const ROOM_TRIES: usize = 2;

/// How many writes in a row may make room on a full volume and
/// still find none, with no write landing meanwhile, before writes
/// stop making room (issue #777). The deletes then free nothing the
/// store can use: a snapshot keeps the blocks, a quota counts
/// another owner's files, or another program takes the room first.
/// From then on a write that finds no room evicts nothing and is
/// dropped, as before writes made room, until a write lands. A
/// write that loses its room to another of the store's writes
/// does not count, as that one lands.
const FRUITLESS_WRITES: usize = 3;

/// The room a volume has left, as `statvfs` reports it to a
/// process without privileges (issue #777).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Room {
    /// Bytes of free blocks.
    bytes: u64,
    /// Free inodes, or `None` on a filesystem that does not
    /// count them, as btrfs does not.
    inodes: Option<u64>,
}

impl Room {
    /// Whether this is more room than `before`, in blocks or in
    /// inodes.
    fn more_than(&self, before: &Room) -> bool {
        self.bytes > before.bytes || self.inodes > before.inodes
    }
}

/// The room the volume that holds `dir` has left (issue #777),
/// or `None` when `statvfs` does not answer.
#[cfg(unix)]
fn volume_room(dir: &Path) -> Option<Room> {
    let volume = rustix::fs::statvfs(dir).ok()?;
    Some(Room {
        bytes: volume.f_bavail.saturating_mul(volume.f_frsize),
        inodes: (volume.f_files > 0).then_some(volume.f_favail),
    })
}

#[cfg(not(unix))]
fn volume_room(_dir: &Path) -> Option<Room> {
    None
}

#[derive(Debug, Default)]
struct Inner {
    /// Cache key -> its index record.
    entries: HashMap<String, Record>,
    /// Cache key -> who works on its file (issue #572).
    claims: HashMap<String, Claim>,
    /// Indexed keys whose file lacks groups the record has.
    rewrites: KeyQueue,
    /// Keys whose record is gone and whose file is still to
    /// be deleted.
    deletions: KeyQueue,
    /// The last record id handed out.
    next_id: u64,
    /// The last job sequence number handed out.
    next_seq: u64,
    /// Drain tasks running.
    workers: usize,
    /// The indexed keys in the order they were last used: each
    /// under its record's stamp, a reading of `clock`, so no
    /// two are equal. Eviction takes the smallest stamp, the
    /// least recently used entry, from the front (issue #708).
    /// While the stamps sat in a hash map, every eviction read
    /// every entry's stamp to find it, under the index lock.
    order: BTreeMap<u64, String>,
    clock: u64,
    /// The sum of the indexed entries' charges.
    total_bytes: usize,
    /// What the indexed entries' files take on the volume, in whole
    /// blocks (issue #777): the most that evicting every entry
    /// frees.
    block_bytes: usize,
    /// The block size of the directory's volume, read once when
    /// the directory is checked (issue #777): every entry's file
    /// is charged in whole blocks of it.
    block: usize,
    /// Waits on one purge's deletions, by the first sequence
    /// number of its range: the range's end and the wait's
    /// count. Purge ranges never overlap.
    deletion_waits: BTreeMap<u64, Vec<(u64, Arc<DeletionCount>)>>,
    /// The boot scan's state from the store's start until the
    /// scan has indexed what it found, or has stopped (issue
    /// #708).
    scan: Option<ScanState>,
    /// The directory failed its check after the boot went on
    /// without it (issue #708): nothing is written to it.
    unusable: bool,
}

/// What the boot scan needs to know of the work done while it
/// runs (issue #708). The scan reads every entry file first,
/// without touching the index, and then indexes what it found
/// in one step under the index lock. Requests are served
/// meanwhile, so by then a file it read may be stale: a write
/// may have replaced it, a purge may cover it. These are what
/// it checks.
#[derive(Debug, Default)]
struct ScanState {
    /// The directory has been created, probed and opened.
    /// Until then nothing is written.
    checked: bool,
    /// The purges sent since the store started. The scan
    /// deletes the files it read that one covers instead of
    /// indexing them: they were written before the store
    /// started, so before the purge.
    purges: ScanPurges,
    /// The file stems of the keys a write was begun for, or
    /// refused because the directory had not answered or the
    /// scan was deleting a file at the stem. The copy a write
    /// lands replaces the file the scan may have read, and the
    /// copy it was for serves from memory, refused or not, with
    /// groups the scanned file lacks, so the scan indexes no
    /// such file: it deletes it, unless the write's copy is
    /// indexed. Kept in a filter of fixed size (see
    /// [`StemFilter`]): on a disk that hangs, the scan lasts as
    /// long as the hang, and every key rendered meanwhile is
    /// written.
    written: StemFilter,
    /// The stems of the files the scan is deleting by name,
    /// not knowing their key: files that do not parse, or name
    /// another key's entry. A write of a key with such a stem
    /// waits for none and writes nothing, so the deletion never
    /// removes a file it renamed into place.
    unlinking: HashSet<String>,
}

/// A set of file stems in a fixed amount of memory (issue
/// #708): a Bloom filter of [`StemFilter::BITS`] bits, 2 MiB,
/// allocated at the first stem. A stem is a hex SHA-256, so its
/// first four groups of eight hex digits are four independent,
/// uniform numbers, and each picks one bit. The filter never
/// misses a stem it holds. Once it holds many, it can also
/// claim one it does not: the boot scan then deletes that key's
/// file instead of indexing it, or leaves a file that cannot be
/// an entry for the next boot to delete. Either costs a render at
/// most, never a stale copy. A million stems make about one in
/// 500 of the others look held; ten thousand, about one in 30
/// billion.
#[derive(Default)]
struct StemFilter {
    bits: Vec<u64>,
}

impl StemFilter {
    const BITS: usize = 1 << 24;

    /// The bits `stem` sets. Whatever the text, the same stem
    /// always gives the same bits, so nothing it holds is
    /// missed.
    fn bits_of(stem: &str) -> [usize; 4] {
        std::array::from_fn(|n| {
            stem.get(8 * n..8 * n + 8)
                .and_then(|hex| u32::from_str_radix(hex, 16).ok())
                .map_or(0, |value| value as usize % Self::BITS)
        })
    }

    fn insert(&mut self, stem: &str) {
        if self.bits.is_empty() {
            self.bits = vec![0; Self::BITS / 64];
        }
        for bit in Self::bits_of(stem) {
            self.bits[bit / 64] |= 1 << (bit % 64);
        }
    }

    fn contains(&self, stem: &str) -> bool {
        !self.bits.is_empty()
            && Self::bits_of(stem)
                .into_iter()
                .all(|bit| self.bits[bit / 64] & (1 << (bit % 64)) != 0)
    }
}

impl std::fmt::Debug for StemFilter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let set: u32 = self.bits.iter().map(|word| word.count_ones()).sum();
        f.debug_struct("StemFilter")
            .field("bits_set", &set)
            .finish()
    }
}

/// A purge sent while the boot scan runs (issue #708): the
/// deletions of the files the scan found under it, which the
/// purge's bucket tombstones wait for, as they wait for the
/// deletions the purge queued itself (see
/// [`DeletionWait::pending`]). A restart before the files are
/// gone indexes them again, and the tombstone, still unended,
/// keeps them misses.
#[derive(Debug, Default)]
struct ScanPurge {
    /// Set once the scan has applied the purge: the sequence
    /// numbers of the deletions it queued for it. Never set
    /// when the scan stops or fails first, so the tombstones
    /// stay in force.
    applied: OnceLock<Vec<u64>>,
}

impl ScanPurge {
    /// Whether the scan has yet to apply the purge, or a
    /// deletion it queued for it is still queued.
    fn pending(&self, deletions: &KeyQueue) -> bool {
        self.applied
            .get()
            .is_none_or(|seqs| seqs.iter().any(|seq| deletions.by_seq.contains_key(seq)))
    }
}

/// The purges sent while the boot scan runs (issue #708): one
/// [`ScanPurge`] per target, which every purge of that target
/// shares, filed by the name its kind matches on. The scan
/// judges every file it read against them under the index
/// lock, so it looks up the few names that could cover a file
/// instead of trying every target: a slow scan of a large
/// directory during many purges does not hold the lock for
/// files times targets.
#[derive(Debug, Default)]
struct ScanPurges {
    /// How many purges were sent, repeats included.
    sent: usize,
    /// One per target.
    holds: Vec<Arc<ScanPurge>>,
    /// Where each target's hold is in `holds`: a per-URL
    /// purge's by its base key, a group purge's by its group,
    /// a source purge's by its source.
    keys: HashMap<String, usize>,
    groups: HashMap<String, usize>,
    sources: HashMap<String, usize>,
}

impl ScanPurges {
    /// Record a purge of `target`, and return the hold its
    /// tombstones wait on.
    fn add(&mut self, target: &PurgeTarget) -> Arc<ScanPurge> {
        self.sent += 1;
        let (filed, name) = match target {
            PurgeTarget::Key(base) => (&mut self.keys, base),
            PurgeTarget::Group(group) => (&mut self.groups, group),
            PurgeTarget::Source(source) => (&mut self.sources, source),
        };
        let holds = &mut self.holds;
        let at = *filed.entry(name.clone()).or_insert_with(|| {
            holds.push(Arc::new(ScanPurge::default()));
            holds.len() - 1
        });
        self.holds[at].clone()
    }

    /// Where in `holds` the purges that cover a copy of `key`
    /// in `groups` are: those whose [`PurgeTarget::covers`]
    /// is true. A per-URL purge covers the key when its base is
    /// the key, or the key up to one of its `#`; a group purge
    /// when its group is one of `groups`; a source purge when
    /// its source is the key's base (the key up to its first
    /// `#`), or that base after one of its `/`.
    fn covering(&self, key: &str, groups: &[String]) -> Vec<usize> {
        let mut found = Vec::new();
        if !self.keys.is_empty() {
            let bases = key.match_indices('#').map(|(at, _)| &key[..at]);
            found.extend(
                bases
                    .chain([key])
                    .filter_map(|base| self.keys.get(base).copied()),
            );
        }
        if !self.groups.is_empty() {
            found.extend(
                groups
                    .iter()
                    .filter_map(|group| self.groups.get(group).copied()),
            );
        }
        if !self.sources.is_empty() {
            let base = key.split('#').next().unwrap_or(key);
            let tails = base.match_indices('/').map(|(at, _)| &base[at + 1..]);
            found.extend(
                tails
                    .chain([base])
                    .filter_map(|tail| self.sources.get(tail).copied()),
            );
        }
        found
    }
}

/// One wait on a purge's deletions (issue #572): how many of
/// them are still queued or running and have not failed, kept
/// as each one ends, goes or fails, so the wait never counts
/// them again, and its wake.
#[derive(Debug, Default)]
struct DeletionCount {
    left: std::sync::atomic::AtomicUsize,
    wake: tokio::sync::Notify,
}

impl Inner {
    fn new() -> Self {
        Inner {
            deletions: KeyQueue {
                track_ended: true,
                ..KeyQueue::default()
            },
            clock: SCAN_STAMPS,
            block: FALLBACK_BLOCK,
            scan: Some(ScanState::default()),
            ..Inner::default()
        }
    }

    /// Count down and wake the waits whose purge had a deletion
    /// end, fail or go since they last heard (issue #572). Only
    /// those wake, each at a constant cost, so many waiting
    /// purges, or one purge of many files, cost the drain
    /// nothing.
    fn wake_deletion_waits(&mut self) {
        for seq in self.deletions.ended.drain(..) {
            if let Some((_, waits)) = self.deletion_waits.range(..=seq).next_back() {
                for (end, count) in waits {
                    if seq < *end {
                        // Only this, under the index lock, writes
                        // the count; the wait only reads it.
                        let left = count.left.load(Ordering::Relaxed);
                        count.left.store(left.saturating_sub(1), Ordering::Relaxed);
                        count.wake.notify_one();
                    }
                }
            }
        }
    }
}

/// A byte-bounded, LRU-evicting file store. A `max_bytes` of 0
/// disables storage. All operations are best-effort: IO errors
/// degrade to misses and dropped writes, never failures,
/// because a cache must not take the pipeline down with it.
///
/// The mutex guards the in-memory index only (issue #137): file
/// reads, writes, and deletions all happen with the lock
/// dropped, so a slow disk never stalls unrelated lookups
/// behind it. The index mutations stay exactly as atomic as
/// before; a race can at worst evict a fresh entry, which a
/// cache heals on the next store.
pub struct DiskStore {
    dir: PathBuf,
    max_bytes: usize,
    /// The cache entry MAC key, derived from the server
    /// secret (issue #190): entries are written and
    /// verified under it, so an entry planted in the
    /// directory by anyone without the secret is a miss.
    /// Zeroed when the store is dropped.
    entry_key: zeroize::Zeroizing<Vec<u8>>,
    inner: Mutex<Inner>,
    /// Write failures, counted and logged as they happen
    /// (issue #367): a cache stays best-effort, but a tier
    /// that cannot write must be visible in the logs and
    /// on /metrics instead of failing silently forever.
    errors: std::sync::atomic::AtomicU64,
    /// Bounds how many store operations run on tokio's
    /// blocking pool at once (issue #347): the permit is
    /// taken on the async side, so operations waiting for
    /// one hold no thread, and a slow disk cannot crowd
    /// out the other work the pool carries.
    permits: Arc<tokio::sync::Semaphore>,
    /// Wakes a drain task that waits for a job (issue #572).
    drain_wake: tokio::sync::Notify,
    /// Bumped whenever a background job ends or a queued job
    /// goes, for the waits on them.
    progress: tokio::sync::watch::Sender<u64>,
    /// When a background job last finished its work, on
    /// [`monotonic_ms`] (0: never): a disk that finishes jobs
    /// works, even while one purge's deletions wait their turn.
    last_job_done_ms: AtomicU64,
    /// Rate-limits the log lines for disk waits that ran out.
    stall_log: StallLog,
    /// Rate-limits the log lines for entry writes that failed
    /// (issue #777): a disk that refuses writes refuses every
    /// one, and each printed a line.
    write_log: StallLog,
    /// Rate-limits the log lines for writes that found no room
    /// on the volume and made it (issue #777): at a volume's
    /// capacity, every write over it does.
    room_log: StallLog,
    /// Writes that landed so far (issue #777): a write that makes
    /// room on a full volume reads it to tell whether any write
    /// landed while it did.
    landings: AtomicU64,
    /// Writes in a row that made room on a full volume and still
    /// found none while no write landed (issue #777). At
    /// [`FRUITLESS_WRITES`], writes stop making room until one
    /// lands.
    fruitless_writes: AtomicUsize,
    /// Rate-limits the log lines for writes that stopped making
    /// room (issue #777).
    stop_log: StallLog,
    /// Rate-limits the log lines for background jobs that
    /// failed: a disk that refuses them fails each one again
    /// at every retry.
    job_log: StallLog,
    /// How far the directory check and the boot scan have come
    /// (issue #708).
    boot: BootScan,
    /// Deletes of entry files that failed (issue #709): an
    /// evicted entry's, a doomed write's, a corrupt one's, and
    /// the boot scan's (issue #708). Each also counts in
    /// `errors`.
    unlinks_failed: AtomicU64,
    /// Rate-limits the inline ones' log lines: a disk that
    /// refuses deletes refuses one per eviction. The boot scan
    /// logs its own in `boot`.
    unlink_log: StallLog,
    /// Rate-limits the log lines for entries a lookup deleted
    /// because they do not verify (issue #803). The boot scan
    /// indexes those by their header, so after a secret
    /// rotation these lines, not the boot's, say that the
    /// tier's entries no longer verify.
    unverified_log: StallLog,
    /// How [`DiskStore::get_cached`] reads, and whether it
    /// still tries (issue #797).
    #[cfg(target_os = "linux")]
    cached_reads: CachedReads,
    /// Test-only: the page cache holds none of the entries, so
    /// [`DiskStore::get_cached`] reads none (see
    /// [`DiskStore::set_uncached`]).
    #[cfg(test)]
    uncached: AtomicBool,
    /// Test-only: run at every entry read (after the bytes are
    /// in, as a read stuck in the kernel has its file open),
    /// write and delete, the boot scan's and the directory
    /// probe's included, with the file's path, so a test can
    /// hold or fail the operation the way a stuck or failing
    /// disk would. The store refuses FIFOs (issue #545), so a
    /// test cannot hold a read on one.
    #[cfg(test)]
    hold: Mutex<Option<TestHold>>,
    /// Test-only: what the volume's room is, in place of
    /// `statvfs`, so a test can stand for a volume of its own.
    #[cfg(test)]
    room: Mutex<Option<TestRoom>>,
}

/// A test's stand-in for the volume's room (see
/// [`DiskStore::room`]).
#[cfg(test)]
type TestRoom = Arc<dyn Fn() -> Option<Room> + Send + Sync>;

/// How long the boot waits for the directory check and the boot
/// scan, from the store's start, before the server goes on
/// without them (issue #708). A scan that ends in time leaves
/// every entry indexed before the server listens, as boot
/// always did. One that does not goes on in the background.
pub const BOOT_SCAN_WAIT: std::time::Duration = std::time::Duration::from_secs(5);

/// The name of the thread the boot scan runs on.
pub(crate) const SCAN_THREAD: &str = "crabcrop-disk-scan";

/// Where the boot scan is (issue #708).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScanPhase {
    /// Creating, probing and opening the directory. Nothing is
    /// written yet, and nothing is read unless the volume has no
    /// room for the probe file (issue #777): the scan then reads
    /// the entry files and deletes the oldest until it has.
    Checking,
    /// Reading the entry files' headers. Writes land
    /// meanwhile.
    Scanning,
    /// What the scan found is indexed.
    Done,
    /// A shutdown stopped the scan before it indexed anything.
    Stopped,
    /// The directory check failed, after the boot went on
    /// without it: the tier stays empty and writes nothing.
    Failed(String),
}

/// How far the boot scan has come (issue #708).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScanReport {
    pub phase: ScanPhase,
    /// How long the scan has run, or ran.
    pub elapsed: std::time::Duration,
    /// The entry files it has looked at.
    pub files: u64,
    /// The entries it indexed, once done.
    pub entries: usize,
    /// What those entries are charged against the budget.
    pub bytes: usize,
    /// The entry files it deleted: ones that cannot be entries
    /// or no longer fit the budget, stale copies of keys written
    /// since the boot, and the oldest on a volume that had no
    /// room for the probe file (issue #777).
    pub deleted: u64,
    /// The entry files it could not delete. Each also counts
    /// in the tier's errors and in
    /// [`DiskStore::unlinks_failed`].
    pub undeleted: u64,
}

impl ScanPhase {
    /// Whether the scan is over, however it ended.
    pub fn ended(&self) -> bool {
        matches!(
            self,
            ScanPhase::Done | ScanPhase::Stopped | ScanPhase::Failed(_)
        )
    }
}

impl ScanReport {
    /// Whether the scan is over, however it ended.
    pub fn ended(&self) -> bool {
        self.phase.ended()
    }

    /// The entry files it looked at and neither indexed nor
    /// tried to delete: files that are not regular, files gone
    /// before it read them, files a newer copy or a queued
    /// deletion took care of, and files it cannot trust that it
    /// leaves for the next boot because a write of their key
    /// may have replaced them meanwhile.
    pub fn skipped(&self) -> u64 {
        self.files
            .saturating_sub(self.entries as u64)
            .saturating_sub(self.deleted)
            .saturating_sub(self.undeleted)
    }
}

/// The boot scan's progress, as the boot's wait and the log
/// lines read it (issue #708).
#[derive(Debug)]
struct BootScan {
    started: std::time::Instant,
    /// The entry files looked at so far.
    files: AtomicU64,
    /// The entry files deleted so far, and those that could not
    /// be (see [`DiskStore::scan_unlink`]), with the
    /// rate-limited logs of each.
    deleted: AtomicU64,
    undeleted: AtomicU64,
    deleted_log: StallLog,
    undeleted_log: StallLog,
    /// The phase, with what an ended scan indexed and how long
    /// it took.
    state: Mutex<(ScanPhase, usize, usize, Option<std::time::Duration>)>,
    changed: Condvar,
    /// Set by a shutdown: the scan stops at the next file.
    stop: AtomicBool,
}

/// A test hook for [`DiskStore`]'s file operations.
#[cfg(test)]
pub(crate) type TestHold = Arc<dyn Fn(OpKind, &Path) -> std::io::Result<()> + Send + Sync>;

/// The file operations a test can hold (issue #572).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OpKind {
    /// An entry read: a lookup, a drain rewrite or the boot
    /// scan's.
    Read,
    /// An entry write and its rename into place, or the boot's
    /// directory probe.
    Write,
    /// An entry file's deletion.
    Unlink,
}

impl std::fmt::Debug for DiskStore {
    /// The entry MAC key prints as `[redacted]` (issue #455).
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DiskStore")
            .field("dir", &self.dir)
            .field("max_bytes", &self.max_bytes)
            .field("entry_key", &crate::redact::Redacted)
            .field("inner", &self.inner)
            .field("errors", &self.errors)
            .field("permits", &self.permits)
            .finish()
    }
}

/// How many disk operations may run on the blocking pool
/// at once (issue #347). Fixed, not configured: the disk
/// acceptance for this boundary is that waiting work
/// holds no thread, not a new tuning knob.
pub(crate) const DISK_OP_PERMITS: usize = 32;

/// How many background jobs (group rewrites and deletions)
/// run at once (issue #572). Claims keep them apart per key;
/// the rest of the slots stay for lookups and writes.
const DRAIN_JOBS: usize = DISK_OP_PERMITS / 4;

/// The longest wait before a failed background job runs
/// again.
const DRAIN_RETRY_CAP: std::time::Duration = std::time::Duration::from_secs(30);

/// How often a disk wait that ran out is logged at most
/// (issue #572). Each one still counts on /metrics.
const STALL_LOG_EVERY_MS: u64 = 10_000;

/// Entry format version. CRABDISK2 adds the entry's cache
/// groups to the header; CRABDISK3 marks the move to
/// canonical cache keys (Q1), a one-time invalidation of
/// entries keyed by spelling; CRABDISK4 adds an
/// HMAC-SHA256 over the entry under a key derived from
/// the server secret (issue #190, audit R2-13 part a),
/// so persistent entries are authenticated, not merely
/// self-consistent. CRABDISK5 adds the entry's ETag (a
/// digest of its payload bytes) to the header, so a hit
/// answers conditional requests without rehashing the
/// body. CRABDISK6 adds the entry's write stamp (issues
/// #446, #461: when the render behind it began, and on
/// which process), so a purge removes only the copies
/// written before it began. CRABDISK5 and CRABDISK4 files
/// still parse, as unstamped entries that count as older
/// than every purge, and a CRABDISK4 entry's ETag is
/// derived from its payload on read: entries written by
/// earlier builds keep serving instead of being dropped.
/// Anything older does not parse and is deleted on sight
/// at scan, the store's standing upgrade behavior for a
/// cache.
const MAGIC: &str = "CRABDISK6";

/// The entry format before write stamps: identical but
/// for the missing stamp line. Readable, never written.
const MAGIC_V5: &str = "CRABDISK5";

/// The entry format before stored ETags: CRABDISK5 without
/// the ETag line. Readable, never written.
const MAGIC_V4: &str = "CRABDISK4";

/// The largest serialized entry the shared (S3) tier will
/// read back, mirroring the disk tier's default total
/// budget. The disk tier caps reads at its own configured
/// budget instead: `put` there already refuses a single
/// entry larger than the budget, so a bigger file on disk
/// was never written by this build.
pub(crate) const MAX_ENTRY_BYTES: usize = 512 * 1024 * 1024;

/// Read a whole file, refusing anything past `cap` bytes.
/// Cache entries are operator-adjacent data, not fully
/// trusted input: a planted or corrupted oversized file
/// must not turn a lookup or the boot scan into an
/// unbounded allocation. `None` on IO error, an oversized
/// file, or a path that is not a regular file; all read as
/// a corrupt entry upstream.
fn read_capped(path: &Path, cap: usize) -> Option<Vec<u8>> {
    let (file, meta) = open_regular(path).ok()?;
    read_open_capped(file, meta.len(), cap)
}

/// [`read_capped`]'s read of the open `file`, which was `len`
/// bytes long when it was opened (issue #644). A file already
/// past `cap` is refused unread. Otherwise the buffer is sized
/// for the file once: grown from empty, it took a dozen reads
/// and as many reallocations for a 20 KB entry. The read is
/// still capped, so a file that grows past `cap` while it is
/// read is refused as before, and a buffer that cannot be had
/// is a refusal, as it was an error in the read.
fn read_open_capped(mut file: std::fs::File, len: u64, cap: usize) -> Option<Vec<u8>> {
    use std::io::Read;
    if len > cap as u64 {
        return None;
    }
    let mut data = Vec::new();
    data.try_reserve_exact(len as usize).ok()?;
    file.by_ref()
        .take(cap.saturating_add(1) as u64)
        .read_to_end(&mut data)
        .ok()?;
    if data.len() > cap {
        return None;
    }
    Some(data)
}

/// How much of each entry file the boot scan reads (issue
/// #803): the header of every entry but one with a very long
/// key or a great many cache groups, which the scan then reads
/// whole. The shared tier's purge walk reads as much of each
/// object.
const SCAN_HEAD_BYTES: usize = 16 * 1024;

/// The boot scan's read of the head of the open `file`, which
/// was `len` bytes long when it was opened (issue #803): up to
/// [`SCAN_HEAD_BYTES`] of it as it now stands, and whether that
/// is all of it, the read having found its end. Capped like
/// [`read_open_capped`]: a file already past `cap` is refused
/// unread, and so is one read past it.
fn read_open_head(file: &mut std::fs::File, len: u64, cap: usize) -> Option<(Vec<u8>, bool)> {
    use std::io::Read;
    if len > cap as u64 {
        return None;
    }
    let limit = SCAN_HEAD_BYTES.min(cap.saturating_add(1));
    let mut head = Vec::new();
    head.try_reserve_exact((len as usize).min(limit)).ok()?;
    file.by_ref()
        .take(limit as u64)
        .read_to_end(&mut head)
        .ok()?;
    if head.len() > cap {
        return None;
    }
    let whole = head.len() < limit;
    Some((head, whole))
}

/// The rest of the open `file`, after the head
/// [`read_open_head`] read into `data`, for a header that did
/// not parse from that: `data` then holds the whole file, read
/// as [`read_open_capped`] reads it, its buffer sized for the
/// file's length once and the read refused past `cap`.
fn read_open_rest(mut file: std::fs::File, data: &mut Vec<u8>, len: u64, cap: usize) -> Option<()> {
    use std::io::Read;
    data.try_reserve_exact((len as usize).saturating_sub(data.len()))
        .ok()?;
    file.by_ref()
        .take(cap.saturating_add(1).saturating_sub(data.len()) as u64)
        .read_to_end(data)
        .ok()?;
    (data.len() <= cap).then_some(())
}

/// The largest entry [`DiskStore::get_cached`] reads (issue
/// #797). Its MAC is checked on a runtime worker, which takes
/// about 50 µs at this size; a larger entry takes the slot.
#[cfg(target_os = "linux")]
const CACHED_READ_MAX: usize = 64 * 1024;

/// What [`DiskStore::get_cached`] found (issue #797).
#[derive(Debug)]
pub enum CachedRead {
    /// The copy and its record id, read from the page cache.
    Hit(CachedImage, u64),
    /// No record, or one removed or replaced while the read
    /// ran: a miss, as [`DiskStore::get_with_id`] answers it.
    Miss,
    /// The read could not be made without a wait, or what it
    /// read does not verify: the caller reads the entry through
    /// a slot, as every read went before.
    Wait,
}

/// Whether [`DiskStore::get_cached`] reads (issue #797), and
/// how many of its reads may run at once.
#[cfg(target_os = "linux")]
#[derive(Debug)]
struct CachedReads {
    /// The directory check found the volume local (see
    /// [`CachedReads::check`]), and no answer since has said
    /// that no read there can skip the wait (see
    /// [`CachedReads::learn`]). Until then, and after, every
    /// hit takes a slot.
    on: AtomicBool,
    /// An open with `O_NOATIME` was refused because the entry
    /// files belong to another user, and one without it was
    /// not: the opens go without it from then on.
    updates_atime: AtomicBool,
    /// Reads running now, each holding a permit: at most
    /// `permits`. A read whose device has stopped taking
    /// requests can stay in the kernel, holding its runtime
    /// worker and its permit, so the reads stuck that way can
    /// hold at most `permits` workers. When none is free, the
    /// hit takes a slot, as a miss does.
    running: AtomicUsize,
    /// Half the runtime's workers, rounded up: one worker stays
    /// free whenever the runtime has more than one.
    permits: usize,
    /// Test-only: opens made, whether they opened or not.
    #[cfg(test)]
    opens: AtomicUsize,
    /// Test-only: an open with `O_NOATIME` is refused with
    /// `EPERM`, as for a file another user owns.
    #[cfg(test)]
    owned_by_another: AtomicBool,
}

/// A permit of [`CachedReads`], given back when dropped.
#[cfg(target_os = "linux")]
pub(crate) struct CachedReadPermit<'a>(&'a AtomicUsize);

#[cfg(target_os = "linux")]
impl Drop for CachedReadPermit<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

#[cfg(target_os = "linux")]
impl Default for CachedReads {
    /// Off, with half the workers of the runtime this is made
    /// on, rounded up, as permits; off a runtime, half the
    /// threads the process may run on, the workers a runtime
    /// would have by default.
    fn default() -> Self {
        let workers = tokio::runtime::Handle::try_current().map_or_else(
            |_| std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get),
            |runtime| runtime.metrics().num_workers(),
        );
        Self {
            on: AtomicBool::new(false),
            updates_atime: AtomicBool::new(false),
            running: AtomicUsize::new(0),
            permits: workers.div_ceil(2).max(1),
            #[cfg(test)]
            opens: AtomicUsize::new(0),
            #[cfg(test)]
            owned_by_another: AtomicBool::new(false),
        }
    }
}

/// The filesystems whose open and stat of a file the kernel
/// has cached answer without waiting on anything but memory
/// (issue #797): ext2, ext3 and ext4, XFS, Btrfs, tmpfs, and
/// overlayfs, whose upper layer, where the store's files are,
/// is one of these in practice. A network or FUSE mount can
/// send even those to a server, which may hang (issue #572).
#[cfg(target_os = "linux")]
const LOCAL_VOLUMES: [u32; 5] = [0xEF53, 0x5846_5342, 0x9123_683E, 0x0102_1994, 0x794C_7630];

#[cfg(target_os = "linux")]
impl CachedReads {
    /// Turn the reads on if `dir`'s volume is local. Called by
    /// the directory check, on the thread that may wait on it.
    fn check(&self, dir: &Path) {
        // The magic is 32 bits however wide the field is.
        let local = rustix::fs::statfs(dir)
            .is_ok_and(|volume| LOCAL_VOLUMES.contains(&(volume.f_type as u32)));
        self.on.store(local, Ordering::Relaxed);
    }

    /// A permit for one read, if one is free. Never waits.
    fn permit(&self) -> Option<CachedReadPermit<'_>> {
        let mut running = self.running.load(Ordering::Relaxed);
        while running < self.permits {
            match self.running.compare_exchange_weak(
                running,
                running + 1,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => return Some(CachedReadPermit(&self.running)),
                Err(now) => running = now,
            }
        }
        None
    }

    /// Open the regular file at `path` with no I/O: `openat2`
    /// with `RESOLVE_CACHED` opens it only when every component
    /// of its path is in the kernel's lookup cache. The open
    /// does not follow a symlink and does not wait for a FIFO's
    /// writer, as [`open_regular`]'s does, and its reads do not
    /// update the access time, which can wait on the
    /// filesystem's journal. A file another user owns refuses
    /// `O_NOATIME` with `EPERM`: the open is made again without
    /// it, and if that opens, every open from then on goes
    /// without it, said once on stderr. Those reads may update
    /// the access time, as a slot's read does, and the read's
    /// permit bounds that wait as any other.
    fn open(&self, path: &Path) -> Option<std::fs::File> {
        use rustix::fs::{Mode, OFlags, ResolveFlags};
        let open = |flags: OFlags| {
            #[cfg(test)]
            {
                self.opens.fetch_add(1, Ordering::Relaxed);
                if flags.contains(OFlags::NOATIME) && self.owned_by_another.load(Ordering::Relaxed)
                {
                    return Err(rustix::io::Errno::PERM);
                }
            }
            rustix::fs::openat2(
                rustix::fs::CWD,
                path,
                flags,
                Mode::empty(),
                ResolveFlags::CACHED,
            )
        };
        let flags = OFlags::RDONLY | OFlags::NONBLOCK | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let opened = if self.updates_atime.load(Ordering::Relaxed) {
            open(flags)
        } else {
            match open(flags | OFlags::NOATIME) {
                Err(rustix::io::Errno::PERM) => {
                    let opened = open(flags);
                    if opened.is_ok() && !self.updates_atime.swap(true, Ordering::Relaxed) {
                        stderr_line!(
                            "result storage: the entry files belong to another user, so reads \
                             with no wait open them without O_NOATIME"
                        );
                    }
                    opened
                }
                opened => opened,
            }
        };
        opened
            .map(std::fs::File::from)
            .map_err(|e| self.learn(e))
            .ok()
    }

    /// Stop trying after an answer that says no read can skip
    /// the wait: no `openat2`, or no `RESOLVE_CACHED` (Linux
    /// before 5.12), no `RWF_NOWAIT` on this filesystem, or a
    /// sandbox that refuses a call (an `EPERM` that is not
    /// `O_NOATIME`'s, see [`CachedReads::open`]).
    fn learn(&self, e: rustix::io::Errno) {
        use rustix::io::Errno;
        if matches!(
            e,
            Errno::NOSYS | Errno::INVAL | Errno::OPNOTSUPP | Errno::PERM | Errno::TOOBIG
        ) {
            self.on.store(false, Ordering::Relaxed);
        }
    }
}

/// Read the regular file at `path` whole, if it is at most
/// `cap` bytes and the kernel has all of it at hand (issue
/// #797): the open (see [`CachedReads::open`]) opens it only
/// when its path is in the kernel's lookup cache, and
/// `preadv2` with `RWF_NOWAIT` returns only what the page
/// cache holds. A hit does no I/O. A part not in the page
/// cache makes the read start the kernel's read-ahead and
/// return at once; starting it can sleep only when the device
/// has stopped taking requests, and then the read holds its
/// runtime worker until the device takes it. So each read
/// holds one of `reads`' permits, which let at most half the
/// runtime's workers, rounded up, be held that way. `None` for
/// anything else: no permit free, a part not cached, a file
/// that is not regular or is too large, or any error, which
/// `reads` learns from.
#[cfg(target_os = "linux")]
fn read_cached(path: &Path, cap: usize, reads: &CachedReads) -> Option<Vec<u8>> {
    let _permit = reads.permit()?;
    let file = reads.open(path)?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() > cap as u64 {
        return None;
    }
    let mut data = vec![0; meta.len() as usize];
    let read = rustix::io::preadv2(
        &file,
        &mut [std::io::IoSliceMut::new(&mut data)],
        0,
        rustix::io::ReadWriteFlags::NOWAIT,
    )
    .map_err(|e| reads.learn(e))
    .ok()?;
    // A short read: the page cache holds only part of it.
    (read == data.len()).then_some(data)
}

/// Open `path` for reading if it is a regular file (issue
/// #545). Only `put` writes entries, and it writes regular
/// files, so anything else at an entry path was put there by
/// someone else. A FIFO is the dangerous case: a plain open
/// for reading waits in open(2) until a writer appears, which
/// may be never, and holds a blocking thread and a disk
/// permit all that time. So the open does not wait, and the
/// type is checked on the open file rather than on the path,
/// so a swap between the check and the open cannot slip one
/// through. The flag is cleared before returning, so reads
/// of a regular file behave as they always did. The open
/// does not follow a symlink either: the check would then
/// see the target, and the boot scan skips symlinks.
///
/// `file://` sources open their file with [`open_regular_at`]
/// (issue #708), relative to the directory that holds it,
/// which the loader reaches from the file root a component at
/// a time (see `load_file` in `loader.rs`).
///
/// Returns the file with the metadata that check read. An
/// error is the open's own, `NotFound` for a path with nothing
/// at it, or one of kind `InvalidInput` for a path that is not
/// a regular file.
#[cfg(unix)]
pub(crate) fn open_regular(path: &Path) -> std::io::Result<(std::fs::File, std::fs::Metadata)> {
    open_regular_at(rustix::fs::CWD, path)
}

/// [`open_regular`] for `path` relative to the open directory
/// `dir`, with the same flags and the same check: the open
/// does not wait for a FIFO's writer, does not follow a
/// symlink, and what it opened must be a regular file.
#[cfg(unix)]
pub(crate) fn open_regular_at(
    dir: impl std::os::fd::AsFd,
    path: impl rustix::path::Arg,
) -> std::io::Result<(std::fs::File, std::fs::Metadata)> {
    use rustix::fs::{Mode, OFlags};
    let fd = rustix::fs::openat(
        dir,
        path,
        OFlags::RDONLY | OFlags::NONBLOCK | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    let file = std::fs::File::from(fd);
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(not_regular());
    }
    let flags = rustix::fs::fcntl_getfl(&file)?;
    rustix::fs::fcntl_setfl(&file, flags - OFlags::NONBLOCK)?;
    Ok((file, meta))
}

/// Elsewhere there are no FIFOs whose open waits; the type
/// check still keeps reads to regular files.
#[cfg(not(unix))]
pub(crate) fn open_regular(path: &Path) -> std::io::Result<(std::fs::File, std::fs::Metadata)> {
    let file = std::fs::File::open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(not_regular());
    }
    Ok((file, meta))
}

/// What [`open_regular`] answers for a path that is not a
/// regular file.
fn not_regular() -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidInput, "not a regular file")
}

/// What the boot scan read at an entry path (issue #708).
enum ScanRead {
    /// An entry, by its header: its MAC is checked at its
    /// first read (issue #803).
    Entry {
        key: String,
        groups: Vec<String>,
        written: Option<WriteStamp>,
        file_bytes: usize,
        mtime: std::time::SystemTime,
    },
    /// Nothing is there any more: a deletion got there first.
    Gone,
    /// Something this store cannot trust, and why: deleted on
    /// sight.
    Bad(&'static str),
}

/// The temp file a `put` writes before renaming into place.
/// The suffix is the process id plus a per-process counter:
/// the pid alone made every concurrent put of one key share
/// a single temp file, so two writers could interleave and
/// rename a torn write into place.
fn tmp_name(stem: &str) -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("{stem}.tmp-{}-{n}", std::process::id())
}

/// The scratch file [`probe_writable`] writes.
const PROBE_NAME: &str = ".crabcrop-write-probe";

/// One boot-time writability probe (issue #367): write a
/// scratch file into `dir` and remove it, so a directory
/// the process cannot write to (a read-only mount, an
/// unprivileged container user with no pre-created
/// directory) fails at store open with a clear message
/// instead of being discovered per request, silently, on
/// every put. The scratch name never matches the entry
/// scan's stem pattern and is removed on success anyway.
fn probe_writable(dir: &Path) -> std::io::Result<()> {
    let probe = dir.join(PROBE_NAME);
    std::fs::write(&probe, b"")?;
    let _ = std::fs::remove_file(&probe);
    Ok(())
}

/// The check's message for a directory the probe could not
/// write to.
fn not_writable(dir: &Path, e: &std::io::Error) -> String {
    format!(
        "the result storage directory {} is not writable: {e}",
        dir.display()
    )
}

impl DiskStore {
    /// Open (creating if needed) the store rooted at `dir`,
    /// indexing whatever entries a previous run left behind
    /// before it returns. `entry_key` is the cache entry MAC
    /// key (see [`crate::url::entry_key`]): a file that fails
    /// verification under it is indexed by its header, never
    /// served, and deleted at its first read (issue #803). The
    /// server starts its store with [`DiskStore::start`]
    /// instead, which does this on a thread of its own.
    pub fn open(dir: &Path, max_bytes: usize, entry_key: Vec<u8>) -> Result<Self, String> {
        let store = Self::unscanned(dir, max_bytes, entry_key);
        let (read, full) = store.check_dir()?;
        store.scan(read, full);
        // A volume with no room for the probe file is checked
        // again once the scan has made room (issue #777).
        match store.scan_report().phase {
            ScanPhase::Failed(e) => Err(e),
            _ => Ok(store),
        }
    }

    /// Start the store rooted at `dir` (issue #708): it is
    /// returned at once, and a thread of its own creates,
    /// probes and opens the directory, then scans it as
    /// [`DiskStore::open`] does. Until the directory has
    /// answered nothing is written, and until the scan ends an
    /// entry it has not indexed is a miss. The boot waits for
    /// both with [`DiskStore::wait_scan`] up to
    /// [`DiskStore::boot_deadline`], so a slow or hung disk
    /// holds it for [`BOOT_SCAN_WAIT`] at most.
    pub fn start(dir: &Path, max_bytes: usize, entry_key: Vec<u8>) -> Arc<Self> {
        let store = Arc::new(Self::unscanned(dir, max_bytes, entry_key));
        store.begin_scan();
        store
    }

    /// A store over `dir` that has not touched it: it writes
    /// nothing until a scan, inline or begun with
    /// [`DiskStore::begin_scan`], has checked the directory.
    pub(crate) fn unscanned(dir: &Path, max_bytes: usize, entry_key: Vec<u8>) -> Self {
        Self {
            dir: dir.to_path_buf(),
            max_bytes,
            entry_key: zeroize::Zeroizing::new(entry_key),
            inner: Mutex::new(Inner::new()),
            errors: std::sync::atomic::AtomicU64::new(0),
            permits: Arc::new(tokio::sync::Semaphore::new(DISK_OP_PERMITS)),
            drain_wake: tokio::sync::Notify::new(),
            progress: tokio::sync::watch::Sender::new(0),
            last_job_done_ms: AtomicU64::new(0),
            stall_log: StallLog::new("disk waits ran out"),
            write_log: StallLog::new("cache entry writes failed"),
            room_log: StallLog::new("writes made room on the full volume"),
            landings: AtomicU64::new(0),
            fruitless_writes: AtomicUsize::new(0),
            stop_log: StallLog::new("times writes stopped making room"),
            job_log: StallLog::new("background disk jobs failed"),
            boot: BootScan {
                started: std::time::Instant::now(),
                files: AtomicU64::new(0),
                deleted: AtomicU64::new(0),
                undeleted: AtomicU64::new(0),
                deleted_log: StallLog::new("entry files the boot scan deleted"),
                undeleted_log: StallLog::new("entry files the boot scan could not delete"),
                state: Mutex::new((ScanPhase::Checking, 0, 0, None)),
                changed: Condvar::new(),
                stop: AtomicBool::new(false),
            },
            unlinks_failed: AtomicU64::new(0),
            unlink_log: StallLog::new("entry file deletes failed"),
            unverified_log: StallLog::new("entry files that do not verify deleted by lookups"),
            #[cfg(target_os = "linux")]
            cached_reads: CachedReads::default(),
            #[cfg(test)]
            uncached: AtomicBool::new(false),
            #[cfg(test)]
            hold: Mutex::new(None),
            #[cfg(test)]
            room: Mutex::new(None),
        }
    }

    /// Check the directory and scan it on a thread of its own
    /// (see [`DiskStore::start`]). The thread enters the
    /// runtime this is called on, if any, so the deletions the
    /// scan queues start at once.
    pub(crate) fn begin_scan(self: &Arc<Self>) {
        let store = self.clone();
        let runtime = tokio::runtime::Handle::try_current().ok();
        let spawned = std::thread::Builder::new()
            .name(SCAN_THREAD.to_string())
            .spawn(move || {
                let _entered = runtime.as_ref().map(tokio::runtime::Handle::enter);
                match store.check_dir() {
                    Ok((read, full)) => {
                        store.scan(read, full);
                        store.kick();
                    }
                    Err(e) => store.end_scan(ScanPhase::Failed(e)),
                }
            });
        if let Err(e) = spawned {
            self.end_scan(ScanPhase::Failed(format!(
                "cannot start the result storage scan: {e}"
            )));
        }
    }

    /// Create, probe and open the directory, with the messages
    /// a boot that fails on them gives, and read its volume's
    /// block size. Once it answers, writes may land. A volume
    /// with no room for the probe file (issue #777), out of
    /// inodes or blocks or over its quota, has not answered yet:
    /// `true` says so, and the scan makes room before it does
    /// (see [`DiskStore::make_room_to_probe`]). A read-only or
    /// otherwise unwritable directory fails at once.
    fn check_dir(&self) -> Result<(std::fs::ReadDir, bool), String> {
        std::fs::create_dir_all(&self.dir)
            .map_err(|e| format!("cannot create the result storage directory: {e}"))?;
        let full = match self.probe() {
            Ok(()) => false,
            Err(e) if no_room(&e) => true,
            Err(e) => return Err(not_writable(&self.dir, &e)),
        };
        let read = std::fs::read_dir(&self.dir)
            .map_err(|e| format!("cannot read the result storage directory: {e}"))?;
        let block = volume_block(&self.dir);
        #[cfg(target_os = "linux")]
        self.cached_reads.check(&self.dir);
        {
            let mut inner = self.inner.lock().unwrap();
            inner.block = block;
            if let Some(scan) = inner.scan.as_mut() {
                scan.checked = !full;
            }
        }
        if !full {
            self.set_phase(ScanPhase::Scanning);
        }
        Ok((read, full))
    }

    /// The boot's writability probe (see [`probe_writable`]),
    /// with the hook a write runs.
    fn probe(&self) -> std::io::Result<()> {
        self.held(OpKind::Write, &self.dir.join(PROBE_NAME))?;
        probe_writable(&self.dir)
    }

    /// When the boot stops waiting for the directory check and
    /// the scan (issue #708).
    pub fn boot_deadline(&self) -> std::time::Instant {
        self.boot.started + BOOT_SCAN_WAIT
    }

    /// How far the boot scan has come.
    pub fn scan_report(&self) -> ScanReport {
        let state = self.boot.state.lock().unwrap();
        self.report(&state)
    }

    fn report(&self, state: &(ScanPhase, usize, usize, Option<std::time::Duration>)) -> ScanReport {
        let (phase, entries, bytes, took) = state;
        ScanReport {
            phase: phase.clone(),
            elapsed: took.unwrap_or_else(|| self.boot.started.elapsed()),
            files: self.boot.files.load(Ordering::Relaxed),
            entries: *entries,
            bytes: *bytes,
            deleted: self.boot.deleted.load(Ordering::Relaxed),
            undeleted: self.boot.undeleted.load(Ordering::Relaxed),
        }
    }

    /// Wait, blocking this thread, until the boot scan's phase
    /// meets `until` or `deadline` passes, and report how far it
    /// came (issue #708).
    pub fn wait_scan(
        &self,
        deadline: std::time::Instant,
        until: impl Fn(&ScanPhase) -> bool,
    ) -> ScanReport {
        let mut state = self.boot.state.lock().unwrap();
        loop {
            let now = std::time::Instant::now();
            if until(&state.0) || now >= deadline {
                return self.report(&state);
            }
            state = self
                .boot
                .changed
                .wait_timeout(state, deadline - now)
                .unwrap()
                .0;
        }
    }

    /// Stop the boot scan if it still runs (issue #708), for a
    /// shutdown: it indexes nothing more and deletes nothing
    /// more, and stops at the next file it reaches. A scan
    /// stuck in the kernel stops once the disk answers. Returns
    /// how many purges sent while it ran it holds, which it then
    /// never applies, so their bucket tombstones stay in force;
    /// `None` when no scan runs.
    pub fn stop_scan(&self) -> Option<usize> {
        self.boot.stop.store(true, Ordering::Relaxed);
        let inner = self.inner.lock().unwrap();
        inner.scan.as_ref().map(|scan| scan.purges.sent)
    }

    fn set_phase(&self, phase: ScanPhase) {
        self.boot.state.lock().unwrap().0 = phase;
        self.boot.changed.notify_all();
    }

    /// End the scan without indexing anything: stopped, or the
    /// directory check failed. Its state goes, so writes are no
    /// longer recorded, and after a failed check they are
    /// refused for good (see [`refuse_write`]). The purges it
    /// held are never applied (see [`ScanPurge`]).
    fn end_scan(&self, phase: ScanPhase) {
        if matches!(phase, ScanPhase::Failed(_)) {
            // Counted like a failed write, so a tier that cannot
            // write shows on /metrics (issue #367). The boot or
            // its watch logs the error.
            self.errors.fetch_add(1, Ordering::Relaxed);
        }
        {
            let mut inner = self.inner.lock().unwrap();
            if let Some(scan) = inner.scan.take()
                && !scan.checked
            {
                // The directory never answered: nothing may be
                // written to it.
                inner.unusable = true;
            }
        }
        let mut state = self.boot.state.lock().unwrap();
        *state = (phase, 0, 0, Some(self.boot.started.elapsed()));
        drop(state);
        self.boot.changed.notify_all();
    }

    /// Write failures so far (issue #367), surfaced on
    /// /metrics as `crabcrop_cache_tier_errors_total`.
    pub fn errors(&self) -> u64 {
        self.errors.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Count and log one write failure. The store stays
    /// best-effort (the write is dropped, the pipeline
    /// continues), but never silently (issue #367). The log has
    /// the first failure at once, then at most one line every
    /// 10 seconds with a count (issue #777).
    fn note_error(&self, what: &str) {
        self.errors
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if let Some(line) = self.write_log.note(monotonic_ms(), what) {
            stderr_line!("{line}");
        }
    }

    /// Count and log one failed run of a background job. It
    /// is retried; the log has the first failure at once, then
    /// at most one line every 10 seconds with a count.
    fn note_job_error(&self, what: &str) {
        self.errors
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if let Some(line) = self.job_log.note(monotonic_ms(), what) {
            stderr_line!("{line}");
        }
    }

    /// Write `data` to the temporary file `tmp` and rename it to
    /// `path`. A volume, or a quota, with no room for it (issue
    /// #777) is full, whatever the budget says, as a volume of
    /// small renders runs out of inodes first: the partial file
    /// goes, the least recently used entries make room for it
    /// (see [`DiskStore::make_room`]), and the write runs again, up
    /// to [`ROOM_TRIES`] times, as another write can take the room
    /// first. At capacity the store then holds what the volume
    /// holds, and nothing stays shrunk once the volume has room. A
    /// write that made room and still found none while no write
    /// landed counts toward [`FRUITLESS_WRITES`].
    /// `Err` holds which step failed, and how.
    fn write_into_place(
        &self,
        tmp: &Path,
        path: &Path,
        data: &[u8],
    ) -> Result<(), (&'static str, std::io::Error)> {
        let attempt = || {
            let written = self
                .held(OpKind::Write, tmp)
                .and_then(|()| std::fs::write(tmp, data))
                .map_err(|e| ("cannot write a cache entry", e))
                .and_then(|()| {
                    std::fs::rename(tmp, path)
                        .map_err(|e| ("cannot move a cache entry into place", e))
                });
            if written.is_err() {
                let _ = std::fs::remove_file(tmp);
            }
            written
        };
        let first = match attempt() {
            Err((what, e)) if no_room(&e) => (what, e),
            written => {
                if written.is_ok() {
                    self.landed();
                }
                return written;
            }
        };
        let landings = self.landings.load(Ordering::Relaxed);
        let mut last = first;
        let mut made_room = false;
        for _ in 0..ROOM_TRIES {
            if !self.make_room(data.len()) {
                break;
            }
            made_room = true;
            match attempt() {
                Ok(()) => {
                    self.landed();
                    let what = format!(
                        "the volume had no room for a cache entry ({}), so the oldest entries made room for it",
                        last.1
                    );
                    if let Some(line) = self.room_log.note(monotonic_ms(), &what) {
                        stderr_line!("{line}");
                    }
                    return Ok(());
                }
                Err((what, e)) if no_room(&e) => last = (what, e),
                Err(failed) => return Err(failed),
            }
        }
        // No write of the store's took the room this one made.
        if made_room && self.landings.load(Ordering::Relaxed) == landings {
            self.made_room_for_nothing();
        }
        Err(last)
    }

    /// Note a write that landed (issue #777): writes may make room
    /// again.
    fn landed(&self) {
        self.landings.fetch_add(1, Ordering::Relaxed);
        self.fruitless_writes.store(0, Ordering::Relaxed);
    }

    /// Note a write that made room on a full volume and still found
    /// none while no write landed (issue #777). The
    /// [`FRUITLESS_WRITES`]th in a row stops writes making room
    /// until one lands, and says so.
    fn made_room_for_nothing(&self) {
        if self.fruitless_writes.fetch_add(1, Ordering::Relaxed) + 1 == FRUITLESS_WRITES {
            let what = format!(
                "{FRUITLESS_WRITES} writes in a row made room on the full volume and still found none, so writes evict nothing until one lands"
            );
            if let Some(line) = self.stop_log.note(monotonic_ms(), &what) {
                stderr_line!("{line}");
            }
        }
    }

    /// Make room for a file of `bytes` on a volume that had none
    /// (issue #777): evict the least recently used entries, one
    /// at a time, and delete their files under their claims, the
    /// index lock let go for each delete, until the files deleted
    /// free the blocks it takes. An entry whose file another job
    /// holds is evicted with its deletion queued, which frees
    /// nothing yet, so it counts for nothing here. It stops early
    /// once [`FRUITLESS_DELETES`] deletes in a row fail, so a
    /// volume that refuses deletes does not have one write evict
    /// the whole tier. Returns whether a file was deleted.
    ///
    /// It evicts nothing, and the write goes as it did before
    /// writes made room, in three cases. While the boot scan runs:
    /// the files it has not indexed are what fills the volume, and
    /// it trims them to the budget once it indexes them. When the
    /// tier's files take fewer blocks than the write, as on a
    /// volume mostly full of other data: evicting them all would
    /// not make room. And once [`FRUITLESS_WRITES`] writes in a row
    /// made room for nothing, until a write lands.
    fn make_room(&self, bytes: usize) -> bool {
        if self.fruitless_writes.load(Ordering::Relaxed) >= FRUITLESS_WRITES {
            return false;
        }
        let mut freed = 0;
        let mut deleted = false;
        // Deletes in a row that failed.
        let mut fruitless = 0;
        let mut first = true;
        loop {
            let (next, block) = {
                let mut guard = self.inner.lock().unwrap();
                let inner = &mut *guard;
                let block = inner.block;
                let needed = in_blocks(bytes, block).max(block);
                let too_large = first && inner.block_bytes < needed;
                first = false;
                if inner.scan.is_some()
                    || too_large
                    || fruitless >= FRUITLESS_DELETES
                    || freed >= needed
                {
                    return deleted;
                }
                let mut next = None;
                while let Some((_, oldest)) = inner.order.pop_first() {
                    if let Some(record) = evict_entry(inner, &oldest)
                        && let Some(stem) =
                            claim_or_queue(inner, &oldest, &record.stem, &record.groups)
                    {
                        next = Some((oldest, stem, record.file_bytes));
                        break;
                    }
                }
                (next, block)
            };
            let Some((key, stem, file_bytes)) = next else {
                return deleted;
            };
            let _claim = FileClaim::inline(self, &key);
            if self.unlink(&self.file_for(&stem)) {
                deleted = true;
                fruitless = 0;
                freed += in_blocks(file_bytes, block).max(block);
            } else {
                fruitless += 1;
            }
        }
    }

    /// The room the volume has left (see [`volume_room`]), or the
    /// test's stand-in for it.
    fn room(&self) -> Option<Room> {
        #[cfg(test)]
        if let Some(room) = self.room.lock().unwrap().clone() {
            return room();
        }
        volume_room(&self.dir)
    }

    /// Count and log a blocking task that died before it
    /// could report its operation's result (issue #367):
    /// the operation degrades the way a failed store call
    /// does, but the failure is on the record.
    pub(crate) fn note_task_failure(&self, what: &str) {
        self.errors
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        stderr_line!("result storage: disk task failed: {what}");
    }

    /// Whether the index holds `key`, without touching
    /// the filesystem: the cheap pre-check the request
    /// path runs before paying for the blocking boundary
    /// (issue #347). The index mutex is never held across
    /// file I/O, so this is safe on a runtime worker; a
    /// race with a concurrent write or eviction only
    /// turns a hit into a miss.
    pub fn contains(&self, key: &str) -> bool {
        self.max_bytes != 0 && self.inner.lock().unwrap().entries.contains_key(key)
    }

    /// Count and log a disk wait that ran out (issue #572):
    /// the request went on without the disk. Every one counts
    /// on /metrics; the log has the first at once, then at
    /// most one line every 10 seconds with a count.
    pub(crate) fn note_stall(&self, stall: Stall) {
        self.errors
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if let Some(line) = self.stall_log.note(monotonic_ms(), stall.what()) {
            stderr_line!("{line}");
        }
    }

    /// A slot for one store operation (issue #347), waited
    /// for with no limit: the caller bounds the wait. `None`
    /// cannot happen; the semaphore is never closed.
    pub async fn permit(&self) -> Option<tokio::sync::OwnedSemaphorePermit> {
        self.permits.clone().acquire_owned().await.ok()
    }

    /// Store operations holding a slot right now.
    pub fn ops_in_flight(&self) -> usize {
        DISK_OP_PERMITS - self.permits.available_permits()
    }

    /// Run one store operation on tokio's blocking pool
    /// under `permit` and wait for its result (issue #347).
    /// The store is synchronous filesystem I/O; calling it
    /// from the request path directly would stall a runtime
    /// worker for the duration of the read or the write.
    /// `None` when the task died before reporting: the caller
    /// degrades to the operation's failure shape (a miss, a
    /// dropped write), the store's standing best-effort rule,
    /// with the failure counted through
    /// [`DiskStore::note_task_failure`]. The operation runs
    /// to its end even when the caller stops waiting: an
    /// operation stuck in the kernel cannot be cancelled. Work
    /// it queued is started on the blocking thread, so a
    /// caller that stopped waiting cannot lose it.
    pub async fn blocking_with<T, F>(
        self: &Arc<Self>,
        permit: tokio::sync::OwnedSemaphorePermit,
        op: F,
    ) -> Option<T>
    where
        F: FnOnce(&Arc<DiskStore>) -> T + Send + 'static,
        T: Send + 'static,
    {
        let store = self.clone();
        match tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let out = op(&store);
            store.kick();
            out
        })
        .await
        {
            Ok(value) => Some(value),
            Err(e) => {
                self.note_task_failure(&e.to_string());
                None
            }
        }
    }

    /// [`DiskStore::blocking_with`] after waiting for a slot
    /// with no limit: for tests and work no request waits on.
    pub async fn blocking<T, F>(self: &Arc<Self>, op: F) -> Option<T>
    where
        F: FnOnce(&DiskStore) -> T + Send + 'static,
        T: Send + 'static,
    {
        let permit = self.permit().await?;
        self.blocking_with(permit, move |store| op(store)).await
    }

    /// Index existing entry files, oldest first, so the LRU
    /// order approximates the previous run's. Files that do
    /// not parse are deleted on sight. When the entries found
    /// are charged more than the budget, the oldest are
    /// deleted until the rest fit, so the budget holds once the
    /// scan ends.
    ///
    /// Requests may be served while it runs (issue #708), so it
    /// reads every file first, leaving the index alone, and
    /// then indexes what it found in one step under the index
    /// lock, judging each file by what was done meanwhile (see
    /// [`ScanState`]). A file it deletes by key goes under the
    /// key's claim, like every other deletion, and one it
    /// deletes by name only once no write can rename into it,
    /// so neither removes a file a write put in place.
    ///
    /// On a volume that had no room for the probe file, `full`
    /// (issue #777), the directory has not answered: nothing is
    /// written while it reads, and before it indexes it deletes
    /// the oldest entries until the probe finds room.
    fn scan(&self, read: std::fs::ReadDir, full: bool) {
        let mut found: Vec<Scanned> = Vec::new();
        let mut overcharged: Vec<Scanned> = Vec::new();
        // A zero budget disables the store (reads and writes
        // already refuse); the scan then imposes no size cap of
        // its own.
        let cap = if self.max_bytes == 0 {
            usize::MAX
        } else {
            self.max_bytes
        };
        let block = self.inner.lock().unwrap().block;
        for entry in read.flatten() {
            if self.boot.stop.load(Ordering::Relaxed) {
                return self.end_scan(ScanPhase::Stopped);
            }
            let path = entry.path();
            let Some(stem) = path
                .file_stem()
                .and_then(|s| s.to_str())
                .filter(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
                .map(str::to_string)
            else {
                continue; // temp files and foreign files are ignored
            };
            if path.extension().and_then(|s| s.to_str()) != Some("bin") {
                continue;
            }
            self.boot.files.fetch_add(1, Ordering::Relaxed);
            let Ok(meta) = entry.metadata() else { continue };
            // Only `put` writes entries, and it writes regular
            // files (issue #545). Anything else here (a FIFO, a
            // socket, a device, a directory, a symlink) was put
            // there by someone else, and opening it can wait: a
            // FIFO holds open(2) until a writer appears, and its
            // length of 0 passes the size check below, so one
            // held the boot before the server listened. The
            // metadata comes from the directory entry and does
            // not follow a symlink, so nothing is opened. The
            // file is left in place, since the store did not
            // make it, and logged so the operator sees it.
            if !meta.is_file() {
                stderr_line!(
                    "result storage: skipping {}: not a regular file",
                    path.display()
                );
                continue;
            }
            // `put` never writes an entry larger than the
            // budget, so a bigger file was not written by
            // this build: delete it on sight instead of
            // reading it into memory to find out.
            if self.max_bytes > 0 && meta.len() > self.max_bytes as u64 {
                self.unlink_unknown(&stem, &path, "it is larger than the whole budget");
                continue;
            }
            match self.read_scanned(&path, cap) {
                ScanRead::Gone => {}
                ScanRead::Bad(why) => self.unlink_unknown(&stem, &path, why),
                // `put` writes each entry under its own key's
                // stem, so a copy under another name was put
                // there by someone else.
                ScanRead::Entry { key, .. } if key_stem(&key) != stem => {
                    self.unlink_unknown(&stem, &path, "it holds another key's entry");
                }
                ScanRead::Entry {
                    key,
                    groups,
                    written,
                    file_bytes,
                    mtime,
                } => {
                    let charge = entry_charge(&key, file_bytes, &groups, block);
                    // `put` never stores an entry charged more
                    // than the whole budget. One here was
                    // stored under a larger budget or by a
                    // build that charged the file alone, or its
                    // length and not its blocks, and keeping it
                    // would leave no room for any other entry.
                    let scanned = Scanned {
                        mtime,
                        key,
                        stem,
                        file_bytes,
                        charge,
                        groups,
                        written,
                    };
                    if self.max_bytes > 0 && charge > self.max_bytes {
                        overcharged.push(scanned);
                    } else {
                        found.push(scanned);
                    }
                }
            }
        }
        found.sort_by_key(|scanned| scanned.mtime);
        let held = match full {
            true => match self.make_room_to_probe(&mut found, &mut overcharged) {
                Ok(held) => held,
                Err(ended) => return self.end_scan(ended),
            },
            false => Vec::new(),
        };
        let Some((unlink, entries, bytes)) = self.index_scanned(found, overcharged, held) else {
            return self.end_scan(ScanPhase::Stopped);
        };
        for (key, stem, why) in unlink {
            let _claim = FileClaim::inline(self, &key);
            self.scan_unlink(&self.file_for(&stem), why);
        }
        let mut state = self.boot.state.lock().unwrap();
        *state = (
            ScanPhase::Done,
            entries,
            bytes,
            Some(self.boot.started.elapsed()),
        );
        drop(state);
        self.boot.changed.notify_all();
    }

    /// Make room for the boot's probe file on a volume that had
    /// none (issue #777), before the scan indexes what it found:
    /// delete the files it found, those charged more than the
    /// whole budget first, as they go anyway, then the oldest
    /// entries, one at a time, until the probe finds room. Then
    /// the directory has answered, and writes may land. Nothing
    /// is written meanwhile, so each file goes under its key's
    /// claim with no write to wait for. A file that a purge sent
    /// since the store started covers also gets a deletion queued
    /// that the purge holds, so one that cannot be deleted here is
    /// retried and the purge waits for it; the purges' holds are
    /// returned, for the scan to apply with the rest.
    ///
    /// The check fails with the probe's error, as for a directory
    /// the process may not write, when the probe fails another
    /// way, when no file is left, and when [`FRUITLESS_DELETES`]
    /// deletes in a row fail or free no room the volume reports: the
    /// volume is then full of something the entries cannot free,
    /// as when a snapshot keeps the blocks, a quota counts other
    /// files, or another writer takes the room, and the rest stay.
    /// `Err` holds how the scan ends instead.
    fn make_room_to_probe(
        &self,
        found: &mut Vec<Scanned>,
        overcharged: &mut Vec<Scanned>,
    ) -> Result<Vec<(Vec<usize>, u64)>, ScanPhase> {
        let mut oldest = 0;
        let mut held = Vec::new();
        // Deletes in a row that freed no room.
        let mut fruitless = 0;
        loop {
            let e = match self.probe() {
                Ok(()) => break,
                Err(e) if no_room(&e) => e,
                Err(e) => return Err(ScanPhase::Failed(not_writable(&self.dir, &e))),
            };
            if fruitless >= FRUITLESS_DELETES {
                return Err(ScanPhase::Failed(not_writable(&self.dir, &e)));
            }
            if self.boot.stop.load(Ordering::Relaxed) {
                return Err(ScanPhase::Stopped);
            }
            let (key, stem, groups) = match (overcharged.pop(), found.get(oldest)) {
                (Some(file), _) => (file.key, file.stem, file.groups),
                (None, Some(scanned)) => {
                    oldest += 1;
                    (
                        scanned.key.clone(),
                        scanned.stem.clone(),
                        scanned.groups.clone(),
                    )
                }
                (None, None) => return Err(ScanPhase::Failed(not_writable(&self.dir, &e))),
            };
            let claimed = {
                let mut guard = self.inner.lock().unwrap();
                let inner = &mut *guard;
                let covering = inner
                    .scan
                    .as_ref()
                    .map(|scan| scan.purges.covering(&key, &groups))
                    .unwrap_or_default();
                if !covering.is_empty() {
                    held.push((covering, queue_held_deletion(inner, &key, &stem)));
                }
                claim_or_queue(inner, &key, &stem, &groups)
            };
            if let Some(stem) = claimed {
                let before = self.room();
                let _claim = FileClaim::inline(self, &key);
                let why = "the volume had no room for the probe file";
                // A delete that fails frees no room either.
                let freed = self.scan_unlink(&self.file_for(&stem), why)
                    && before
                        .zip(self.room())
                        .is_none_or(|(before, after)| after.more_than(&before));
                fruitless = if freed { 0 } else { fruitless + 1 };
            }
        }
        found.drain(..oldest);
        if let Some(scan) = self.inner.lock().unwrap().scan.as_mut() {
            scan.checked = true;
        }
        self.set_phase(ScanPhase::Scanning);
        Ok(held)
    }

    /// The scan's one step under the index lock (issue #708):
    /// index what it found, oldest first and below every entry
    /// used since the store started, unless what was done while
    /// it read says otherwise (see [`judge_scanned`]), and delete
    /// the oldest until the budget holds, with the purges' holds
    /// of the deletions queued on a full volume (see
    /// [`DiskStore::make_room_to_probe`]). Returns the files to
    /// delete under the claims it took, each with why, and how
    /// many entries it indexed, charged how much;
    /// `None` when a shutdown stopped the scan first. That is
    /// checked under the lock, so the purges
    /// [`DiskStore::stop_scan`] reports as never applied are not
    /// applied.
    #[allow(clippy::type_complexity)]
    fn index_scanned(
        &self,
        found: Vec<Scanned>,
        overcharged: Vec<Scanned>,
        early: Vec<(Vec<usize>, u64)>,
    ) -> Option<(Vec<(String, String, &'static str)>, usize, usize)> {
        let mut unlink = Vec::new();
        let mut guard = self.inner.lock().unwrap();
        let inner = &mut *guard;
        if self.boot.stop.load(Ordering::Relaxed) {
            return None;
        }
        // From here on writes are not recorded: what they
        // replace is indexed.
        let scan = inner.scan.take().unwrap_or_default();
        let mut held: Vec<Vec<u64>> = vec![Vec::new(); scan.purges.holds.len()];
        for (covering, seq) in early {
            for at in covering {
                held[at].push(seq);
            }
        }
        for file in overcharged {
            let Scanned {
                key, stem, groups, ..
            } = file;
            if !matches!(
                judge_scanned(inner, &scan, &mut held, &key, &stem, &groups),
                Judged::Leave
            ) && let Some(stem) = claim_or_queue(inner, &key, &stem, &groups)
            {
                unlink.push((key, stem, "it is charged more than the whole budget"));
            }
        }
        let mut kept = Vec::with_capacity(found.len());
        for scanned in found {
            let judged = judge_scanned(
                inner,
                &scan,
                &mut held,
                &scanned.key,
                &scanned.stem,
                &scanned.groups,
            );
            match judged {
                Judged::Keep => kept.push(scanned),
                Judged::Delete => {
                    if let Some(stem) =
                        claim_or_queue(inner, &scanned.key, &scanned.stem, &scanned.groups)
                    {
                        unlink.push((
                            scanned.key,
                            stem,
                            "a copy of its key may have been written since the boot",
                        ));
                    }
                }
                Judged::Leave => {}
            }
        }
        // A directory filled under a larger budget, or by a
        // build that charged each entry its file alone, or its
        // length and not its blocks (issue #777), can hold more
        // than the budget. The oldest entries are the ones
        // `put` would evict first: delete them until the rest
        // fit beside what was written since the store started,
        // in one pass over the sorted list.
        let mut total: usize = kept.iter().map(|scanned| scanned.charge).sum();
        let mut over = 0;
        if self.max_bytes > 0 {
            while inner.total_bytes + total > self.max_bytes && over < kept.len() {
                total -= kept[over].charge;
                over += 1;
            }
        }
        for scanned in kept.drain(..over) {
            if let Some(stem) = claim_or_queue(inner, &scanned.key, &scanned.stem, &scanned.groups)
            {
                unlink.push((scanned.key, stem, "it is among the oldest past the budget"));
            }
        }
        let entries = kept.len();
        for (n, scanned) in kept.into_iter().enumerate() {
            let stamp = n as u64 + 1;
            inner.total_bytes += scanned.charge;
            inner.block_bytes += in_blocks(scanned.file_bytes, inner.block);
            inner.next_id += 1;
            let id = inner.next_id;
            inner.order.insert(stamp, scanned.key.clone());
            inner.entries.insert(
                scanned.key,
                Record {
                    stem: scanned.stem,
                    file_bytes: scanned.file_bytes,
                    charge: scanned.charge,
                    groups: scanned.groups,
                    written: scanned.written,
                    id,
                    owes_shared: false,
                    stamp,
                },
            );
        }
        for (hold, seqs) in scan.purges.holds.iter().zip(held) {
            let _ = hold.applied.set(seqs);
        }
        Some((unlink, entries, total))
    }

    /// Read the header of the file at an entry path for the boot
    /// scan, with the read hook a lookup runs (issue #803): its
    /// first [`SCAN_HEAD_BYTES`], parsed against the file's
    /// length, so the scan's time follows the number of files,
    /// not their bytes. A header that does not parse from them,
    /// as one longer than that does, is read whole, capped like
    /// any other entry read at `cap`, as the shared tier's purge
    /// walk does. The MAC is not checked here: it covers the
    /// payload, and every serving read checks it, so an entry
    /// that does not verify, one planted in the directory or
    /// written under an earlier secret, is indexed, never
    /// served, and deleted at its first read (see
    /// [`DiskStore::get_with_id`]). A file that is gone by the
    /// time it is opened is not deleted (issue #708): a write
    /// may have renamed one into place since.
    fn read_scanned(&self, path: &Path, cap: usize) -> ScanRead {
        let (mut file, meta) = match open_regular(path) {
            Ok(opened) => opened,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return ScanRead::Gone,
            Err(_) => return ScanRead::Bad("it cannot be opened as a regular file"),
        };
        let len = meta.len();
        let head = read_open_head(&mut file, len, cap);
        if self.held(OpKind::Read, path).is_err() {
            return ScanRead::Bad("it cannot be read");
        }
        let Some((mut data, whole)) = head else {
            return ScanRead::Bad("it cannot be read whole within the budget");
        };
        // The file's length: what the read found when it reached
        // the end, else what it was when it was opened, or more
        // if it has grown past that since.
        let total = if whole {
            data.len()
        } else {
            (len as usize).max(data.len())
        };
        let parsed = match parse_header_bytes(&data, total) {
            Some(header) => Some((header, total)),
            None if !whole => {
                if read_open_rest(file, &mut data, len, cap).is_none() {
                    return ScanRead::Bad("it cannot be read whole within the budget");
                }
                parse_header_bytes(&data, data.len()).map(|header| (header, data.len()))
            }
            None => None,
        };
        let Some((header, file_bytes)) = parsed else {
            return ScanRead::Bad("it is not an entry this build reads");
        };
        ScanRead::Entry {
            key: header.key,
            groups: header.groups,
            written: header.written,
            file_bytes,
            mtime: meta.modified().unwrap_or(std::time::SystemTime::UNIX_EPOCH),
        }
    }

    /// Delete the file at `path`, an entry path whose key the
    /// boot scan does not know (issue #708): one that cannot
    /// be an entry, for the reason `why`. While it goes, a
    /// write of a key with its stem writes nothing, so the
    /// deletion cannot remove a file the write renamed into
    /// place. A file at the stem of a key a write was begun for
    /// may be that write's, so it stays: a landed write
    /// replaced it, and otherwise the next boot deletes it.
    fn unlink_unknown(&self, stem: &str, path: &Path, why: &str) {
        {
            let mut inner = self.inner.lock().unwrap();
            if let Some(scan) = inner.scan.as_mut() {
                if scan.written.contains(stem) {
                    return;
                }
                scan.unlinking.insert(stem.to_string());
            }
        }
        self.scan_unlink(path, why);
        if let Some(scan) = self.inner.lock().unwrap().scan.as_mut() {
            scan.unlinking.remove(stem);
        }
    }

    /// Delete the entry file at `path` for the boot scan, for
    /// the reason `why`, under the claim or the stem the caller
    /// holds. The scan deleted silently (issue #708): every file
    /// it deletes now counts in its report, and every one it
    /// cannot delete counts in the tier's errors as well, and
    /// with the inline deletes that fail (issue #709) in
    /// `crabcrop_cache_disk_unlinks_failed_total`. It stays on
    /// disk, out of the index, until the next boot.
    /// Both are logged, each kind the first at once and then at
    /// most one line every 10 seconds with a count of the rest.
    /// A file already gone is neither. Returns whether it deleted
    /// the file.
    fn scan_unlink(&self, path: &Path, why: &str) -> bool {
        let mut deleted = false;
        let line = match self
            .held(OpKind::Unlink, path)
            .and_then(|()| std::fs::remove_file(path))
        {
            Ok(()) => {
                deleted = true;
                self.boot.deleted.fetch_add(1, Ordering::Relaxed);
                self.boot.deleted_log.note(
                    monotonic_ms(),
                    &format!("the boot scan deleted {}: {why}", path.display()),
                )
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => {
                self.boot.undeleted.fetch_add(1, Ordering::Relaxed);
                self.unlinks_failed.fetch_add(1, Ordering::Relaxed);
                self.errors.fetch_add(1, Ordering::Relaxed);
                self.boot.undeleted_log.note(
                    monotonic_ms(),
                    &format!(
                        "the boot scan cannot delete {} ({why}), which stays on disk until the next boot: {e}",
                        path.display()
                    ),
                )
            }
        };
        if let Some(line) = line {
            stderr_line!("{line}");
        }
        deleted
    }

    /// Run `hold` ahead of every entry read from now on, or
    /// stop with `None`.
    #[cfg(test)]
    pub(crate) fn set_read_hold(&self, hold: Option<Arc<dyn Fn() + Send + Sync>>) {
        self.set_hold(hold.map(|hold| -> TestHold {
            Arc::new(move |kind, _| {
                if kind == OpKind::Read {
                    hold();
                }
                Ok(())
            })
        }));
    }

    /// Run `hold` at every entry read, write and delete from
    /// now on, or stop with `None`. An `Err` fails that
    /// operation as the disk would.
    #[cfg(test)]
    pub(crate) fn set_hold(&self, hold: Option<TestHold>) {
        *self.hold.lock().unwrap() = hold;
    }

    /// Stand `room` in for the volume's room from now on, or go
    /// back to `statvfs` with `None`.
    #[cfg(test)]
    fn set_room(&self, room: Option<TestRoom>) {
        *self.room.lock().unwrap() = room;
    }

    /// The test hook for an operation of `kind`.
    #[cfg(test)]
    fn held(&self, kind: OpKind, path: &Path) -> std::io::Result<()> {
        // Cloned out first: the hook blocks, and the lock
        // must stay free for `set_hold`.
        let hold = self.hold.lock().unwrap().clone();
        match hold {
            Some(hold) => hold(kind, path),
            None => Ok(()),
        }
    }

    #[cfg(not(test))]
    fn held(&self, _kind: OpKind, _path: &Path) -> std::io::Result<()> {
        Ok(())
    }

    fn file_for(&self, stem: &str) -> PathBuf {
        self.dir.join(format!("{stem}.bin"))
    }

    /// Look up `key`, marking it most recently used. A corrupt
    /// or vanished file is a miss and is cleaned up, never
    /// served.
    pub fn get(&self, key: &str) -> Option<CachedImage> {
        let (image, id) = self.get_with_id(key)?;
        let mut inner = self.inner.lock().unwrap();
        if inner.entries.get(key).is_some_and(|record| record.id == id) {
            touch(&mut inner, key);
        }
        Some(image)
    }

    /// [`DiskStore::get_with_id`] from the page cache, for a
    /// request's own task (issue #797). On Linux, the copy is
    /// read when the kernel has all of it at hand, its path in
    /// the lookup cache and its bytes in the page cache, up to
    /// 64 KiB, and one of the reads' permits is free (see
    /// [`read_cached`]), and its MAC is checked as every read's
    /// is. Anything else is [`CachedRead::Wait`], a corrupt copy
    /// included: the caller reads it through a slot with
    /// [`DiskStore::get_with_id`], which cleans up as before.
    /// Elsewhere every read that finds a record waits. Recency
    /// is left alone, as there.
    pub fn get_cached(&self, key: &str) -> CachedRead {
        // A test that holds the disk's operations, or empties
        // the page cache, gets a read that waits.
        #[cfg(test)]
        let uncached = self.uncached.load(Ordering::Relaxed) || self.hold.lock().unwrap().is_some();
        #[cfg(not(test))]
        let uncached = false;
        #[cfg(target_os = "linux")]
        if !uncached && self.cached_reads.on.load(Ordering::Relaxed) {
            return self.read_cached_copy(key);
        }
        #[cfg(not(target_os = "linux"))]
        let _ = uncached;
        if self.contains(key) {
            CachedRead::Wait
        } else {
            CachedRead::Miss
        }
    }

    /// [`DiskStore::get_cached`]'s read on Linux.
    #[cfg(target_os = "linux")]
    fn read_cached_copy(&self, key: &str) -> CachedRead {
        if self.max_bytes == 0 {
            return CachedRead::Miss;
        }
        let (stem, id) = {
            let inner = self.inner.lock().unwrap();
            match inner.entries.get(key) {
                Some(record) => (record.stem.clone(), record.id),
                None => return CachedRead::Miss,
            }
        };
        let cap = CACHED_READ_MAX.min(self.max_bytes);
        let Some(data) = read_cached(&self.file_for(&stem), cap, &self.cached_reads) else {
            return CachedRead::Wait;
        };
        let Some((stored_key, mut image)) = parse_entry(&data, &self.entry_key) else {
            return CachedRead::Wait;
        };
        if stored_key != key {
            return CachedRead::Wait;
        }
        // As in `get_with_id`: a record removed or replaced
        // while the read ran may have been a purged copy's.
        let inner = self.inner.lock().unwrap();
        let Some(record) = inner.entries.get(key).filter(|record| record.id == id) else {
            return CachedRead::Miss;
        };
        image.groups = with_groups(&image.groups, &record.groups);
        CachedRead::Hit(image, id)
    }

    /// Test-only: from now on the page cache holds none of the
    /// entries (`true`), as for a disk that is stuck on every
    /// read, or holds them again (`false`).
    #[cfg(test)]
    pub(crate) fn set_uncached(&self, uncached: bool) {
        self.uncached.store(uncached, Ordering::Relaxed);
    }

    /// Test-only: whether [`DiskStore::get_cached`] still reads
    /// with no wait (issue #797): the directory check found the
    /// volume local, and no answer since has turned the reads
    /// off.
    #[cfg(all(test, target_os = "linux"))]
    pub(crate) fn reads_with_no_wait(&self) -> bool {
        self.cached_reads.on.load(Ordering::Relaxed)
    }

    /// Test-only: take every permit of the reads with no wait,
    /// as reads stuck in the kernel would hold them, until the
    /// permits are dropped.
    #[cfg(all(test, target_os = "linux"))]
    pub(crate) fn hold_cached_read_permits(&self) -> Vec<CachedReadPermit<'_>> {
        std::iter::from_fn(|| self.cached_reads.permit()).collect()
    }

    /// Test-only: the opens the reads with no wait have made.
    #[cfg(all(test, target_os = "linux"))]
    pub(crate) fn cached_read_opens(&self) -> usize {
        self.cached_reads.opens.load(Ordering::Relaxed)
    }

    /// Read the copy indexed under `key`, with its record id.
    /// The copy carries every group its record holds, also
    /// ones its file has not caught up with. A read whose
    /// record was removed or replaced while it ran is a miss
    /// (issue #572): its bytes may be a purged copy's. A
    /// corrupt or vanished file is a miss and is cleaned up,
    /// never served, and so is one that does not verify,
    /// which the boot scan indexes by its header alone (issue
    /// #803): its record goes with its charge, and its file
    /// is deleted, which is logged at a limited rate. Recency
    /// is left alone: only a hit that serves counts as a use
    /// (see [`DiskStore::learn_hit`]).
    pub fn get_with_id(&self, key: &str) -> Option<(CachedImage, u64)> {
        if self.max_bytes == 0 {
            return None;
        }
        let (stem, id) = {
            let inner = self.inner.lock().unwrap();
            let record = inner.entries.get(key)?;
            (record.stem.clone(), record.id)
        };
        let path = self.file_for(&stem);
        let data = read_capped(&path, self.max_bytes);
        // Whether the file is this key's entry by its header but
        // its MAC does not verify: forged, or written under an
        // earlier secret (issue #803).
        let mut unverified = false;
        let parsed = match self.held(OpKind::Read, &path) {
            Ok(()) => data.and_then(|data| {
                let parsed = parse_entry(&data, &self.entry_key);
                unverified = parsed.is_none()
                    && parse_header_bytes(&data, data.len()).is_some_and(|header| {
                        header.key == key
                            && !verify_entry_mac(
                                &self.entry_key,
                                &data[header.covered_start..],
                                &header.mac,
                            )
                    });
                parsed
            }),
            Err(_) => None,
        };
        let mut inner = self.inner.lock().unwrap();
        let record = inner.entries.get(key).filter(|record| record.id == id)?;
        match parsed {
            Some((stored_key, mut image)) if stored_key == key => {
                image.groups = with_groups(&image.groups, &record.groups);
                Some((image, id))
            }
            _ => {
                let claimed = evict_entry(&mut inner, key).and_then(|record| {
                    claim_or_queue(&mut inner, key, &record.stem, &record.groups)
                });
                drop(inner);
                if let Some(stem) = claimed {
                    let _claim = FileClaim::inline(self, key);
                    if self.unlink(&self.file_for(&stem))
                        && unverified
                        && let Some(line) = self.unverified_log.note_now(&format!(
                            "a lookup deleted {}: it does not verify under this server's secret",
                            path.display()
                        ))
                    {
                        stderr_line!("{line}");
                    }
                }
                None
            }
        }
    }

    /// The groups this process knows for `key`: its record's,
    /// or those of a write of it in flight that no purge
    /// doomed.
    pub fn known_groups(&self, key: &str) -> Option<Vec<String>> {
        if self.max_bytes == 0 {
            return None;
        }
        let inner = self.inner.lock().unwrap();
        match (inner.entries.get(key), inner.claims.get(key)) {
            (Some(record), _) => Some(record.groups.clone()),
            // A doomed write lands nothing: a purge covers its
            // groups.
            (
                None,
                Some(Claim::Write {
                    groups,
                    doomed: false,
                }),
            ) => Some(groups.clone()),
            _ => None,
        }
    }

    /// Record that a copy of `key` was served under `groups`
    /// (issue #572), with no file I/O: the index record learns
    /// them, or the write of the key in flight does. A record
    /// that grows is queued for the drain, which writes the
    /// groups into its file. `bucket` says what the bucket
    /// copy carries (see [`Bucket`]).
    pub fn learn_groups(&self, key: &str, groups: &[String], bucket: Bucket<'_>) -> Learned {
        if self.max_bytes == 0 {
            return Learned::Absent;
        }
        let mut inner = self.inner.lock().unwrap();
        learn_locked(&mut inner, key, groups, bucket)
    }

    /// [`DiskStore::learn_groups`] for the copy a disk hit
    /// read: `None` when the record is no longer the one read
    /// (`id`). A hit counts as a use. The record's debt to the
    /// bucket is cleared and returned in `owed`: the caller
    /// pays it with a write-back.
    pub fn learn_hit(&self, key: &str, id: u64, groups: &[String]) -> Option<HitLearn> {
        let mut guard = self.inner.lock().unwrap();
        let inner = &mut *guard;
        if !inner.entries.get(key).is_some_and(|record| record.id == id) {
            return None;
        }
        let learned = learn_locked(inner, key, groups, Bucket::Unknown);
        touch(inner, key);
        let record = inner.entries.get_mut(key)?;
        let owed = std::mem::take(&mut record.owes_shared);
        match learned {
            Learned::Indexed { grew, groups, .. } => Some(HitLearn { grew, owed, groups }),
            _ => None,
        }
    }

    /// Record that the bucket copy of `key` lacks groups copy
    /// `id`'s record holds (issue #709): a write-back that was
    /// to carry them was skipped, so the next disk hit sends
    /// them again. No-op when the record is gone or replaced.
    pub fn owe_shared(&self, key: &str, id: u64) {
        let mut inner = self.inner.lock().unwrap();
        if let Some(record) = inner.entries.get_mut(key)
            && record.id == id
        {
            record.owes_shared = true;
        }
    }

    /// Remove `key`'s record if it is still copy `id`, and
    /// queue its file's deletion, retried until it is done. No
    /// file I/O; the caller kicks the drain. A purge that
    /// covers the copy holds its tombstones for the deletion
    /// (see [`DiskStore::purge_waiting`]). Returns whether it
    /// was removed.
    pub fn forget_if(&self, key: &str, id: u64) -> bool {
        let mut inner = self.inner.lock().unwrap();
        if !inner.entries.get(key).is_some_and(|record| record.id == id) {
            return false;
        }
        if let Some(record) = evict_entry(&mut inner, key) {
            let inner = &mut *inner;
            inner
                .deletions
                .push_unheld(key, &record.stem, &record.groups, &mut inner.next_seq);
        }
        true
    }

    /// Start a write of `key` (issue #572). A key the index
    /// holds is never written again: its record learns
    /// `groups` and the plan is [`WritePlan::Held`]. A key
    /// another write is in flight for joins it with `groups`.
    /// A key whose file the drain holds, or a write that may
    /// not claim (`may_claim` false: a purge covers it), is
    /// [`WritePlan::Busy`]. Otherwise the key is claimed: the
    /// write lands through [`DiskStore::land`], and dropping
    /// the claim unregisters it.
    pub fn begin_write(
        self: &Arc<Self>,
        key: &str,
        groups: &[String],
        bucket: Bucket<'_>,
        may_claim: bool,
    ) -> WritePlan {
        if self.max_bytes == 0 {
            return WritePlan::Off;
        }
        let mut guard = self.inner.lock().unwrap();
        let inner = &mut *guard;
        if let Some(refused) = refuse_write(inner, key) {
            return refused;
        }
        if inner.entries.contains_key(key) {
            return WritePlan::Held(learn_locked(inner, key, groups, bucket));
        }
        match inner.claims.get_mut(key) {
            Some(Claim::Write { groups: held, .. }) => {
                *held = with_groups(held, groups);
                WritePlan::Joined
            }
            Some(Claim::File) => WritePlan::Busy,
            None if !may_claim => WritePlan::Busy,
            None => {
                inner.claims.insert(
                    key.to_string(),
                    Claim::Write {
                        groups: groups.to_vec(),
                        doomed: false,
                    },
                );
                WritePlan::Claimed(WriteClaim {
                    store: self.clone(),
                    key: key.to_string(),
                    landed: false,
                })
            }
        }
    }

    /// Land the write `claim` started: write `image` with
    /// every group learned meanwhile, index it, and evict
    /// least recently used entries until its charge fits. A
    /// write a purge doomed while it ran is deleted again and
    /// not indexed. `None` when nothing was indexed.
    pub fn land(&self, mut claim: WriteClaim, image: &CachedImage) -> Option<Landed> {
        claim.landed = true;
        self.land_claimed(&claim.key, image)
    }

    /// [`DiskStore::land`] for a key this store holds a write
    /// claim on. The claim goes on every path.
    fn land_claimed(&self, key: &str, image: &CachedImage) -> Option<Landed> {
        let release = ReleaseWrite { store: self, key };
        let (entry, block) = {
            let inner = self.inner.lock().unwrap();
            match inner.claims.get(key) {
                Some(Claim::Write {
                    groups,
                    doomed: false,
                }) if self.max_bytes != 0 => (
                    CachedImage {
                        groups: with_groups(&image.groups, groups),
                        ..image.clone()
                    },
                    inner.block,
                ),
                _ => return None,
            }
        };
        let data = serialize_entry(key, &entry, &self.entry_key);
        if entry_charge(key, data.len(), &entry.groups, block) > self.max_bytes {
            return None;
        }
        let stem = key_stem(key);
        let tmp = self.dir.join(tmp_name(&stem));
        if let Err((what, e)) = self.write_into_place(&tmp, &self.file_for(&stem), &data) {
            self.note_error(&format!("{what}: {e}"));
            return None;
        }
        std::mem::forget(release);
        let (landed, evicted) = {
            let mut guard = self.inner.lock().unwrap();
            let inner = &mut *guard;
            let claim = inner.claims.remove(key);
            let groups = match claim {
                Some(Claim::Write {
                    groups,
                    doomed: false,
                }) => Some(with_groups(&entry.groups, &groups)),
                _ => None,
            };
            // Groups learned while the file was written can charge
            // the entry more than the whole budget, which `put`
            // never stores: it goes like a doomed one.
            let fits = groups
                .as_ref()
                .map(|groups| entry_charge(key, data.len(), groups, inner.block))
                .filter(|charge| *charge <= self.max_bytes);
            match (groups, fits) {
                (Some(groups), Some(charge)) => {
                    // The rename replaced the file a queued
                    // deletion was for.
                    if inner.deletions.remove(key) {
                        inner.wake_deletion_waits();
                        self.progress.send_modify(|n| *n += 1);
                    }
                    if groups.len() > entry.groups.len() {
                        inner.rewrites.push(key, &stem, &mut inner.next_seq);
                    }
                    let evicted = evict_oldest(inner, charge, self.max_bytes);
                    inner.next_id += 1;
                    let id = inner.next_id;
                    inner.total_bytes += charge;
                    inner.block_bytes += in_blocks(data.len(), inner.block);
                    inner.clock += 1;
                    let stamp = inner.clock;
                    inner.order.insert(stamp, key.to_string());
                    inner.entries.insert(
                        key.to_string(),
                        Record {
                            stem: stem.clone(),
                            file_bytes: data.len(),
                            charge,
                            groups: groups.clone(),
                            written: entry.written,
                            id,
                            owes_shared: false,
                            stamp,
                        },
                    );
                    (Some(Landed { id, groups }), evicted)
                }
                _ => {
                    // Doomed, or past the budget: the file just
                    // written goes again, under the key's claim.
                    // The deletion a purge queued for it stays, so
                    // a failed unlink here is retried, and the
                    // purge's waits hold until the file is gone.
                    inner.claims.insert(key.to_string(), Claim::File);
                    (None, Vec::new())
                }
            }
        };
        if landed.is_none() {
            let _claim = FileClaim::inline(self, key);
            self.unlink(&self.file_for(&stem));
        }
        for (old_key, old_stem) in evicted {
            let _claim = FileClaim::inline(self, &old_key);
            self.unlink(&self.file_for(&old_stem));
        }
        landed
    }

    /// Store `image` under `key` at once, replacing any copy
    /// held, and keeping every group the old record had.
    /// Evicts least recently used entries until the new
    /// entry's charge fits the budget. The server writes
    /// through [`DiskStore::begin_write`] instead.
    pub fn put(&self, key: &str, image: &CachedImage) {
        if self.max_bytes == 0 {
            return;
        }
        {
            let mut inner = self.inner.lock().unwrap();
            if refuse_write(&mut inner, key).is_some() || inner.claims.contains_key(key) {
                return;
            }
            let groups = evict_entry(&mut inner, key)
                .map(|record| record.groups)
                .unwrap_or_default();
            inner.claims.insert(
                key.to_string(),
                Claim::Write {
                    groups,
                    doomed: false,
                },
            );
        }
        self.land_claimed(key, image);
    }

    /// Remove `key`'s record if it is still copy `id`, and
    /// delete its file now, or queue the deletion if another
    /// job holds the file. Returns whether it was removed.
    pub fn remove_copy(&self, key: &str, id: u64) -> bool {
        let claimed = {
            let mut inner = self.inner.lock().unwrap();
            if !inner.entries.get(key).is_some_and(|record| record.id == id) {
                return false;
            }
            let record = evict_entry(&mut inner, key);
            record.and_then(|record| claim_or_queue(&mut inner, key, &record.stem, &record.groups))
        };
        if let Some(stem) = claimed {
            let _claim = FileClaim::inline(self, key);
            self.unlink(&self.file_for(&stem));
        }
        true
    }

    /// Remove the single entry stored under `key`, if
    /// any: its index record and its file. Returns whether
    /// an entry was removed.
    pub fn remove(&self, key: &str) -> bool {
        let id = {
            let inner = self.inner.lock().unwrap();
            match inner.entries.get(key) {
                Some(record) => record.id,
                None => return false,
            }
        };
        self.remove_copy(key, id)
    }

    /// Remove every record `target` covers from the index at
    /// once, with no file I/O (issue #572), and queue their
    /// files' deletion. A write in flight that the purge
    /// covers is doomed: it lands nothing, and the deletion of
    /// the file it renames into place is queued with the
    /// others, so the purge's waits cover it. Returns how many
    /// records were removed, and the sequence numbers of the
    /// deletions this purge queued, for
    /// [`DiskStore::wait_deletions`]. The caller kicks the
    /// drain.
    pub fn purge(&self, target: &PurgeTarget) -> (usize, Range<u64>) {
        let (removed, seqs, _, _) = self.purge_queued(target);
        (removed, seqs)
    }

    /// [`DiskStore::purge`], with the deletions its bucket
    /// tombstones wait for: those it queued, those queued
    /// before it for keys whose write it doomed, and those of
    /// copies it covers that no purge held yet. A lookup or a
    /// landing that finds a copy under a running purge, while
    /// that purge's tombstone is still being written or after
    /// a restart, removes it and queues its deletion before the
    /// purge gets here; the purge takes that deletion over, so
    /// its tombstones stay in force until the file is gone.
    /// A purge sent while the boot scan runs waits for the scan
    /// to delete the files it covers too (issue #708).
    pub fn purge_waiting(self: &Arc<Self>, target: &PurgeTarget) -> (usize, DeletionWait) {
        let (removed, seqs, earlier, scan) = self.purge_queued(target);
        (
            removed,
            DeletionWait {
                store: self.clone(),
                seqs,
                earlier,
                scan,
            },
        )
    }

    /// [`DiskStore::purge`], plus the sequence numbers of the
    /// deletions queued before it that it holds its tombstones
    /// for: for keys whose write it doomed, and of copies it
    /// covers that no purge held yet, which it takes over. A
    /// key has one deletion queued at a time, so when it has
    /// one already, that one deletes the file the write renames
    /// into place, and the purge queues none of its own. While
    /// the boot scan runs, the purge is also handed to it, for
    /// the files it has not indexed yet (issue #708), and the
    /// last value is what the scan does for it.
    fn purge_queued(
        &self,
        target: &PurgeTarget,
    ) -> (usize, Range<u64>, Vec<u64>, Option<Arc<ScanPurge>>) {
        let mut earlier = Vec::new();
        let mut guard = self.inner.lock().unwrap();
        let inner = &mut *guard;
        let first = inner.next_seq + 1;
        let removed: Vec<(String, Record)> = inner
            .entries
            .extract_if(|key, record| target.covers(key, &record.groups))
            .collect();
        for (key, record) in &removed {
            inner.total_bytes -= record.charge;
            inner.block_bytes -= in_blocks(record.file_bytes, inner.block);
            inner.order.remove(&record.stamp);
            if inner
                .rewrites
                .jobs
                .get(key)
                .is_some_and(|job| job.running.is_none())
            {
                inner.rewrites.remove(key);
            }
            inner.deletions.push(key, &record.stem, &mut inner.next_seq);
        }
        let Inner {
            claims,
            deletions,
            next_seq,
            ..
        } = inner;
        for (key, claim) in claims.iter_mut() {
            if let Claim::Write { groups, doomed } = claim
                && target.covers(key, groups)
            {
                *doomed = true;
                match deletions.jobs.get(key) {
                    Some(job) => {
                        earlier.push(job.seq);
                        deletions.unheld.remove(key);
                    }
                    None => deletions.push(key, &key_stem(key), next_seq),
                }
            }
        }
        let KeyQueue { jobs, unheld, .. } = deletions;
        for (key, _) in unheld.extract_if(|key, groups| target.covers(key, groups)) {
            if let Some(job) = jobs.get(&key) {
                earlier.push(job.seq);
            }
        }
        let scan = inner.scan.as_mut().map(|scan| scan.purges.add(target));
        (removed.len(), first..inner.next_seq + 1, earlier, scan)
    }

    /// Remove every entry for `base`: the bare key plus its
    /// `#`-suffixed variants (Accept class, DPR). Returns how
    /// many entries were removed. Their files are deleted
    /// before it returns: for tests.
    #[cfg(test)]
    pub fn purge_matching(&self, base: &str) -> usize {
        let (removed, _) = self.purge(&PurgeTarget::Key(base.to_string()));
        self.drain_now();
        removed
    }

    /// Remove every entry belonging to `group` (RFC 9875
    /// grouped invalidation), as [`DiskStore::purge_matching`]
    /// does: for tests.
    #[cfg(test)]
    pub fn purge_group(&self, group: &str) -> usize {
        let (removed, _) = self.purge(&PurgeTarget::Group(group.to_string()));
        self.drain_now();
        removed
    }

    /// Remove every entry whose result derives from `source`,
    /// as [`DiskStore::purge_matching`] does: for tests.
    #[cfg(test)]
    pub fn purge_source(&self, source: &str) -> usize {
        let (removed, _) = self.purge(&PurgeTarget::Source(source.to_string()));
        self.drain_now();
        removed
    }

    /// Start background jobs for queued work (issue #572), up
    /// to [`DRAIN_JOBS`] at once, and wake one that waits: a
    /// task for each job that can run and has no task free for
    /// it. Jobs waiting out a backoff need one task that runs
    /// no job to wait for them, since a task running one can be
    /// stuck in the kernel: one starts when every task runs a
    /// job. Without a runtime the work stays queued.
    pub fn kick(self: &Arc<Self>) {
        let (spawn, ready) = {
            let mut inner = self.inner.lock().unwrap();
            let ready = inner.rewrites.ready() + inner.deletions.ready();
            let running = inner.rewrites.running + inner.deletions.running;
            let later = inner.rewrites.next_due().is_some() || inner.deletions.next_due().is_some();
            let spawn = inner.workers < DRAIN_JOBS
                && (ready + running > inner.workers || (inner.workers == running && later));
            if spawn {
                inner.workers += 1;
            }
            (spawn, ready > 0)
        };
        if ready {
            self.drain_wake.notify_one();
        }
        if spawn {
            match tokio::runtime::Handle::try_current() {
                Ok(runtime) => {
                    let store = self.clone();
                    drop(runtime.spawn(async move { store.drain().await }));
                }
                Err(_) => self.inner.lock().unwrap().workers -= 1,
            }
        }
    }

    /// One background drain task: take a disk slot, then a
    /// job, run it, and go on until no job is left. The slot
    /// comes first, so a job's claim is held only while its
    /// file operation can run. A job whose retry time has not
    /// come is waited for by one task that runs no job: a task
    /// running one can be stuck in the kernel.
    async fn drain(self: Arc<Self>) {
        let mut worker = Worker {
            store: &self,
            counted: true,
        };
        loop {
            let Some(permit) = self.permit().await else {
                return;
            };
            let (next, dropped, backoff) = {
                let mut inner = self.inner.lock().unwrap();
                let mut dropped = false;
                let next = next_job(&mut inner, false, &mut dropped);
                if matches!(next, Next::Empty) {
                    inner.workers -= 1;
                    worker.counted = false;
                }
                let backoff =
                    inner.rewrites.next_due().is_some() || inner.deletions.next_due().is_some();
                (next, dropped, backoff)
            };
            if dropped {
                self.progress.send_modify(|n| *n += 1);
            }
            match next {
                Next::Job(job) => {
                    // When this was the task waiting for a retry,
                    // another one waits for it now.
                    if backoff {
                        self.kick();
                    }
                    let claim = FileClaim::job(self.clone(), &job.key, job.kind);
                    let _ = self
                        .blocking_with(permit, move |store| store.run_job(claim, &job))
                        .await;
                }
                Next::Wait(until) => {
                    drop(permit);
                    {
                        let mut inner = self.inner.lock().unwrap();
                        let running = inner.rewrites.running + inner.deletions.running;
                        if inner.workers > running + 1 {
                            // Another task that runs no job waits
                            // instead. Wake it, so it waits for the
                            // earliest retry, this one's included.
                            inner.workers -= 1;
                            worker.counted = false;
                            drop(inner);
                            self.drain_wake.notify_one();
                            return;
                        }
                    }
                    let woken = self.drain_wake.notified();
                    match until {
                        Some(until) => {
                            let _ = tokio::time::timeout_at(until.into(), woken).await;
                        }
                        None => woken.await,
                    }
                }
                Next::Empty => return,
            }
        }
    }

    /// Run one job on a blocking thread, holding its claim.
    fn run_job<S: std::ops::Deref<Target = DiskStore>>(
        &self,
        mut claim: FileClaim<S>,
        job: &Taken,
    ) {
        let path = self.file_for(&job.stem);
        match job.kind {
            JobKind::Delete => {
                match self
                    .held(OpKind::Unlink, &path)
                    .and_then(|()| std::fs::remove_file(&path))
                {
                    Ok(()) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => {
                        // The claim's drop queues it again.
                        self.note_job_error(&format!("cannot delete a purged cache entry: {e}"));
                        return;
                    }
                }
                self.inner.lock().unwrap().deletions.finish(&job.key, false);
                claim.done = true;
            }
            JobKind::Rewrite => {
                if self.rewrite(&job.key, &job.stem, job.id) {
                    claim.done = true;
                }
            }
        }
    }

    /// Write the record's groups into `key`'s file, keeping
    /// its bytes, ETag and stamp. Returns false when the job
    /// failed and runs again later.
    fn rewrite(&self, key: &str, stem: &str, id: u64) -> bool {
        let path = &self.file_for(stem);
        let data = read_capped(path, self.max_bytes);
        let parsed = match self.held(OpKind::Read, path) {
            Ok(()) => data.and_then(|data| parse_entry(&data, &self.entry_key)),
            Err(e) => {
                self.note_job_error(&format!("cannot read a cache entry to add its groups: {e}"));
                return false;
            }
        };
        let Some((_, mut image)) = parsed.filter(|(stored, _)| stored == key) else {
            // Corrupt or gone: a copy that cannot carry its
            // groups does not stay.
            self.drop_copy(key, id, path);
            return true;
        };
        let (groups, block) = {
            let mut inner = self.inner.lock().unwrap();
            match inner.entries.get(key).filter(|record| record.id == id) {
                Some(record) => (record.groups.clone(), inner.block),
                None => {
                    inner.rewrites.finish(key, false);
                    return true;
                }
            }
        };
        if groups.iter().all(|g| image.groups.contains(g)) {
            self.inner.lock().unwrap().rewrites.finish(key, false);
            return true;
        }
        image.groups = with_groups(&image.groups, &groups);
        let data = serialize_entry(key, &image, &self.entry_key);
        if entry_charge(key, data.len(), &image.groups, block) > self.max_bytes {
            self.drop_copy(key, id, path);
            return true;
        }
        let tmp = self.dir.join(tmp_name(stem));
        if let Err((_, e)) = self.write_into_place(&tmp, path, &data) {
            self.note_job_error(&format!("cannot add cache groups to a cache entry: {e}"));
            return false;
        }
        let mut guard = self.inner.lock().unwrap();
        let inner = &mut *guard;
        match inner.entries.get_mut(key).filter(|record| record.id == id) {
            Some(record) => {
                inner.block_bytes = inner.block_bytes - in_blocks(record.file_bytes, inner.block)
                    + in_blocks(data.len(), inner.block);
                record.file_bytes = data.len();
                let charge = entry_charge(key, record.file_bytes, &record.groups, inner.block);
                inner.total_bytes = inner.total_bytes - record.charge + charge;
                record.charge = charge;
                let again = record.groups.iter().any(|g| !image.groups.contains(g));
                inner.rewrites.finish(key, again);
            }
            None => {
                // A purge or an eviction removed the record
                // while the file was rewritten: the file is
                // this job's, under its claim. The job runs
                // until it is deleted, so a delete stuck in the
                // kernel counts as a running job.
                drop(guard);
                self.unlink(path);
                self.inner.lock().unwrap().rewrites.finish(key, false);
            }
        }
        true
    }

    /// Evict copy `id` of `key` and delete its file, under the
    /// claim the caller holds.
    fn drop_copy(&self, key: &str, id: u64, path: &Path) {
        {
            let mut inner = self.inner.lock().unwrap();
            if inner.entries.get(key).is_some_and(|record| record.id == id) {
                evict_entry(&mut inner, key);
            }
        }
        self.unlink(path);
        self.inner.lock().unwrap().rewrites.finish(key, false);
    }

    /// Delete an entry file under the claim the caller holds,
    /// best-effort: a file left behind by a failure is one the
    /// next boot indexes again or deletes as corrupt. A failure
    /// is no longer silent (issue #709): it counts in
    /// `crabcrop_cache_disk_unlinks_failed_total` and the
    /// tier's errors, and is logged, the first at once and then
    /// at most one line every 10 seconds. A file already gone
    /// is no failure. Returns whether it deleted the file.
    fn unlink(&self, path: &Path) -> bool {
        match self
            .held(OpKind::Unlink, path)
            .and_then(|()| std::fs::remove_file(path))
        {
            Ok(()) => return true,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                self.unlinks_failed.fetch_add(1, Ordering::Relaxed);
                self.errors.fetch_add(1, Ordering::Relaxed);
                let line = format!(
                    "cannot delete a cache entry file; it stays on disk, out of the index, until the next boot finds it: {e}"
                );
                if let Some(line) = self.unlink_log.note_now(&line) {
                    stderr_line!("{line}");
                }
            }
        }
        false
    }

    /// Deletes of entry files that failed so far, inline (issue
    /// #709) or the boot scan's (issue #708), surfaced on
    /// /metrics as `crabcrop_cache_disk_unlinks_failed_total`.
    pub fn unlinks_failed(&self) -> u64 {
        self.unlinks_failed.load(Ordering::Relaxed)
    }

    /// Run every queued job now, on this thread, retry times
    /// ignored: for tests, which may have no runtime.
    #[cfg(test)]
    pub(crate) fn drain_now(&self) {
        loop {
            let next = next_job(&mut self.inner.lock().unwrap(), true, &mut false);
            let Next::Job(job) = next else { return };
            let claim = FileClaim::job(self, &job.key, job.kind);
            self.run_job(claim, &job);
        }
    }

    /// Run the next queued job now, on this thread: for
    /// tests. Returns whether there was one.
    #[cfg(test)]
    pub(crate) fn run_one_job(&self) -> bool {
        let next = next_job(&mut self.inner.lock().unwrap(), true, &mut false);
        let Next::Job(job) = next else { return false };
        let claim = FileClaim::job(self, &job.key, job.kind);
        self.run_job(claim, &job);
        true
    }

    /// The keys the index holds: for tests.
    #[cfg(test)]
    pub(crate) fn keys(&self) -> Vec<String> {
        self.inner.lock().unwrap().entries.keys().cloned().collect()
    }

    /// Wait until the background jobs that have not failed
    /// are done, or until `deadline` (issue #572), and report
    /// what is left. A job that keeps failing is not waited
    /// for: it would hold every shutdown to its whole grace.
    pub async fn settle(self: &Arc<Self>, deadline: tokio::time::Instant) -> Backlog {
        self.kick();
        let mut progress = self.progress.subscribe();
        loop {
            let busy = {
                let inner = self.inner.lock().unwrap();
                inner.rewrites.busy() || inner.deletions.busy()
            };
            if !busy
                || tokio::time::timeout_at(deadline, progress.changed())
                    .await
                    .is_err()
            {
                return self.backlog();
            }
        }
    }

    /// Wait until the deletions a purge queued (`seqs`) are
    /// done (issue #572), or until none of them has finished for
    /// `idle`, or `cap` has passed in all, and say which (see
    /// [`Waited`]): a disk that stops answering, a slow one, or
    /// one busy with other jobs that come first. Deletions that
    /// failed are not waited for; they are retried and counted.
    /// Only these deletions wake the wait, and each one counts
    /// down what it waits for at a constant cost, so other jobs
    /// ending do not restart the idle time, and neither many
    /// waits nor one purge of many files slows the drain.
    pub async fn wait_deletions(
        self: &Arc<Self>,
        seqs: Range<u64>,
        idle: std::time::Duration,
        cap: std::time::Duration,
    ) -> Waited {
        let count = Arc::new(DeletionCount::default());
        let mut left = {
            let mut guard = self.inner.lock().unwrap();
            let inner = &mut *guard;
            // What ended before this wait is counted out here,
            // so it must not reach the new count as well.
            inner.wake_deletion_waits();
            let left = inner.deletions.count_in(&seqs);
            if left == 0 {
                return Waited::Done;
            }
            count.left.store(left, Ordering::Relaxed);
            inner
                .deletion_waits
                .entry(seqs.start)
                .or_default()
                .push((seqs.end, count.clone()));
            left
        };
        let _registered = DeletionWaitEntry {
            store: self,
            start: seqs.start,
            count: &count,
        };
        self.kick();
        let started = tokio::time::Instant::now();
        let end = started + cap;
        let mut quiet_until = started + idle;
        loop {
            if tokio::time::timeout_at(quiet_until.min(end), count.wake.notified())
                .await
                .is_err()
            {
                return self.stopped_waiting(&seqs, idle);
            }
            let now_left = count.left.load(Ordering::Relaxed);
            if now_left == 0 {
                return Waited::Done;
            }
            if now_left < left {
                left = now_left;
                quiet_until = tokio::time::Instant::now() + idle;
            }
        }
    }

    /// Why a wait on the deletions in `seqs` ran out: the disk
    /// stalled when no background job finished for `idle`, or
    /// when one of these deletions has run for half that long,
    /// which no working disk takes for one deletion. Otherwise
    /// the disk works, and they wait their turn behind other
    /// jobs.
    fn stopped_waiting(&self, seqs: &Range<u64>, idle: std::time::Duration) -> Waited {
        let idle_ms = u64::try_from(idle.as_millis()).unwrap_or(u64::MAX);
        let done_ms = self.last_job_done_ms.load(Ordering::Relaxed);
        if done_ms == 0 || monotonic_ms().saturating_sub(done_ms) >= idle_ms {
            return Waited::Stalled;
        }
        let stuck = std::time::Instant::now()
            .checked_sub(idle / 2)
            .is_some_and(|since| {
                self.inner
                    .lock()
                    .unwrap()
                    .deletions
                    .running_since(seqs, since)
            });
        if stuck {
            Waited::Stalled
        } else {
            Waited::Behind
        }
    }

    /// Whether a deletion in `seqs` is still queued, failed or
    /// not.
    pub fn deletions_pending(&self, seqs: &Range<u64>) -> bool {
        self.inner.lock().unwrap().deletions.any_in(seqs)
    }

    /// What background work is left (issue #572). Scans the
    /// queues and the index: for shutdown and tests, never
    /// for /metrics.
    pub fn backlog(&self) -> Backlog {
        let inner = self.inner.lock().unwrap();
        let failing = inner.rewrites.failing + inner.deletions.failing;
        Backlog {
            behind: inner.rewrites.len(),
            deletions: inner.deletions.len(),
            failing,
            owed: inner
                .entries
                .values()
                .filter(|record| record.owes_shared)
                .count(),
        }
    }

    /// Entries whose file lacks groups its record has, and
    /// deleted entries whose file is still there: queue
    /// lengths, cheap enough for every /metrics scrape.
    pub fn queued(&self) -> (usize, usize) {
        let inner = self.inner.lock().unwrap();
        (inner.rewrites.len(), inner.deletions.len())
    }

    /// (entries, total charge) currently indexed, for the boot
    /// log line.
    pub fn stats(&self) -> (usize, usize) {
        let inner = self.inner.lock().unwrap();
        (inner.entries.len(), inner.total_bytes)
    }
}

pub(crate) fn key_stem(key: &str) -> String {
    hex::encode(Sha256::digest(key.as_bytes()))
}

/// Mark `key`'s entry, if there is one, as used now: its key
/// moves to a new stamp at the back of the order (issue #708).
fn touch(inner: &mut Inner, key: &str) {
    inner.clock += 1;
    let stamp = inner.clock;
    let Inner { entries, order, .. } = inner;
    if let Some(record) = entries.get_mut(key) {
        let before = std::mem::replace(&mut record.stamp, stamp);
        if let Some(key) = order.remove(&before) {
            order.insert(stamp, key);
        }
    }
}

/// Remove `key`'s record from the index, with its charge,
/// its recency and a rewrite queued for it.
fn evict_entry(inner: &mut Inner, key: &str) -> Option<Record> {
    let record = inner.entries.remove(key)?;
    inner.total_bytes -= record.charge;
    inner.block_bytes -= in_blocks(record.file_bytes, inner.block);
    inner.order.remove(&record.stamp);
    if inner
        .rewrites
        .jobs
        .get(key)
        .is_some_and(|job| job.running.is_none())
    {
        inner.rewrites.remove(key);
    }
    Some(record)
}

/// Evict the least recently used entries, the first in the
/// order (issue #708), until `room` more bytes fit `budget`,
/// and return the key of each whose file the caller deletes
/// under the claim taken for it, with its stem. Another's
/// deletion is queued (see [`claim_or_queue`]).
fn evict_oldest(inner: &mut Inner, room: usize, budget: usize) -> Vec<(String, String)> {
    let mut evicted = Vec::new();
    while inner.total_bytes + room > budget {
        let Some((_, oldest)) = inner.order.pop_first() else {
            break;
        };
        if let Some(record) = evict_entry(inner, &oldest)
            && let Some(stem) = claim_or_queue(inner, &oldest, &record.stem, &record.groups)
        {
            evicted.push((oldest, stem));
        }
    }
    evicted
}

/// Claim the file at `stem` of a copy of `key` in `groups`,
/// just evicted or never indexed, for an inline delete and
/// return its stem, or, when another job holds it, queue the
/// deletion.
fn claim_or_queue(inner: &mut Inner, key: &str, stem: &str, groups: &[String]) -> Option<String> {
    if inner.claims.contains_key(key) {
        inner
            .deletions
            .push_unheld(key, stem, groups, &mut inner.next_seq);
        return None;
    }
    inner.claims.insert(key.to_string(), Claim::File);
    Some(stem.to_string())
}

/// Why a write of `key` may not go on (issue #708):
/// [`WritePlan::Off`] for a directory that never answered or
/// failed its check, and [`WritePlan::Busy`] before the
/// directory has answered or while the scan deletes a file at
/// the key's stem by name. While the scan runs, the write is
/// recorded for it whether it goes on or not: the copy it was
/// for serves from memory either way, under groups a file the
/// scan read for the key may lack.
fn refuse_write(inner: &mut Inner, key: &str) -> Option<WritePlan> {
    if inner.unusable {
        return Some(WritePlan::Off);
    }
    let scan = inner.scan.as_mut()?;
    let stem = key_stem(key);
    let busy = !scan.checked || scan.unlinking.contains(&stem);
    scan.written.insert(&stem);
    busy.then_some(WritePlan::Busy)
}

/// What the boot scan does with a file it read (issue #708).
enum Judged {
    /// Index it.
    Keep,
    /// Delete it under its key's claim.
    Delete,
    /// Nothing: another copy or a queued deletion has it.
    Leave,
}

/// Judge the file the boot scan read at `stem` for a copy of
/// `key` in `groups` by what was done while the scan read
/// (issue #708), under the index lock. An indexed key's
/// record is a write's copy, which replaced the file. A purge
/// sent since the store started that covers the copy gets the
/// file's deletion queued, and its tombstones wait for it,
/// in `held` by purge. A key whose deletion is queued already
/// goes with that. A key a write was begun for, or that a job
/// holds, has a copy that counts more than this one, landed,
/// in flight, or in memory with groups this file lacks: the
/// file goes.
fn judge_scanned(
    inner: &mut Inner,
    scan: &ScanState,
    held: &mut [Vec<u64>],
    key: &str,
    stem: &str,
    groups: &[String],
) -> Judged {
    if inner.entries.contains_key(key) {
        return Judged::Leave;
    }
    let covering = scan.purges.covering(key, groups);
    if !covering.is_empty() {
        let seq = queue_held_deletion(inner, key, stem);
        for at in covering {
            held[at].push(seq);
        }
        return Judged::Leave;
    }
    if inner.deletions.jobs.contains_key(key) {
        return Judged::Leave;
    }
    if scan.written.contains(stem) || inner.claims.contains_key(key) {
        return Judged::Delete;
    }
    Judged::Keep
}

/// Queue the deletion of `key`'s file at `stem` for a purge
/// that holds its tombstones for it, and return its sequence
/// number: that of the deletion queued already, if any, which
/// the purge then holds instead.
fn queue_held_deletion(inner: &mut Inner, key: &str, stem: &str) -> u64 {
    let Inner {
        deletions,
        next_seq,
        ..
    } = inner;
    if let Some(job) = deletions.jobs.get(key) {
        let seq = job.seq;
        deletions.unheld.remove(key);
        return seq;
    }
    deletions.push(key, stem, next_seq);
    *next_seq
}

/// `existing` with `extra` added. Unchanged, order and all,
/// when it holds them already; otherwise the sorted union
/// every tier stores.
fn with_groups(existing: &[String], extra: &[String]) -> Vec<String> {
    if extra.iter().all(|g| existing.contains(g)) {
        existing.to_vec()
    } else {
        crate::cache::union_groups(existing, extra)
    }
}

/// [`DiskStore::learn_groups`] under the index lock.
fn learn_locked(inner: &mut Inner, key: &str, groups: &[String], bucket: Bucket<'_>) -> Learned {
    if let Some(record) = inner.entries.get_mut(key) {
        let merged = with_groups(&record.groups, groups);
        let grew = merged.len() > record.groups.len();
        if grew {
            record.groups = merged;
            let charge = entry_charge(key, record.file_bytes, &record.groups, inner.block);
            inner.total_bytes = inner.total_bytes - record.charge + charge;
            record.charge = charge;
            if matches!(bucket, Bucket::Skipped) {
                record.owes_shared = true;
            }
            inner.rewrites.push(key, &record.stem, &mut inner.next_seq);
            // A record that grows is used now.
            inner.clock += 1;
            let stamp = inner.clock;
            let before = std::mem::replace(&mut record.stamp, stamp);
            if let Some(key) = inner.order.remove(&before) {
                inner.order.insert(stamp, key);
            }
        }
        if matches!(bucket, Bucket::Lacks) {
            record.owes_shared = true;
        }
        if let Bucket::Carries(carried) = bucket
            && record.groups.iter().all(|g| carried.contains(g))
        {
            record.owes_shared = false;
        }
        return Learned::Indexed {
            grew,
            groups: record.groups.clone(),
            written: record.written,
            id: record.id,
        };
    }
    if let Some(Claim::Write { groups: held, .. }) = inner.claims.get_mut(key) {
        *held = with_groups(held, groups);
        return Learned::InFlight;
    }
    Learned::Absent
}

/// What a drain task does next.
enum Next {
    /// Run this job; its key is claimed.
    Job(Taken),
    /// Nothing can run yet: wait until the earliest retry, or
    /// with `None` until a claim is released.
    Wait(Option<std::time::Instant>),
    /// Nothing is queued that is not running.
    Empty,
}

/// A job taken off a queue, its key claimed.
struct Taken {
    key: String,
    stem: String,
    /// The record a rewrite is for.
    id: u64,
    kind: JobKind,
}

/// Take the next job that can run, claiming its key:
/// deletions first, since a purge waits for them. A key
/// another job or write holds is passed over until released.
/// `now_for_all` runs jobs whose retry time has not come.
/// `dropped` is set when a queued deletion was dropped.
fn next_job(inner: &mut Inner, now_for_all: bool, dropped: &mut bool) -> Next {
    let next = take_next_job(inner, now_for_all, dropped);
    if *dropped {
        inner.wake_deletion_waits();
    }
    next
}

/// [`next_job`] before the waits on dropped deletions are
/// woken.
fn take_next_job(inner: &mut Inner, now_for_all: bool, dropped: &mut bool) -> Next {
    let now = std::time::Instant::now();
    let mut blocked = false;
    let Inner {
        entries,
        claims,
        rewrites,
        deletions,
        ..
    } = inner;
    for (queue, kind) in [
        (&mut *deletions, JobKind::Delete),
        (&mut *rewrites, JobKind::Rewrite),
    ] {
        queue.wake_due(now, now_for_all);
        for _ in 0..queue.order.len() {
            let Some((key, seq, stem)) = queue.pop_ready() else {
                break;
            };
            let (stem, id) = match (kind, entries.get(&key)) {
                (JobKind::Delete, None) => (stem, 0),
                (JobKind::Delete, Some(_)) => {
                    // Indexed again: a later write replaced the
                    // file.
                    queue.remove(&key);
                    *dropped = true;
                    continue;
                }
                (JobKind::Rewrite, Some(record)) => (record.stem.clone(), record.id),
                (JobKind::Rewrite, None) => {
                    queue.remove(&key);
                    continue;
                }
            };
            if claims.contains_key(&key) {
                blocked = true;
                queue.order.push_back((key, seq));
                continue;
            }
            queue.start(&key);
            claims.insert(key.clone(), Claim::File);
            return Next::Job(Taken {
                key,
                stem,
                id,
                kind,
            });
        }
    }
    let earliest = [deletions.next_due(), rewrites.next_due()]
        .into_iter()
        .flatten()
        .min();
    if earliest.is_some() || blocked {
        Next::Wait(earliest)
    } else {
        Next::Empty
    }
}

/// A key's file claim, released when dropped, on every path
/// a panic included. A job's claim that drops before the job
/// is done puts the job back in its queue to run again after
/// a backoff.
struct FileClaim<S: std::ops::Deref<Target = DiskStore>> {
    store: S,
    key: String,
    job: Option<JobKind>,
    done: bool,
}

impl<'s> FileClaim<&'s DiskStore> {
    /// The claim an inline delete took under the index lock.
    fn inline(store: &'s DiskStore, key: &str) -> Self {
        FileClaim {
            store,
            key: key.to_string(),
            job: None,
            done: true,
        }
    }
}

impl<S: std::ops::Deref<Target = DiskStore>> FileClaim<S> {
    /// The claim a background job took when it was taken.
    fn job(store: S, key: &str, kind: JobKind) -> Self {
        FileClaim {
            store,
            key: key.to_string(),
            job: Some(kind),
            done: false,
        }
    }
}

impl<S: std::ops::Deref<Target = DiskStore>> Drop for FileClaim<S> {
    fn drop(&mut self) {
        let store = &*self.store;
        {
            let mut inner = store
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if matches!(inner.claims.get(&self.key), Some(Claim::File)) {
                inner.claims.remove(&self.key);
            }
            match (self.job, self.done) {
                (Some(JobKind::Rewrite), false) => inner.rewrites.retry(&self.key),
                (Some(JobKind::Delete), false) => inner.deletions.retry(&self.key),
                _ => {}
            }
            inner.wake_deletion_waits();
        }
        if self.job.is_some() {
            if self.done {
                store
                    .last_job_done_ms
                    .store(monotonic_ms().max(1), Ordering::Relaxed);
            }
            store.progress.send_modify(|n| *n += 1);
        }
    }
}

/// Removes a wait from [`Inner::deletion_waits`] when it ends.
struct DeletionWaitEntry<'s> {
    store: &'s DiskStore,
    start: u64,
    count: &'s Arc<DeletionCount>,
}

impl Drop for DeletionWaitEntry<'_> {
    fn drop(&mut self) {
        let mut inner = self
            .store
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(waits) = inner.deletion_waits.get_mut(&self.start) {
            waits.retain(|(_, count)| !Arc::ptr_eq(count, self.count));
            if waits.is_empty() {
                inner.deletion_waits.remove(&self.start);
            }
        }
    }
}

/// Removes a write claim that did not land.
struct ReleaseWrite<'s> {
    store: &'s DiskStore,
    key: &'s str,
}

impl Drop for ReleaseWrite<'_> {
    fn drop(&mut self) {
        let mut inner = self
            .store
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if matches!(inner.claims.get(self.key), Some(Claim::Write { .. })) {
            inner.claims.remove(self.key);
        }
    }
}

/// Counts a drain task as running until it stops, on every
/// path.
struct Worker<'s> {
    store: &'s DiskStore,
    counted: bool,
}

impl Drop for Worker<'_> {
    fn drop(&mut self) {
        if self.counted {
            let mut inner = self
                .store
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            inner.workers -= 1;
        }
    }
}

/// What the bucket copy carries, said by the caller of a
/// learn (issue #572).
#[derive(Debug, Clone, Copy)]
pub enum Bucket<'a> {
    /// A bucket write carrying these groups was spawned, or
    /// one is queued: a debt for them is paid.
    Carries(&'a [String]),
    /// The render's bucket write was skipped for want of a
    /// slot (issue #463): groups the record learns now are
    /// owed to the bucket.
    Skipped,
    /// A group write-back was skipped past the waiting cap
    /// (issue #709): the bucket copy lacks groups the record
    /// holds, grown now or not, so the record owes them.
    Lacks,
    /// Nothing is known: the debt stays as it is.
    Unknown,
}

/// What a learn did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Learned {
    /// The record learned: whether it grew, its groups now,
    /// the copy's stamp and its id.
    Indexed {
        grew: bool,
        groups: Vec<String>,
        written: Option<WriteStamp>,
        id: u64,
    },
    /// A write of the key in flight learned; it lands with
    /// the groups.
    InFlight,
    /// No copy of the key is indexed or being written.
    Absent,
}

/// What a disk hit's learn did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HitLearn {
    /// The record grew.
    pub grew: bool,
    /// The record owed the bucket groups (see
    /// [`Bucket::Skipped`]); the debt is now the caller's.
    pub owed: bool,
    /// The record's groups now.
    pub groups: Vec<String>,
}

/// How a write goes (see [`DiskStore::begin_write`]).
#[derive(Debug)]
pub enum WritePlan {
    /// The key is claimed for this write.
    Claimed(WriteClaim),
    /// The index holds the key; its record learned.
    Held(Learned),
    /// Another write of the key is in flight and learned.
    Joined,
    /// Another job holds the key's file, or the write may not
    /// claim it; nothing is written.
    Busy,
    /// The store keeps nothing (a budget of 0).
    Off,
}

/// A write's claim on a key the index does not hold (issue
/// #572). Groups learned for the key while it is held land
/// with the write. Dropped before it lands, it unregisters.
pub struct WriteClaim {
    store: Arc<DiskStore>,
    key: String,
    landed: bool,
}

impl std::fmt::Debug for WriteClaim {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WriteClaim")
            .field("key", &self.key)
            .finish()
    }
}

impl Drop for WriteClaim {
    fn drop(&mut self) {
        if self.landed {
            return;
        }
        {
            let mut inner = self
                .store
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if matches!(inner.claims.get(&self.key), Some(Claim::Write { .. })) {
                inner.claims.remove(&self.key);
            }
        }
        // A deletion passed over while the key was claimed
        // can run now.
        self.store.kick();
    }
}

/// A landed write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Landed {
    /// The new record's id.
    pub id: u64,
    /// The groups it landed with.
    pub groups: Vec<String>,
}

/// Background disk work left (see [`DiskStore::backlog`]).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Backlog {
    /// Entries whose file lacks groups its record has.
    pub behind: usize,
    /// Deleted entries whose file is still there.
    pub deletions: usize,
    /// Of those jobs, the ones that failed and wait to run
    /// again.
    pub failing: usize,
    /// Records whose groups the bucket copy may lack.
    pub owed: usize,
}

/// How a wait on a purge's disk deletions ended (see
/// [`DiskStore::wait_deletions`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Waited {
    /// Every one of them that has not failed is done.
    Done,
    /// The wait ran out while other background jobs kept
    /// finishing: the disk works, and the deletions wait their
    /// turn behind those jobs.
    Behind,
    /// The wait ran out on a stuck disk: no background job
    /// finished for the idle time, or one of the deletions has
    /// run for half that long.
    Stalled,
}

/// Milliseconds since the first call, on a clock that a step of
/// the wall clock does not move.
fn monotonic_ms() -> u64 {
    static EPOCH: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    let epoch = *EPOCH.get_or_init(std::time::Instant::now);
    u64::try_from(epoch.elapsed().as_millis()).unwrap_or(u64::MAX)
}

/// A disk wait that ran out (issue #572).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Stall {
    /// A lookup found no free disk slot in time.
    LookupSlot,
    /// A lookup's read did not answer in time.
    LookupRead,
    /// A write found no free disk slot in time and was
    /// skipped.
    Write,
    /// A purge's deletions made no progress in time on a disk
    /// that finished no job meanwhile, or on which one of them
    /// is stuck; they go on in the background.
    PurgeDelete,
}

impl Stall {
    fn what(self) -> &'static str {
        match self {
            Stall::LookupSlot => "a disk lookup found no free disk slot in time",
            Stall::LookupRead => "a disk lookup's read did not answer in time",
            Stall::Write => "a disk write found no free disk slot in time and was skipped",
            Stall::PurgeDelete => {
                "a purge's disk deletions stopped making progress on a stuck disk; they go on in the background"
            }
        }
    }
}

/// A rate-limited log of one kind of tier trouble: disk waits
/// that ran out, background jobs or inline deletes that
/// failed, or (issue #709) bucket requests refused. The first
/// line comes at once, then at most one every
/// [`STALL_LOG_EVERY_MS`], with how many were left out since
/// the last one. Its times are [`monotonic_ms`]: on the wall
/// clock, a step back silenced it until the clock passed the
/// old mark.
#[derive(Debug)]
pub(crate) struct StallLog {
    next_line_ms: AtomicU64,
    since: AtomicU64,
    /// The tier the lines speak for, at their start.
    tier: &'static str,
    /// What the left-out ones are, after their count.
    rest: &'static str,
}

impl StallLog {
    /// A log of the disk tier's, `result storage:` lines.
    pub(crate) fn new(rest: &'static str) -> Self {
        Self::for_tier("result storage", rest)
    }

    /// A log whose lines start with `tier`.
    pub(crate) fn for_tier(tier: &'static str, rest: &'static str) -> Self {
        StallLog {
            next_line_ms: AtomicU64::new(0),
            since: AtomicU64::new(0),
            tier,
            rest,
        }
    }

    /// [`StallLog::note`] at the time now.
    pub(crate) fn note_now(&self, what: &str) -> Option<String> {
        self.note(monotonic_ms(), what)
    }

    /// Count one stall at `now_ms`, and return the line to
    /// log, if one is due.
    pub(crate) fn note(&self, now_ms: u64, what: &str) -> Option<String> {
        let next = self.next_line_ms.load(Ordering::Relaxed);
        if now_ms < next
            || self
                .next_line_ms
                .compare_exchange(
                    next,
                    now_ms + STALL_LOG_EVERY_MS,
                    Ordering::Relaxed,
                    Ordering::Relaxed,
                )
                .is_err()
        {
            self.since.fetch_add(1, Ordering::Relaxed);
            return None;
        }
        Some(match self.since.swap(0, Ordering::Relaxed) {
            0 => format!("{}: {what}", self.tier),
            more => format!(
                "{}: {what}; {more} more {} since the last line",
                self.tier, self.rest
            ),
        })
    }
}

/// An entry the boot scan found.
struct Scanned {
    mtime: std::time::SystemTime,
    key: String,
    stem: String,
    file_bytes: usize,
    charge: usize,
    groups: Vec<String>,
    written: Option<WriteStamp>,
}

/// The disk deletions one purge queued (issue #572): what its
/// bucket tombstone waits for before it is marked ended, so a
/// restart that indexes those files again still finds the
/// purge in force.
#[derive(Debug, Clone)]
pub struct DeletionWait {
    pub store: Arc<DiskStore>,
    pub seqs: Range<u64>,
    /// Deletions queued before the purge that it holds its
    /// tombstones for: for keys whose write it doomed, each of
    /// which deletes the file that write renames into place,
    /// and of copies it covers that no purge held.
    pub earlier: Vec<u64>,
    /// For a purge sent while the boot scan ran (issue #708):
    /// what the scan does for it.
    scan: Option<Arc<ScanPurge>>,
}

impl DeletionWait {
    /// Whether any of the deletions, the earlier ones
    /// included, is still queued, failed or not, or, for a
    /// purge sent while the boot scan ran, whether the scan
    /// has yet to delete the files it covers (issue #708).
    pub fn pending(&self) -> bool {
        let inner = self.store.inner.lock().unwrap();
        inner.deletions.any_in(&self.seqs)
            || self
                .earlier
                .iter()
                .any(|seq| inner.deletions.by_seq.contains_key(seq))
            || self
                .scan
                .as_ref()
                .is_some_and(|scan| scan.pending(&inner.deletions))
    }

    /// Wait while the deletions make progress (see
    /// [`DiskStore::wait_deletions`]).
    pub async fn wait(&self, idle: std::time::Duration, cap: std::time::Duration) -> Waited {
        self.store
            .wait_deletions(self.seqs.clone(), idle, cap)
            .await
    }
}

fn format_name(format: ImageFormat) -> &'static str {
    match format {
        ImageFormat::Jpeg => "jpeg",
        ImageFormat::Png => "png",
        ImageFormat::WebP => "webp",
        ImageFormat::Gif => "gif",
        ImageFormat::Jxl => "jxl",
        ImageFormat::Avif => "avif",
        ImageFormat::Mp4 => "mp4",
        ImageFormat::WebM => "webm",
    }
}

fn parse_format(name: &str) -> Option<ImageFormat> {
    Some(match name {
        "jpeg" => ImageFormat::Jpeg,
        "png" => ImageFormat::Png,
        "webp" => ImageFormat::WebP,
        "gif" => ImageFormat::Gif,
        "jxl" => ImageFormat::Jxl,
        "avif" => ImageFormat::Avif,
        "mp4" => ImageFormat::Mp4,
        "webm" => ImageFormat::WebM,
        _ => return None,
    })
}

/// The entry MAC: HMAC-SHA256 under the entry key over
/// everything after the MAC line (the field lines, the
/// key, the groups block, and the payload). A stored
/// entry is therefore authenticated end to end: changing
/// any byte it carries, payload included, fails
/// verification.
fn entry_mac(entry_key: &[u8], covered: &[u8]) -> [u8; 32] {
    let mut mac = HmacSha256::new_from_slice(entry_key).expect("HMAC accepts any key length");
    mac.update(covered);
    mac.finalize().into_bytes().into()
}

fn verify_entry_mac(entry_key: &[u8], covered: &[u8], expected: &[u8; 32]) -> bool {
    let mut mac = HmacSha256::new_from_slice(entry_key).expect("HMAC accepts any key length");
    mac.update(covered);
    mac.verify_slice(expected).is_ok()
}

pub(crate) fn serialize_entry(key: &str, image: &CachedImage, entry_key: &[u8]) -> Vec<u8> {
    #[cfg(test)]
    ENTRIES_SERIALIZED.set(ENTRIES_SERIALIZED.get() + 1);
    let quality = image
        .quality
        .map(|q| q.to_string())
        .unwrap_or_else(|| "-".to_string());
    // The groups block: per group, a decimal byte length, a
    // newline, the raw bytes, a newline. Length-prefixed like
    // the key, so any group name survives.
    let mut groups_block = Vec::new();
    for group in &image.groups {
        groups_block.extend_from_slice(group.len().to_string().as_bytes());
        groups_block.push(b'\n');
        groups_block.extend_from_slice(group.as_bytes());
        groups_block.push(b'\n');
    }
    // The MAC covers everything after its own line, so the
    // body is assembled first and the MAC computed over it.
    let head = format!(
        "{}\n{quality}\n{}\n{}\n{}\n{}\n{}\n",
        format_name(image.format),
        image.groups.len(),
        key.len(),
        image.bytes.len(),
        image.etag,
        stamp_line(image.written)
    );
    let mut body =
        Vec::with_capacity(head.len() + key.len() + 1 + groups_block.len() + image.bytes.len());
    body.extend_from_slice(head.as_bytes());
    body.extend_from_slice(key.as_bytes());
    body.push(b'\n');
    body.extend_from_slice(&groups_block);
    body.extend_from_slice(&image.bytes);
    let mac = entry_mac(entry_key, &body);
    let mac_hex: String = mac.iter().map(|b| format!("{b:02x}")).collect();
    let mut out = Vec::with_capacity(MAGIC.len() + 1 + mac_hex.len() + 1 + body.len());
    out.extend_from_slice(MAGIC.as_bytes());
    out.push(b'\n');
    out.extend_from_slice(mac_hex.as_bytes());
    out.push(b'\n');
    out.extend_from_slice(&body);
    out
}

#[cfg(test)]
thread_local! {
    /// How many entries [`serialize_entry`] has serialized on
    /// this thread, so a test can see which thread serializes
    /// a write's entry.
    pub(crate) static ENTRIES_SERIALIZED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// The CRABDISK6 stamp line: `<unix-ms> <writer-hex>`, or
/// `-` for a copy promoted or merged from an unstamped
/// entry, which stays unstamped wherever it goes.
fn stamp_line(written: Option<WriteStamp>) -> String {
    match written {
        Some(stamp) => format!("{} {:016x}", stamp.at_ms, stamp.writer),
        None => "-".to_string(),
    }
}

/// Parse a stamp line. The field is authenticated by the
/// entry MAC like every other, so the checks here are
/// framing: an exact shape, nothing that could overflow.
fn parse_stamp_line(line: &[u8]) -> Option<Option<WriteStamp>> {
    if line == b"-" {
        return Some(None);
    }
    let text = std::str::from_utf8(line).ok()?;
    let (at, writer) = text.split_once(' ')?;
    if at.is_empty() || at.len() > 20 || !at.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if writer.len() != 16 || !writer.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    Some(Some(WriteStamp {
        at_ms: at.parse().ok()?,
        writer: u64::from_str_radix(writer, 16).ok()?,
    }))
}

/// Take the next `\n`-terminated line starting at `pos`,
/// advancing past it. Raw bytes throughout: the payload is
/// arbitrary binary and never goes near a UTF-8 check; only
/// the short header lines are decoded, one at a time.
fn take_line<'a>(data: &'a [u8], pos: &mut usize) -> Option<&'a [u8]> {
    let end = data[*pos..].iter().position(|&b| b == b'\n')? + *pos;
    let line = &data[*pos..end];
    *pos = end + 1;
    Some(line)
}

/// A stored file's parsed header.
struct EntryHeader {
    key: String,
    format: ImageFormat,
    quality: Option<u8>,
    groups: Vec<String>,
    payload_offset: usize,
    /// The stored MAC, and where the region it covers
    /// (everything after the MAC line) begins.
    mac: [u8; 32],
    covered_start: usize,
    /// The entry's stored ETag (CRABDISK5 on). CRABDISK4
    /// entries carry none: `None`, and the reader derives
    /// the value from the payload instead.
    etag: Option<String>,
    /// The entry's write stamp (CRABDISK6); `None` for an
    /// unstamped entry, of any version.
    written: Option<WriteStamp>,
}

/// What the shared tier's purge walk reads from an entry
/// header: its claimed key, groups, and write stamp.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HeaderProbe {
    pub key: String,
    pub groups: Vec<String>,
    pub written: Option<WriteStamp>,
}

/// Split a stored file into (key, format, quality, groups,
/// payload offset). `None` on any inconsistency, including a
/// payload whose length disagrees with the header.
/// `total_len` is the entry's full length: for a whole
/// entry in memory it is `data.len()`; for a header prefix
/// read on its own (the shared tier's purge walk) it is the
/// object's real length, and `data` then holds only the
/// header bytes, which is all this function touches; the
/// disk tier's boot scan reads such a prefix too (see
/// [`DiskStore::read_scanned`]). The MAC is parsed but not
/// verified here: verification needs the whole entry,
/// payload included, and happens in [`parse_entry`], on
/// every serving read.
fn parse_header_bytes(data: &[u8], total_len: usize) -> Option<EntryHeader> {
    let mut pos = 0;
    // (carries an ETag line, carries a stamp line)
    let (has_etag, has_stamp) = match take_line(data, &mut pos)? {
        line if line == MAGIC.as_bytes() => (true, true),
        line if line == MAGIC_V5.as_bytes() => (true, false),
        line if line == MAGIC_V4.as_bytes() => (false, false),
        _ => return None,
    };
    let mac_line = take_line(data, &mut pos)?;
    if mac_line.len() != 64 || !mac_line.iter().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let mac_vec = hex_decode(mac_line)?;
    let mut mac = [0u8; 32];
    mac.copy_from_slice(&mac_vec);
    let covered_start = pos;
    let format_line = std::str::from_utf8(take_line(data, &mut pos)?).ok()?;
    let format = parse_format(format_line)?;
    let quality_line = std::str::from_utf8(take_line(data, &mut pos)?).ok()?;
    let quality = if quality_line == "-" {
        None
    } else {
        Some(quality_line.parse().ok()?)
    };
    let group_count: usize = std::str::from_utf8(take_line(data, &mut pos)?)
        .ok()?
        .parse()
        .ok()?;
    let key_len: usize = std::str::from_utf8(take_line(data, &mut pos)?)
        .ok()?
        .parse()
        .ok()?;
    let payload_len: usize = std::str::from_utf8(take_line(data, &mut pos)?)
        .ok()?
        .parse()
        .ok()?;
    // The ETag line: a quoted 32-digit hex digest. The MAC
    // authenticates it like every other field, so the shape
    // check here is framing, not trust.
    let etag = if has_etag {
        let line = take_line(data, &mut pos)?;
        if line.len() != 34
            || line.first() != Some(&b'"')
            || line.last() != Some(&b'"')
            || !line[1..33].iter().all(|b| b.is_ascii_hexdigit())
        {
            return None;
        }
        Some(String::from_utf8(line.to_vec()).ok()?)
    } else {
        None
    };
    let written = if has_stamp {
        parse_stamp_line(take_line(data, &mut pos)?)?
    } else {
        None
    };
    // Every offset below is checked arithmetic: the header
    // fields are untrusted counts, and a length near
    // usize::MAX must fail the parse, not wrap or panic.
    let key_end = pos.checked_add(key_len)?;
    let key_bytes = data.get(pos..key_end)?;
    if data.get(key_end) != Some(&b'\n') {
        return None;
    }
    let key = String::from_utf8(key_bytes.to_vec()).ok()?;
    let mut cursor = key_end + 1;
    // Each group occupies at least three bytes on disk (a
    // one-digit length line, its newline, and the newline
    // after a zero-length name), so a count that cannot fit
    // in the bytes remaining is corrupt. The check runs
    // before the vector grows, and the vector then grows
    // only as groups actually parse.
    if group_count > data.len().saturating_sub(cursor) / 3 {
        return None;
    }
    let mut groups = Vec::new();
    for _ in 0..group_count {
        let len_line = std::str::from_utf8(take_line(data, &mut cursor)?).ok()?;
        let glen: usize = len_line.parse().ok()?;
        let gend = cursor.checked_add(glen)?;
        let gbytes = data.get(cursor..gend)?;
        if data.get(gend) != Some(&b'\n') {
            return None;
        }
        groups.push(String::from_utf8(gbytes.to_vec()).ok()?);
        cursor = gend + 1;
    }
    let payload_offset = cursor;
    if payload_offset.checked_add(payload_len) != Some(total_len) {
        return None;
    }
    Some(EntryHeader {
        key,
        format,
        quality,
        groups,
        payload_offset,
        mac,
        covered_start,
        etag,
        written,
    })
}

/// Decode lowercase hex (the MAC line's spelling, written
/// by [`serialize_entry`]; the parser's caller has already
/// checked length and charset).
fn hex_decode(line: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(line.len() / 2);
    for pair in line.as_chunks::<2>().0 {
        let hi = (pair[0] as char).to_digit(16)?;
        let lo = (pair[1] as char).to_digit(16)?;
        out.push((hi * 16 + lo) as u8);
    }
    Some(out)
}

pub(crate) fn parse_entry(data: &[u8], entry_key: &[u8]) -> Option<(String, CachedImage)> {
    let header = parse_header_bytes(data, data.len())?;
    // The entry is authenticated before anything in it is
    // trusted (audit R2-13 part a): a forged or tampered
    // entry is a miss, exactly like a corrupt one.
    if !verify_entry_mac(entry_key, &data[header.covered_start..], &header.mac) {
        return None;
    }
    let payload = data.get(header.payload_offset..)?;
    if payload.is_empty() {
        return None;
    }
    // A CRABDISK4 entry carries no stored ETag: derive it
    // from the payload in hand, which is exactly the value
    // the stored line would have carried.
    let etag = match header.etag {
        Some(etag) => etag,
        None => crate::cache::etag_for_bytes(payload),
    };
    Some((
        header.key,
        CachedImage {
            bytes: bytes::Bytes::copy_from_slice(payload),
            format: header.format,
            quality: header.quality,
            groups: header.groups,
            etag,
            written: header.written,
        },
    ))
}

/// Just the key, groups, and stamp of a stored entry,
/// WITHOUT MAC verification, for the shared tier's purge
/// walk: matching a purge target needs the entry's claimed
/// key, groups, and write stamp, and verification needs
/// the whole object, which is exactly the full read the
/// walk exists to avoid. A forged header can at worst steer
/// a purge (delete a copy, or leave one for the tombstone
/// to keep missing); it can never be served, because every
/// serving read goes through [`parse_entry`] and verifies.
/// `total_len` is the object's real length; `data` holds at
/// least its header.
pub(crate) fn parse_entry_header(data: &[u8], total_len: usize) -> Option<HeaderProbe> {
    let header = parse_header_bytes(data, total_len)?;
    Some(HeaderProbe {
        key: header.key,
        groups: header.groups,
        written: header.written,
    })
}

/// The purge tombstone format (issue #461): what a purge
/// writes to the shared bucket so every replica, and the
/// same one after a restart, keeps treating the copies it
/// covers as purged until its walk has removed them. A
/// small text record, authenticated like an entry:
///
/// ```text
/// CRABPURGE1
/// <HMAC-SHA256 hex over everything below>
/// <key|group|source>
/// <purge start, unix ms> <writer, 16 hex digits>
/// <walk end, unix ms, or ->
/// <target length>
/// <target bytes>
/// ```
///
/// The MAC key is derived from the entry key under its own
/// label, so neither record can stand in for the other,
/// and a tombstone planted by anyone without the secret is
/// ignored.
const TOMBSTONE_MAGIC: &str = "CRABPURGE1";

/// The largest tombstone object a refresh reads. Targets
/// are cache keys, group names, and source locators, far
/// smaller than this.
pub(crate) const MAX_TOMBSTONE_BYTES: usize = 64 * 1024;

/// The tombstone MAC key: the entry key under a label of
/// its own, zeroed when the caller is done with it, like the
/// entry key itself.
fn tombstone_mac_key(entry_key: &[u8]) -> zeroize::Zeroizing<[u8; 32]> {
    zeroize::Zeroizing::new(entry_mac(entry_key, b"crabcrop purge tombstone v1"))
}

fn target_parts(target: &PurgeTarget) -> (&'static str, &str) {
    match target {
        PurgeTarget::Key(base) => ("key", base),
        PurgeTarget::Group(group) => ("group", group),
        PurgeTarget::Source(source) => ("source", source),
    }
}

pub(crate) fn serialize_tombstone(tombstone: &Tombstone, entry_key: &[u8]) -> Vec<u8> {
    let (kind, name) = target_parts(&tombstone.target);
    let ended = tombstone
        .ended_ms
        .map(|ms| ms.to_string())
        .unwrap_or_else(|| "-".to_string());
    let start = stamp_line(Some(WriteStamp {
        at_ms: tombstone.cutoff.start_ms,
        writer: tombstone.cutoff.writer,
    }));
    let mut body = format!("{kind}\n{start}\n{ended}\n{}\n", name.len()).into_bytes();
    body.extend_from_slice(name.as_bytes());
    let mac = entry_mac(tombstone_mac_key(entry_key).as_slice(), &body);
    let mac_hex: String = mac.iter().map(|b| format!("{b:02x}")).collect();
    let mut out = format!("{TOMBSTONE_MAGIC}\n{mac_hex}\n").into_bytes();
    out.extend_from_slice(&body);
    out
}

/// Parse and authenticate a tombstone object. `None` for
/// anything that is not a whole, verified record: the
/// object's bytes come from the bucket, which is
/// operator-adjacent data, not trusted input.
pub(crate) fn parse_tombstone(data: &[u8], entry_key: &[u8]) -> Option<Tombstone> {
    if data.len() > MAX_TOMBSTONE_BYTES {
        return None;
    }
    let mut pos = 0;
    if take_line(data, &mut pos)? != TOMBSTONE_MAGIC.as_bytes() {
        return None;
    }
    let mac_line = take_line(data, &mut pos)?;
    if mac_line.len() != 64 || !mac_line.iter().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let mac_vec = hex_decode(mac_line)?;
    let mut mac = [0u8; 32];
    mac.copy_from_slice(&mac_vec);
    if !verify_entry_mac(tombstone_mac_key(entry_key).as_slice(), &data[pos..], &mac) {
        return None;
    }
    let kind = take_line(data, &mut pos)?;
    let start = parse_stamp_line(take_line(data, &mut pos)?)??;
    let ended_line = take_line(data, &mut pos)?;
    let ended_ms = if ended_line == b"-" {
        None
    } else {
        if ended_line.is_empty()
            || ended_line.len() > 20
            || !ended_line.iter().all(|b| b.is_ascii_digit())
        {
            return None;
        }
        Some(std::str::from_utf8(ended_line).ok()?.parse().ok()?)
    };
    let len_line = take_line(data, &mut pos)?;
    if len_line.is_empty() || len_line.len() > 20 || !len_line.iter().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let len: usize = std::str::from_utf8(len_line).ok()?.parse().ok()?;
    if pos.checked_add(len)? != data.len() {
        return None;
    }
    let name = String::from_utf8(data[pos..].to_vec()).ok()?;
    let target = match kind {
        b"key" => PurgeTarget::Key(name),
        b"group" => PurgeTarget::Group(name),
        b"source" => PurgeTarget::Source(name),
        _ => return None,
    };
    Some(Tombstone {
        target,
        cutoff: PurgeCutoff {
            start_ms: start.at_ms,
            writer: start.writer,
        },
        ended_ms,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn reads_with_no_wait_are_made_only_on_a_local_volume() {
        // Issue #797: on a network or FUSE mount, even the open
        // of a file the kernel has cached can wait on a server.
        let reads = CachedReads::default();
        reads.check(Path::new("/proc"));
        assert!(!reads.on.load(Ordering::Relaxed), "procfs counted as local");
        reads.on.store(true, Ordering::Relaxed);
        reads.learn(rustix::io::Errno::AGAIN);
        assert!(
            reads.on.load(Ordering::Relaxed),
            "a read that would wait turned them off"
        );
        reads.learn(rustix::io::Errno::OPNOTSUPP);
        assert!(
            !reads.on.load(Ordering::Relaxed),
            "no RWF_NOWAIT left them on"
        );
    }

    #[test]
    fn the_write_probe_accepts_writable_and_rejects_unwritable_dirs() {
        // Issue #367: the probe an open() runs so an
        // unwritable directory fails at boot. /proc is not
        // writable even for a privileged process, which
        // makes it the portable unwritable fixture.
        let dir = temp_dir("probe");
        std::fs::create_dir_all(&dir).unwrap();
        probe_writable(&dir).unwrap();
        assert!(
            !dir.join(".crabcrop-write-probe").exists(),
            "the probe cleans up after itself"
        );
        let err = probe_writable(Path::new("/proc/self")).unwrap_err();
        assert!(!no_room(&err), "probe error: {err}");
        let err =
            DiskStore::open(Path::new("/proc/self"), 1_000_000, test_entry_key()).unwrap_err();
        // /proc exists only on Linux. Elsewhere (macOS, whose
        // root volume is read-only) creating the directory is
        // what fails, before the probe runs.
        if cfg!(target_os = "linux") {
            assert!(err.contains("not writable"), "open error: {err}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn temp_names_are_unique_per_put() {
        // Concurrent puts of one key must never share a
        // temp file (review P-6).
        assert_ne!(tmp_name("abc"), tmp_name("abc"));
        assert!(tmp_name("abc").starts_with("abc.tmp-"));
    }

    fn temp_dir(tag: &str) -> crate::test_support::ScratchDir {
        crate::test_support::scratch_dir(&format!("store-{tag}"))
    }

    /// The entry MAC key the test stores run under.
    fn test_entry_key() -> Vec<u8> {
        crate::url::entry_key(b"storage-test-secret")
    }

    /// What a store in `dir` charges an entry of `key` with no
    /// groups whose file is `file` bytes long (issue #777).
    fn charge_in(dir: &Path, key: &str, file: usize) -> usize {
        entry_charge(key, file, &[], volume_block(dir))
    }

    fn image(bytes: &[u8]) -> CachedImage {
        CachedImage {
            bytes: bytes::Bytes::copy_from_slice(bytes),
            format: ImageFormat::Png,
            quality: Some(80),
            groups: Vec::new(),
            etag: crate::cache::etag_for_bytes(bytes),
            written: None,
        }
    }

    fn grouped_image(bytes: &[u8], groups: &[&str]) -> CachedImage {
        CachedImage {
            groups: groups.iter().map(|g| g.to_string()).collect(),
            ..image(bytes)
        }
    }

    #[test]
    fn roundtrip_and_persistence_across_instances() {
        let dir = temp_dir("persist");
        // A payload with bytes that are not valid UTF-8, like
        // every real image format: the parser must treat the
        // payload as opaque binary.
        let img = image(&[0x89, 0x50, 0x4E, 0x47, 0xFF, 0xFE, 0x00, 0x80, 0xC3, 0x28]);
        {
            let store = DiskStore::open(&dir, 1_000_000, test_entry_key()).unwrap();
            store.put("300x200/http://x/a.png", &img);
            assert_eq!(store.get("300x200/http://x/a.png"), Some(img.clone()));
        }
        // A fresh instance over the same directory still has it,
        // format and quality intact.
        let store = DiskStore::open(&dir, 1_000_000, test_entry_key()).unwrap();
        assert_eq!(store.get("300x200/http://x/a.png"), Some(img));
        assert_eq!(store.stats().0, 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn remove_drops_exactly_one_entry() {
        let dir = temp_dir("remove");
        let store = DiskStore::open(&dir, 1_000_000, test_entry_key()).unwrap();
        store.put("a", &image(b"one"));
        store.put("a#avif", &image(b"two"));
        assert!(store.remove("a"));
        assert_eq!(store.get("a"), None);
        // The variant is a different key: untouched.
        assert!(store.get("a#avif").is_some());
        assert!(!store.remove("a"));
        assert!(!store.remove("missing"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Serialize the way the previous build did: the
    /// CRABDISK4 layout, the current body minus the ETag
    /// line, MAC'd the same way. Only group-free entries:
    /// that is all the compatibility test stores.
    fn serialize_entry_v4(key: &str, image: &CachedImage, entry_key: &[u8]) -> Vec<u8> {
        serialize_legacy_entry(MAGIC_V4, key, image, entry_key)
    }

    /// An entry in a pre-stamp layout: CRABDISK4 (no ETag
    /// line) or CRABDISK5 (an ETag line, no stamp line).
    fn serialize_legacy_entry(
        magic: &str,
        key: &str,
        image: &CachedImage,
        entry_key: &[u8],
    ) -> Vec<u8> {
        assert!(image.groups.is_empty());
        let quality = image
            .quality
            .map(|q| q.to_string())
            .unwrap_or_else(|| "-".to_string());
        let etag_line = if magic == MAGIC_V5 {
            format!("{}\n", image.etag)
        } else {
            String::new()
        };
        let head = format!(
            "{}\n{quality}\n{}\n{}\n{}\n{etag_line}",
            format_name(image.format),
            image.groups.len(),
            key.len(),
            image.bytes.len()
        );
        let mut body = Vec::new();
        body.extend_from_slice(head.as_bytes());
        body.extend_from_slice(key.as_bytes());
        body.push(b'\n');
        body.extend_from_slice(&image.bytes);
        let mac = entry_mac(entry_key, &body);
        let mac_hex: String = mac.iter().map(|b| format!("{b:02x}")).collect();
        let mut out = Vec::new();
        out.extend_from_slice(magic.as_bytes());
        out.push(b'\n');
        out.extend_from_slice(mac_hex.as_bytes());
        out.push(b'\n');
        out.extend_from_slice(&body);
        out
    }

    #[test]
    fn previous_format_entries_parse_with_a_derived_etag() {
        let key = test_entry_key();
        let img = image(b"payload");
        let data = serialize_entry_v4("k", &img, &key);
        // Direct parse: the entry serves, with the ETag the
        // payload derives (the helper etags by the same
        // rule, so the whole entry compares equal).
        let (stored_key, parsed) = parse_entry(&data, &key).unwrap();
        assert_eq!(stored_key, "k");
        assert_eq!(parsed, img);
        // Through the store: the boot scan indexes the file
        // instead of deleting it, and the entry serves.
        let dir = temp_dir("v4");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(format!("{}.bin", key_stem("k"))), &data).unwrap();
        let store = DiskStore::open(&dir, 1_000_000, key).unwrap();
        assert_eq!(store.stats().0, 1);
        assert_eq!(store.get("k"), Some(img));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stamped_entries_round_trip_and_older_formats_read_unstamped() {
        // Issues #446, #461: the write stamp is persisted
        // and survives a reopen; an entry written before
        // stamps existed still serves, unstamped, which a
        // purge treats as older than itself.
        let key = test_entry_key();
        let stamp = WriteStamp {
            at_ms: 1_762_000_000_123,
            writer: 0x0123_4567_89ab_cdef,
        };
        let stamped = CachedImage {
            written: Some(stamp),
            ..image(b"stamped")
        };
        let data = serialize_entry("s", &stamped, &key);
        assert!(data.starts_with(b"CRABDISK6\n"));
        assert_eq!(parse_entry(&data, &key).unwrap().1, stamped);
        let probe = parse_entry_header(&data, data.len()).unwrap();
        assert_eq!(probe.key, "s");
        assert_eq!(probe.written, Some(stamp));
        // An unstamped copy stays unstamped when rewritten.
        let unstamped = serialize_entry("u", &image(b"plain"), &key);
        assert_eq!(parse_entry(&unstamped, &key).unwrap().1.written, None);
        let dir = temp_dir("stamps");
        {
            let store = DiskStore::open(&dir, 1_000_000, key.clone()).unwrap();
            store.put("s", &stamped);
        }
        for (name, magic) in [("v5", MAGIC_V5), ("v4", MAGIC_V4)] {
            let legacy = serialize_legacy_entry(magic, name, &image(b"legacy"), &key);
            let (_, parsed) = parse_entry(&legacy, &key).unwrap();
            assert_eq!(parsed, image(b"legacy"), "{name}");
            assert_eq!(
                parse_entry_header(&legacy, legacy.len()).unwrap().written,
                None
            );
            std::fs::write(dir.join(format!("{}.bin", key_stem(name))), &legacy).unwrap();
        }
        let store = DiskStore::open(&dir, 1_000_000, key).unwrap();
        assert_eq!(store.stats().0, 3);
        assert_eq!(store.get("s").unwrap().written, Some(stamp));
        assert_eq!(store.get("v5").unwrap().written, None);
        assert_eq!(store.get("v4").unwrap().written, None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stamp_lines_it_cannot_trust_fail_the_parse() {
        // The stamp line is MACed, but framing is checked
        // before anything is trusted: every malformed shape
        // is a miss, never a panic or a wrapped number.
        let key = test_entry_key();
        let with_stamp = |line: &str| {
            let mut body =
                format!("png\n-\n0\n1\n1\n\"00000000000000000000000000000000\"\n{line}\nk\nx")
                    .into_bytes();
            let mac = entry_mac(&key, &body);
            let mac_hex: String = mac.iter().map(|b| format!("{b:02x}")).collect();
            let mut v = format!("{MAGIC}\n{mac_hex}\n").into_bytes();
            v.append(&mut body);
            v
        };
        let good = parse_entry(&with_stamp("5 00000000000000ff"), &key).unwrap();
        assert_eq!(
            good.1.written,
            Some(WriteStamp {
                at_ms: 5,
                writer: 0xff
            })
        );
        for bad in [
            "",
            "x",
            "5",
            "5 ",
            " 00000000000000ff",
            "5 00000000000000f",
            "5 00000000000000fff",
            "5 00000000000000fg",
            "-5 00000000000000ff",
            "+5 00000000000000ff",
            "18446744073709551616 00000000000000ff",
            "999999999999999999999 00000000000000ff",
            "5  00000000000000ff",
            "5 00000000000000ff ",
            "--",
        ] {
            assert_eq!(parse_entry(&with_stamp(bad), &key), None, "{bad:?}");
        }
    }

    fn tombstone(target: PurgeTarget, ended_ms: Option<u64>) -> Tombstone {
        Tombstone {
            target,
            cutoff: PurgeCutoff {
                start_ms: 1_762_000_000_000,
                writer: 0xfeed,
            },
            ended_ms,
        }
    }

    #[test]
    fn tombstones_round_trip_and_authenticate() {
        let key = test_entry_key();
        for t in [
            tombstone(PurgeTarget::Key("300x200/http://x/a.jpg".into()), None),
            tombstone(PurgeTarget::Group("hero".into()), Some(1_762_000_001_000)),
            tombstone(PurgeTarget::Source("file:///a b\n.jpg".into()), None),
            tombstone(PurgeTarget::Group(String::new()), Some(0)),
        ] {
            let data = serialize_tombstone(&t, &key);
            assert_eq!(parse_tombstone(&data, &key), Some(t.clone()));
            // Under another secret it is a stranger's record.
            assert_eq!(
                parse_tombstone(&data, &crate::url::entry_key(b"other")),
                None
            );
            // Any changed byte fails the MAC or the framing.
            for i in 0..data.len() {
                let mut tampered = data.clone();
                tampered[i] ^= 0x01;
                assert_eq!(parse_tombstone(&tampered, &key), None, "byte {i}");
            }
            // Truncated or extended, it is not a record.
            assert_eq!(parse_tombstone(&data[..data.len() - 1], &key), None);
            let mut longer = data.clone();
            longer.push(b'x');
            assert_eq!(parse_tombstone(&longer, &key), None);
        }
    }

    #[test]
    fn entries_and_tombstones_never_stand_in_for_each_other() {
        // Hostile input: the bucket holds both kinds of
        // record under one secret, and a planted or moved
        // object must not parse as the other kind.
        let key = test_entry_key();
        let entry = serialize_entry("k", &image(b"x"), &key);
        assert_eq!(parse_tombstone(&entry, &key), None);
        let record = serialize_tombstone(&tombstone(PurgeTarget::Group("g".into()), None), &key);
        assert_eq!(parse_entry(&record, &key), None);
        assert_eq!(parse_entry_header(&record, record.len()), None);
        // Well-MACed but malformed bodies: an unknown kind,
        // an unstamped start, a bad end, a lying length.
        let signed = |body: &str| {
            let mac = entry_mac(tombstone_mac_key(&key).as_slice(), body.as_bytes());
            let mac_hex: String = mac.iter().map(|b| format!("{b:02x}")).collect();
            format!("{TOMBSTONE_MAGIC}\n{mac_hex}\n{body}").into_bytes()
        };
        assert!(parse_tombstone(&signed("group\n5 000000000000feed\n-\n1\ng"), &key).is_some());
        for body in [
            "everything\n5 000000000000feed\n-\n1\ng",
            "group\n-\n-\n1\ng",
            "group\n5 000000000000feed\nsoon\n1\ng",
            "group\n5 000000000000feed\n-5\n1\ng",
            "group\n5 000000000000feed\n-\n2\ng",
            "group\n5 000000000000feed\n-\n0\ng",
            "group\n5 000000000000feed\n-\n18446744073709551615\ng",
            "group\n5 000000000000feed\n-\n99999999999999999999999\ng",
            "group\n5 000000000000feed\n-\n\ng",
            "group\n5 000000000000feed\n-",
        ] {
            assert_eq!(parse_tombstone(&signed(body), &key), None, "{body:?}");
        }
        // Oversized objects are refused before parsing.
        let huge = PurgeTarget::Group("g".repeat(MAX_TOMBSTONE_BYTES));
        let big = serialize_tombstone(&tombstone(huge, None), &key);
        assert_eq!(parse_tombstone(&big, &key), None);
    }

    #[test]
    fn eviction_respects_the_byte_budget() {
        let dir = temp_dir("evict");
        let payload = vec![7u8; 100];
        let file = serialize_entry("a", &image(&payload), &test_entry_key()).len();
        let one = charge_in(&dir, "a", file);
        let budget = 2 * one + one / 2;
        let store = DiskStore::open(&dir, budget, test_entry_key()).unwrap();
        store.put("a", &image(&payload));
        store.put("b", &image(&payload));
        store.put("c", &image(&payload));
        // The budget fits two entries, so the third store
        // evicted the least recently used.
        assert!(store.get("c").is_some());
        let (_, total) = store.stats();
        assert!(total <= budget, "total {total}");
        assert!(store.get("a").is_none(), "the LRU entry went first");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_failed_inline_delete_is_counted_not_silent() {
        // Issue #709: an evicted entry's file is deleted inline,
        // best-effort, and a delete that failed was silent: the
        // file stayed on disk out of the index, and the next boot
        // indexed it again, with nothing in the log or on
        // /metrics. Each failure now counts, in the tier's errors
        // and on its own series, and is logged at a limited
        // rate. A file that is already gone is no failure.
        let dir = temp_dir("unlink-fails");
        let payload = vec![7u8; 100];
        let file = serialize_entry("a", &image(&payload), &test_entry_key()).len();
        let one = charge_in(&dir, "a", file);
        let store = DiskStore::open(&dir, 2 * one + one / 2, test_entry_key()).unwrap();
        store.put("a", &image(&payload));
        store.put("b", &image(&payload));
        store.set_hold(Some(Arc::new(|kind, _| match kind {
            OpKind::Unlink => Err(std::io::Error::from_raw_os_error(30)),
            _ => Ok(()),
        })));
        let errors = store.errors();
        // `c` evicts `a`, whose file the disk will not delete.
        store.put("c", &image(&payload));
        assert!(store.get("a").is_none());
        assert_eq!(store.unlinks_failed(), 1);
        assert_eq!(store.errors(), errors + 1);
        assert!(dir.join(format!("{}.bin", key_stem("a"))).exists());
        // `d` evicts `b`, whose file is already gone.
        store.set_hold(None);
        std::fs::remove_file(dir.join(format!("{}.bin", key_stem("b")))).unwrap();
        store.put("d", &image(&payload));
        assert!(store.get("b").is_none());
        assert_eq!(store.unlinks_failed(), 1);
        assert_eq!(store.errors(), errors + 1);
    }

    #[test]
    fn the_index_record_of_each_entry_counts_against_the_budget() {
        // Tiny files under 4 KiB keys: the index holds each key
        // twice in memory. Charging only the files let the index
        // grow to about twice the budget beside them.
        let dir = temp_dir("index-charge");
        let budget = 64 * 1024;
        let store = DiskStore::open(&dir, budget, test_entry_key()).unwrap();
        for i in 0..100 {
            let key = format!("{i:04}/{}", "k".repeat(4091));
            store.put(&key, &image(&[7u8; 70]));
        }
        let (entries, total) = store.stats();
        assert!(total <= budget, "total {total}");
        let on_disk: usize = std::fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().metadata().unwrap().len() as usize)
            .sum();
        let index_keys = entries * 2 * 4096;
        assert!(
            on_disk + index_keys <= budget,
            "{entries} entries: {on_disk} bytes on disk and {index_keys} bytes of index keys under a {budget}-byte budget"
        );
        // A reopened store charges the scanned entries the same.
        drop(store);
        let reopened = DiskStore::open(&dir, budget, test_entry_key()).unwrap();
        assert_eq!(reopened.stats(), (entries, total));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_entry_whose_index_record_does_not_fit_the_budget_is_not_stored() {
        // The file fits the budget; the file and the index
        // record the store keeps for it in memory do not. The
        // budget also holds a small entry, which takes a block
        // (issue #777).
        let dir = temp_dir("record-too-big");
        let key = "k".repeat(4096);
        let payload = [7u8; 70];
        let file = serialize_entry(&key, &image(&payload), &test_entry_key()).len();
        let charge = charge_in(&dir, &key, file);
        let small = serialize_entry("small", &image(b"1"), &test_entry_key()).len();
        let budget = file.max(charge_in(&dir, "small", small)) + 100;
        assert!(charge > budget);
        let store = DiskStore::open(&dir, budget, test_entry_key()).unwrap();
        store.put("small", &image(b"1"));
        let before = store.stats();
        store.put(&key, &image(&payload));
        assert_eq!(store.get(&key), None);
        assert!(
            !store.file_for(&key_stem(&key)).exists(),
            "no file was written"
        );
        assert_eq!(store.stats(), before, "nothing was evicted to make room");
        assert!(store.get("small").is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_boot_scan_deletes_the_oldest_entries_until_the_rest_fit_the_budget() {
        // A directory filled under a larger budget, or by a
        // build that charged each entry its file alone, is
        // trimmed at open the way `put` would trim it, so the
        // budget holds before the first store.
        let dir = temp_dir("boot-trim");
        let keys: Vec<String> = (0..10)
            .map(|i| format!("{i:02}/{}", "k".repeat(500)))
            .collect();
        let payload = [7u8; 100];
        let file = serialize_entry(&keys[0], &image(&payload), &test_entry_key()).len();
        let one = charge_in(&dir, &keys[0], file);
        let budget = 3 * one + one / 2;
        // Charged more than the reopened budget on its own,
        // though its file fits it: the index holds its key twice.
        let huge = "h".repeat(budget / 2);
        {
            let store = DiskStore::open(&dir, 1_000_000, test_entry_key()).unwrap();
            for key in &keys {
                store.put(key, &image(&payload));
            }
            store.put(&huge, &image(&payload));
        }
        // Distinct modification times, oldest first, the order
        // the scan rebuilds recency from. The huge entry is the
        // newest, so trimming the oldest first would not reach it.
        for (i, key) in keys.iter().chain([&huge]).enumerate() {
            let when = std::time::SystemTime::UNIX_EPOCH
                + std::time::Duration::from_secs(1_000_000 + i as u64);
            std::fs::File::options()
                .write(true)
                .open(dir.join(format!("{}.bin", key_stem(key))))
                .unwrap()
                .set_modified(when)
                .unwrap();
        }
        let huge_file = serialize_entry(&huge, &image(&payload), &test_entry_key()).len();
        assert!(huge_file <= budget && charge_in(&dir, &huge, huge_file) > budget);
        let store = DiskStore::open(&dir, budget, test_entry_key()).unwrap();
        let (entries, total) = store.stats();
        assert!(
            total <= budget,
            "{entries} entries charged {total} over a {budget}-byte budget"
        );
        assert_eq!(entries, 3);
        for key in &keys[..7] {
            assert!(store.get(key).is_none(), "an older entry was deleted");
            assert!(!dir.join(format!("{}.bin", key_stem(key))).exists());
        }
        for key in &keys[7..] {
            assert!(
                store.get(key).is_some(),
                "the newest entries that fit are kept"
            );
        }
        assert!(store.get(&huge).is_none());
        assert!(!dir.join(format!("{}.bin", key_stem(&huge))).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The number of files in `dir`.
    #[cfg(unix)]
    fn files_in(dir: &Path) -> usize {
        std::fs::read_dir(dir).map_or(0, Iterator::count)
    }

    /// Stand in for the room of a volume with room for `files`
    /// files (issue #777), which the test can change: the room
    /// `store` reads is the inodes the volume has left once the
    /// directory holds what it holds.
    #[cfg(unix)]
    fn stand_in_room(store: &DiskStore, dir: &Path, files: &Arc<std::sync::atomic::AtomicUsize>) {
        let (dir, files) = (dir.to_path_buf(), files.clone());
        store.set_room(Some(Arc::new(move || {
            let left = files.load(Ordering::Relaxed).saturating_sub(files_in(&dir));
            Some(Room {
                bytes: 1 << 40,
                inodes: Some(left as u64),
            })
        })));
    }

    /// Make `store` see a volume with room for `files` files
    /// (issue #777): once the directory holds that many, a new
    /// file, an entry's temporary file or the boot's probe file,
    /// fails with `errno`, and the room it reports is what is
    /// left (see [`stand_in_room`]). Returns the volume's size in
    /// files, which the test can change.
    #[cfg(unix)]
    fn stand_in_volume(
        store: &DiskStore,
        dir: &Path,
        files: usize,
        errno: rustix::io::Errno,
    ) -> Arc<std::sync::atomic::AtomicUsize> {
        let size = Arc::new(std::sync::atomic::AtomicUsize::new(files));
        stand_in_room(store, dir, &size);
        let (dir, files) = (dir.to_path_buf(), size.clone());
        store.set_hold(Some(Arc::new(move |kind, _| {
            if kind == OpKind::Write && files_in(&dir) >= files.load(Ordering::Relaxed) {
                return Err(std::io::Error::from_raw_os_error(errno.raw_os_error()));
            }
            Ok(())
        })));
        size
    }

    #[cfg(unix)]
    #[test]
    fn a_store_of_entries_smaller_than_a_block_is_charged_at_least_the_blocks_they_take() {
        // Issue #777: each entry was charged its file's length
        // and its index record, but the volume gives every file
        // an inode and at least one block, so a store of small
        // renders took several times its budget on disk: 1,168
        // entries under a 1 MiB budget held 358,576 bytes in
        // 4,832 KiB of blocks. Each file is now charged in whole
        // blocks of its volume, with an allowance for its inode
        // and its directory entry.
        use std::os::unix::fs::MetadataExt as _;
        let dir = temp_dir("block-charge");
        let budget = 1024 * 1024;
        let store = DiskStore::open(&dir, budget, test_entry_key()).unwrap();
        for i in 0..2_000 {
            let key = format!("1x1/filters:format(png)/http://127.0.0.1/tiny/{i}.png");
            store.put(&key, &image(&[7u8; 72]));
        }
        let (entries, charged) = store.stats();
        assert!(charged <= budget, "{charged}");
        let block = rustix::fs::statvfs(dir.path()).unwrap().f_frsize as usize;
        let files: Vec<std::fs::Metadata> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().metadata().unwrap())
            .collect();
        assert_eq!(files.len(), entries);
        assert!(files.iter().all(|file| file.len() < block as u64));
        let whole: usize = files
            .iter()
            .map(|file| (file.len() as usize).next_multiple_of(block))
            .sum();
        let allocated: usize = files.iter().map(|file| file.blocks() as usize * 512).sum();
        // An ext4 inode is 256 bytes.
        let inodes = entries * 256;
        assert!(
            charged >= whole.max(allocated) + inodes,
            "{entries} entries charged {charged} bytes take {allocated} bytes of blocks ({whole} in whole blocks of {block}) and {entries} inodes"
        );
        // A reopened store charges what it finds the same.
        drop(store);
        let reopened = DiskStore::open(&dir, budget, test_entry_key()).unwrap();
        assert_eq!(reopened.stats(), (entries, charged));
    }

    #[cfg(unix)]
    #[test]
    fn a_write_that_finds_the_volume_full_evicts_the_oldest_entries_and_lands() {
        // Issue #777: a volume can run out of inodes or blocks
        // before the budget fills. Every later write then failed
        // with ENOSPC and nothing was evicted, since the budget
        // was not full, so the tier stored nothing new. A write
        // that finds the volume full now evicts the oldest
        // entries until their files free the blocks it takes, and
        // runs once more, so it lands: the tier holds what the
        // volume holds, and no write fails. A quota that runs out
        // (EDQUOT) is the same.
        use rustix::io::Errno;
        for errno in [Errno::NOSPC, Errno::DQUOT] {
            let dir = temp_dir("volume-full");
            let store = DiskStore::open(&dir, 1_000_000, test_entry_key()).unwrap();
            stand_in_volume(&store, &dir, 8, errno);
            let keys: Vec<String> = (0..30)
                .map(|i| format!("{i:02}/http://127.0.0.1/a.png"))
                .collect();
            for key in &keys {
                store.put(key, &image(&[7u8; 100]));
                assert!(store.get(key).is_some(), "{errno:?}: {key}");
            }
            // The volume holds 8 files: the tier keeps the newest.
            let mut held = store.keys();
            held.sort();
            assert_eq!(held, keys[22..].to_vec(), "{errno:?}");
            assert_eq!(files_in(&dir), 8, "{errno:?}");
            assert_eq!(store.errors(), 0, "{errno:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_large_write_on_a_full_volume_lands_and_so_do_the_small_writes_after_it() {
        // Issue #777 re-review: a budget a full volume had lowered
        // rose when a large write looked at a volume that had
        // gained nothing, and the small writes after it failed for
        // up to 10 seconds with nothing evicted. No budget is
        // lowered now: the large write evicts what it needs and
        // lands, and each later write that finds no room makes
        // its own, whatever is in flight.
        let dir = temp_dir("volume-full-large");
        let store = DiskStore::open(&dir, 100_000_000, test_entry_key()).unwrap();
        let key = |i: usize| format!("{i:04}/http://127.0.0.1/a.png");
        stand_in_volume(&store, &dir, 40, rustix::io::Errno::NOSPC);
        for i in 0..40 {
            store.put(&key(i), &image(&[7u8; 100]));
        }
        let busy = store.permits.clone().try_acquire_many_owned(4).unwrap();
        store.put("large", &image(&vec![7u8; 64 * 1024]));
        drop(busy);
        assert!(store.contains("large"));
        for i in 100..110 {
            store.put(&key(i), &image(&[7u8; 100]));
            assert!(store.contains(&key(i)), "{i}");
        }
        assert_eq!(store.errors(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn a_large_write_on_a_full_volume_evicts_the_blocks_it_takes_and_the_tier_fills_back() {
        // Issue #777 re-review: room kept for every disk operation
        // in flight, each at the size of the write that failed,
        // made one large write evict 111 of 200 small entries, and
        // they never came back. A write now evicts the blocks it
        // takes, whatever is in flight, and the tier fills back to
        // what the volume holds.
        let dir = temp_dir("volume-full-refill");
        let store = DiskStore::open(&dir, 100_000_000, test_entry_key()).unwrap();
        let key = |i: usize| format!("{i:04}/http://127.0.0.1/a.png");
        stand_in_volume(&store, &dir, 200, rustix::io::Errno::NOSPC);
        for i in 0..200 {
            store.put(&key(i), &image(&[7u8; 100]));
        }
        let payload = vec![7u8; 64 * 1024];
        let busy = store.permits.clone().try_acquire_many_owned(8).unwrap();
        store.put("large", &image(&payload));
        drop(busy);
        let file = serialize_entry("large", &image(&payload), &test_entry_key()).len();
        let blocks = file.div_ceil(volume_block(&dir));
        assert!(store.contains("large"));
        assert_eq!(store.stats().0, 200 - blocks + 1);
        for i in 1000..1300 {
            store.put(&key(i), &image(&[7u8; 100]));
        }
        assert_eq!((store.stats().0, files_in(&dir)), (200, 200));
        assert_eq!(store.errors(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn a_group_rewrite_that_finds_the_volume_full_makes_room_and_lands() {
        // Issue #777: the drain writes an entry's learned groups
        // into a new file before the old one goes. On a full
        // volume that failed at every retry. It now makes room
        // the way a landing write does, and lands.
        let dir = temp_dir("rewrite-full");
        let store = DiskStore::open(&dir, 1_000_000, test_entry_key()).unwrap();
        let keys: Vec<String> = (0..4)
            .map(|i| format!("{i}/http://127.0.0.1/a.png"))
            .collect();
        for key in &keys {
            store.put(key, &image(&[7u8; 100]));
        }
        stand_in_volume(&store, &dir, keys.len(), rustix::io::Errno::NOSPC);
        store.learn_groups(&keys[3], &groups(&["g"]), Bucket::Unknown);
        assert!(store.run_one_job());
        assert_eq!(file_groups(&store, &keys[3]), ["g"]);
        assert!(!store.contains(&keys[0]), "the oldest entry made room");
        assert_eq!(store.errors(), 0);
        assert!(!store.run_one_job(), "nothing is left to retry");
        assert!(block_bytes_add_up(&store));
    }

    #[cfg(unix)]
    #[test]
    fn a_write_on_a_full_volume_with_nothing_to_evict_is_dropped_and_counted() {
        // Issue #777: a write that finds the volume full with no
        // entry to evict, as on a volume full of other files, is
        // dropped, counted and logged, and writes land again once
        // the volume has room.
        let dir = temp_dir("volume-full-elsewhere");
        let store = DiskStore::open(&dir, 1_000_000, test_entry_key()).unwrap();
        let volume = stand_in_volume(&store, &dir, 0, rustix::io::Errno::NOSPC);
        store.put("a", &image(b"small"));
        assert!(!store.contains("a"));
        assert_eq!(store.errors(), 1);
        volume.store(usize::MAX, Ordering::Relaxed);
        store.put("a", &image(b"small"));
        assert!(store.get("a").is_some());
        assert_eq!(store.errors(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn a_write_larger_than_the_tier_on_a_full_volume_evicts_nothing_and_is_dropped() {
        // Issue #777 third review: a write evicted entries until
        // their files freed the blocks it takes, or none was left,
        // and ran again. When the whole tier's files take fewer
        // blocks than the write, as on a volume mostly full of
        // another program's data, it evicted every entry and was
        // dropped anyway. It now evicts nothing and is dropped, as
        // before writes made room.
        let dir = temp_dir("larger-than-tier");
        let store = DiskStore::open(&dir, 100_000_000, test_entry_key()).unwrap();
        for i in 0..4 {
            store.put(&format!("small/{i}"), &image(&[7u8; 100]));
        }
        stand_in_volume(&store, &dir, 0, rustix::io::Errno::NOSPC);
        store.put("large", &image(&vec![7u8; 64 * 1024]));
        assert!(!store.contains("large"));
        assert_eq!((store.stats().0, files_in(&dir)), (4, 4));
        assert_eq!(store.errors(), 1);
    }

    /// Whether the store's count of what its entries' files take on
    /// the volume is what they take (issue #777).
    #[cfg(unix)]
    fn block_bytes_add_up(store: &DiskStore) -> bool {
        let inner = store.inner.lock().unwrap();
        let held: usize = inner
            .entries
            .values()
            .map(|record| in_blocks(record.file_bytes, inner.block))
            .sum();
        held == inner.block_bytes
    }

    #[cfg(unix)]
    #[test]
    fn writes_from_eight_threads_at_a_full_volume_keep_the_index_and_the_files_in_step() {
        // Issue #777 third review: at the volume's capacity, writes
        // on several threads take the room the others make, and a
        // write makes room and runs again up to twice. Whatever
        // lands or is dropped, every indexed entry keeps its file,
        // every file is indexed, no claim is left, reads return
        // what was written, and the writes that lose their room to
        // the others' do not stop writes making room.
        let dir = temp_dir("eight-writers");
        let store = DiskStore::open(&dir, 100_000_000, test_entry_key()).unwrap();
        let payload = |k: &str| k.as_bytes().repeat(4);
        stand_in_volume(&store, &dir, 40, rustix::io::Errno::NOSPC);
        for i in 0..40 {
            let k = format!("fill/{i}");
            store.put(&k, &image(&payload(&k)));
        }
        let (wrong, done) = (AtomicU64::new(0), AtomicBool::new(false));
        std::thread::scope(|s| {
            s.spawn(|| {
                while !done.load(Ordering::Relaxed) {
                    for w in 0..8 {
                        for n in 0..50 {
                            let k = format!("w{w}/{n}");
                            if let Some(image) = store.get(&k)
                                && image.bytes[..] != payload(&k)[..]
                            {
                                wrong.fetch_add(1, Ordering::Relaxed);
                            }
                        }
                    }
                }
            });
            let writers: Vec<_> = (0..8)
                .map(|w| {
                    let store = &store;
                    s.spawn(move || {
                        for n in 0..50 {
                            let k = format!("w{w}/{n}");
                            store.put(&k, &image(&payload(&k)));
                        }
                    })
                })
                .collect();
            for writer in writers {
                writer.join().unwrap();
            }
            done.store(true, Ordering::Relaxed);
        });
        let order = lru_order(&store);
        for k in &order {
            assert!(store.file_for(&key_stem(k)).exists(), "{k}");
        }
        assert_eq!(files_in(&dir), order.len());
        assert!(store.inner.lock().unwrap().claims.is_empty());
        assert_eq!(wrong.load(Ordering::Relaxed), 0);
        assert!(block_bytes_add_up(&store));
        assert!(store.fruitless_writes.load(Ordering::Relaxed) < FRUITLESS_WRITES);
    }

    #[cfg(unix)]
    #[test]
    fn a_write_on_a_full_volume_whose_deletes_fail_gives_up_after_three() {
        // Issue #777: a write that finds the volume full evicts the
        // oldest entries until their deleted files free the blocks
        // it takes. On a volume that also refuses deletes, none
        // does: the write gives up once three deletes in a row
        // fail, so it does not evict the whole tier, and it is
        // dropped and counted. The entries it evicted stay on disk,
        // out of the index, until the next boot.
        let dir = temp_dir("full-deletes-fail");
        let store = DiskStore::open(&dir, 1_000_000, test_entry_key()).unwrap();
        for i in 0..10 {
            store.put(&format!("k{i}"), &image(&[7u8; 100]));
        }
        let (nospc, eio) = (
            rustix::io::Errno::NOSPC.raw_os_error(),
            rustix::io::Errno::IO.raw_os_error(),
        );
        store.set_hold(Some(Arc::new(move |kind, _| match kind {
            OpKind::Write => Err(std::io::Error::from_raw_os_error(nospc)),
            OpKind::Unlink => Err(std::io::Error::from_raw_os_error(eio)),
            OpKind::Read => Ok(()),
        })));
        store.put("x", &image(&[7u8; 100]));
        assert!(!store.contains("x"));
        assert_eq!(store.stats().0, 10 - FRUITLESS_DELETES);
        assert_eq!(store.unlinks_failed(), FRUITLESS_DELETES as u64);
        // The write counts, and so does each failed delete.
        assert_eq!(store.errors(), 1 + FRUITLESS_DELETES as u64);
        assert_eq!(files_in(&dir), 10);
    }

    #[cfg(unix)]
    #[test]
    fn a_write_whose_learned_groups_charge_it_past_the_budget_lands_nothing_and_counts_nothing() {
        // Issue #777 re-review: groups learned while a write's
        // file is written can charge the entry more than the
        // whole budget, which `put` never stores. It goes like a
        // doomed write. The volume never filled, so it counts as
        // no failure and nothing logs that it did.
        let dir = temp_dir("learned-past-budget");
        let file = serialize_entry("k", &image(&[7u8; 100]), &test_entry_key()).len();
        let budget = charge_in(&dir, "k", file) + 100;
        let store = Arc::new(DiskStore::open(&dir, budget, test_entry_key()).unwrap());
        let WritePlan::Claimed(claim) = store.begin_write("k", &[], Bucket::Unknown, true) else {
            panic!("the key was not claimed");
        };
        let (hook, held, release) = hold_kind(OpKind::Write);
        store.set_hold(Some(hook));
        let writer = {
            let store = store.clone();
            std::thread::spawn(move || store.land(claim, &image(&[7u8; 100])))
        };
        held.recv().unwrap();
        // A group is learned while the file is written.
        let group = "g".repeat(200);
        let learned = store.learn_groups("k", std::slice::from_ref(&group), Bucket::Unknown);
        assert!(matches!(learned, Learned::InFlight));
        drop(release);
        assert!(
            writer.join().unwrap().is_none(),
            "it landed past the budget"
        );
        store.set_hold(None);
        assert!(!store.contains("k"));
        assert!(!store.file_for(&key_stem("k")).exists());
        assert_eq!(store.errors(), 0);
        let logged = store.write_log.next_line_ms.load(Ordering::Relaxed);
        assert_eq!(logged, 0, "a failed write was logged");
    }

    #[cfg(unix)]
    #[test]
    fn a_volume_reporting_more_room_than_a_usize_holds_overflows_nothing() {
        // Issue #777 re-review: the room `statvfs` reported was
        // added to the store's charges under the index lock, which
        // overflowed for a volume that reported more than a `usize`
        // holds, and poisoned the lock. Writes read no room now,
        // and the boot only compares what it reads.
        let huge: TestRoom = Arc::new(|| {
            Some(Room {
                bytes: u64::MAX,
                inodes: None,
            })
        });
        let dir = temp_dir("huge-room-write");
        let store = DiskStore::open(&dir, 1_000_000, test_entry_key()).unwrap();
        for i in 0..8 {
            store.put(&format!("k{i}"), &image(&[7u8; 100]));
        }
        stand_in_volume(&store, &dir, 0, rustix::io::Errno::NOSPC);
        store.set_room(Some(huge.clone()));
        store.put("x", &image(&[7u8; 100]));
        assert!(!store.contains("x"));
        assert!(store.inner.lock().is_ok(), "the index lock is poisoned");
        // A boot on the same volume: deleting frees no room it can
        // see, so it stops after three, and fails its check.
        let dir = temp_dir("huge-room-boot");
        let old: Vec<String> = (0..6).map(|i| format!("old/{i}")).collect();
        left_by_a_previous_run(&dir, &old, &[7u8; 100]);
        let store = Arc::new(DiskStore::unscanned(&dir, 1_000_000, test_entry_key()));
        stand_in_volume(&store, &dir, 0, rustix::io::Errno::NOSPC);
        store.set_room(Some(huge));
        store.begin_scan();
        let report = scan_ended(&store);
        assert!(matches!(report.phase, ScanPhase::Failed(_)), "{report:?}");
        assert_eq!(report.deleted, FRUITLESS_DELETES as u64);
        assert!(store.inner.lock().is_ok(), "the index lock is poisoned");
    }

    #[cfg(unix)]
    #[test]
    fn writes_that_make_room_are_logged_at_most_once_every_10_seconds_and_count_as_no_failure() {
        // Issue #777 re-review: the line for a full volume named a
        // budget, and could name one that later failures had moved.
        // No budget moves now. A write that finds the volume full
        // and makes room is logged, the first at once and then at
        // most one line every 10 seconds with a count of the rest,
        // and it is no failure.
        let dir = temp_dir("room-lines");
        let store = DiskStore::open(&dir, 1_000_000, test_entry_key()).unwrap();
        let key = |i: usize| format!("{i:02}/http://127.0.0.1/a.png");
        stand_in_volume(&store, &dir, 8, rustix::io::Errno::NOSPC);
        for i in 0..28 {
            store.put(&key(i), &image(&[7u8; 100]));
        }
        assert_eq!(store.errors(), 0);
        assert_eq!(store.room_log.since.load(Ordering::Relaxed), 19);
        let next = store
            .room_log
            .note(monotonic_ms() + STALL_LOG_EVERY_MS, "x");
        assert_eq!(
            next.unwrap(),
            "result storage: x; 19 more writes made room on the full volume since the last line"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_tier_on_a_volume_full_of_other_files_stores_again_once_the_volume_has_room() {
        // Issue #777 review: a tier that held one entry the size of
        // the write that found the volume full dropped its budget
        // to nothing, and stored nothing more until a restart. No
        // budget is lowered now. The write evicts the entry and
        // runs again; another program took that room, so it is
        // dropped and counted. Once the other files go, every
        // write lands.
        let dir = temp_dir("one-entry-full-volume");
        let store = DiskStore::open(&dir, 1_000_000, test_entry_key()).unwrap();
        store.put("a", &image(b"small"));
        assert!(store.contains("a"));
        // Another program fills the volume: every new file fails.
        let volume = stand_in_volume(&store, &dir, 0, rustix::io::Errno::NOSPC);
        store.put("b", &image(b"small"));
        assert!(!store.contains("b") && !store.contains("a"));
        assert_eq!(store.errors(), 1);
        // The other program's files go: the volume has room again.
        volume.store(usize::MAX, Ordering::Relaxed);
        for i in 0..10 {
            store.put(&format!("c{i}"), &image(b"small"));
        }
        let landed = (0..10).filter(|i| store.contains(&format!("c{i}"))).count();
        assert_eq!(landed, 10);
        assert_eq!(store.errors(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn a_volume_whose_deletes_free_no_room_stops_evicting_after_three_writes_and_serves_the_rest() {
        // Issue #777 third review: on a volume where deletes free
        // nothing the store can use (a snapshot keeps the blocks, a
        // quota counts another owner's files, another program takes
        // the room first), each write evicted entries and was still
        // dropped, so the tier drained while every write failed.
        // Once three writes in a row make room for nothing, writes
        // evict nothing and are dropped, as before writes made
        // room, and the entries left serve. Once a write lands,
        // the tier grows back.
        let dir = temp_dir("volume-kept-full");
        let store = DiskStore::open(&dir, 1_000_000, test_entry_key()).unwrap();
        let key = |i: usize| format!("{i:02}/http://127.0.0.1/a.png");
        for i in 0..12 {
            store.put(&key(i), &image(&[7u8; 100]));
        }
        let volume = stand_in_volume(&store, &dir, 0, rustix::io::Errno::NOSPC);
        for i in 20..30 {
            store.put(&key(i), &image(&[7u8; 100]));
        }
        assert_eq!(store.errors(), 10);
        // Each of the first three writes evicted one entry a try.
        let evicted = FRUITLESS_WRITES * ROOM_TRIES;
        let mut left = store.keys();
        left.sort();
        assert_eq!(left, (evicted..12).map(key).collect::<Vec<_>>());
        for k in &left {
            assert!(store.get(k).is_some(), "{k}");
        }
        volume.store(usize::MAX, Ordering::Relaxed);
        for i in 30..50 {
            store.put(&key(i), &image(&[7u8; 100]));
        }
        assert_eq!(store.stats().0, 12 - evicted + 20);
        assert_eq!(store.errors(), 10);
    }

    #[cfg(unix)]
    #[test]
    fn a_write_that_lands_lets_writes_make_room_again() {
        // Issue #777 third review: once writes stop making room, a
        // write that lands shows the volume has room again, and the
        // next write that finds none makes room and lands.
        let dir = temp_dir("stop-then-land");
        let store = DiskStore::open(&dir, 1_000_000, test_entry_key()).unwrap();
        let key = |i: usize| format!("{i:02}/http://127.0.0.1/a.png");
        for i in 0..12 {
            store.put(&key(i), &image(&[7u8; 100]));
        }
        let volume = stand_in_volume(&store, &dir, 0, rustix::io::Errno::NOSPC);
        for i in 20..20 + FRUITLESS_WRITES {
            store.put(&key(i), &image(&[7u8; 100]));
        }
        // Writes have stopped making room.
        let held = store.stats().0;
        store.put(&key(30), &image(&[7u8; 100]));
        assert_eq!(store.stats().0, held, "a write evicted after the stop");
        // The volume has room for one more file: a write lands.
        volume.store(files_in(&dir) + 1, Ordering::Relaxed);
        store.put(&key(31), &image(&[7u8; 100]));
        assert!(store.contains(&key(31)));
        // The volume is full again: the next write makes room and
        // lands.
        store.put(&key(32), &image(&[7u8; 100]));
        assert!(store.contains(&key(32)));
        assert_eq!(store.stats().0, held + 1);
    }

    #[cfg(unix)]
    #[test]
    fn a_tier_at_a_full_volume_holds_what_the_volume_holds_and_grows_once_it_has_room() {
        // Issue #777 review: a budget a full volume lowered stayed
        // there until a restart. No budget is lowered now: at the
        // volume's capacity writes keep landing, each making its
        // own room, and once the volume has room the tier grows
        // into it.
        let dir = temp_dir("volume-at-capacity");
        let store = DiskStore::open(&dir, 1_000_000, test_entry_key()).unwrap();
        let key = |i: usize| format!("{i:02}/http://127.0.0.1/a.png");
        let volume = stand_in_volume(&store, &dir, 8, rustix::io::Errno::NOSPC);
        for i in 0..20 {
            store.put(&key(i), &image(&[7u8; 100]));
        }
        assert_eq!((store.stats().0, files_in(&dir)), (8, 8));
        // Other files go: the volume has room for 20.
        volume.store(20, Ordering::Relaxed);
        for i in 20..40 {
            store.put(&key(i), &image(&[7u8; 100]));
        }
        assert_eq!((store.stats().0, files_in(&dir)), (20, 20));
        assert_eq!(store.errors(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn a_write_while_a_purges_deletions_wait_lands_and_the_tier_fills_back() {
        // Issue #777 review: a purge takes its entries' charges
        // off at once and the drain deletes their files later. A
        // write that found the volume full in between cut the
        // budget to what the purge left, for good: a tier of 8
        // entries kept to 4 on the same volume. Such a write now
        // makes its room and lands, and once the drain has deleted
        // the purged files the tier fills back to what the volume
        // holds.
        let dir = temp_dir("purge-then-full");
        let store = DiskStore::open(&dir, 1_000_000, test_entry_key()).unwrap();
        let key = |i: usize| format!("{i:02}/http://127.0.0.1/a.png");
        stand_in_volume(&store, &dir, 9, rustix::io::Errno::NOSPC);
        for i in 0..12 {
            store.put(&key(i), &image(&[7u8; 100]));
        }
        let (held, _) = store.stats();
        assert_eq!(held, 9);
        // A purge of half of them: the records go at once, the
        // files when the drain gets to them.
        let mut live = store.keys();
        live.sort();
        for k in &live[..4] {
            store.purge(&PurgeTarget::Key(k.clone()));
        }
        for i in 40..42 {
            store.put(&key(i), &image(&[7u8; 100]));
            assert!(store.contains(&key(i)), "{i}");
        }
        store.drain_now();
        for i in 50..70 {
            store.put(&key(i), &image(&[7u8; 100]));
        }
        assert_eq!(store.stats().0, held);
        assert_eq!(store.errors(), 0);
        assert!(block_bytes_add_up(&store));
    }

    #[cfg(unix)]
    #[test]
    fn a_write_on_a_full_volume_does_not_count_a_file_another_job_holds_as_room() {
        // Issue #777 review: an entry whose file another job holds
        // is evicted with its deletion queued, and frees nothing
        // until that job lets go. Making room counts it for nothing
        // and deletes the next oldest instead, so the write lands.
        let dir = temp_dir("full-file-held");
        let store = DiskStore::open(&dir, 1_000_000, test_entry_key()).unwrap();
        for key in ["a", "b", "c"] {
            store.put(key, &image(b"small"));
        }
        stand_in_volume(&store, &dir, 3, rustix::io::Errno::NOSPC);
        // A background job holds the oldest entry's file.
        let job = store
            .inner
            .lock()
            .unwrap()
            .claims
            .insert("a".to_string(), Claim::File);
        assert!(job.is_none());
        store.put("d", &image(b"small"));
        assert!(store.contains("d"));
        assert!(!store.contains("a") && !store.contains("b"));
        assert!(
            store.file_for(&key_stem("a")).exists(),
            "its deletion waits"
        );
        assert!(!store.file_for(&key_stem("b")).exists());
        assert_eq!(store.queued().1, 1);
        assert_eq!(store.errors(), 0);
        // The job lets go, and the deletion it held up runs.
        store.inner.lock().unwrap().claims.remove("a");
        store.drain_now();
        assert!(!store.file_for(&key_stem("a")).exists());
        assert_eq!(store.queued().1, 0);
    }

    #[cfg(unix)]
    #[test]
    fn a_boot_on_a_volume_with_no_room_for_the_probe_deletes_the_oldest_entries_and_serves() {
        // Issue #777: on a volume whose inodes ran out, the
        // boot's probe could not create its file, and the boot
        // stopped as for a directory it may not write. The volume
        // persists, so every restart stopped the same way until
        // the directory was emptied by hand. The boot now reads
        // the entries, deletes the oldest until the probe file
        // can be created, and serves the rest.
        let dir = temp_dir("boot-full");
        let old: Vec<String> = (0..6).map(|i| format!("old/{i}")).collect();
        left_by_a_previous_run(&dir, &old, &[7u8; 100]);
        let store = Arc::new(DiskStore::unscanned(&dir, 1_000_000, test_entry_key()));
        stand_in_volume(&store, &dir, old.len(), rustix::io::Errno::NOSPC);
        store.begin_scan();
        let report = scan_ended(&store);
        assert_eq!(report.phase, ScanPhase::Done);
        assert_eq!((report.files, report.entries, report.deleted), (6, 5, 1));
        assert!(!store.file_for(&key_stem(&old[0])).exists());
        assert_eq!(lru_order(&store), old[1..].to_vec());
        for key in &old[1..] {
            assert!(store.get(key).is_some(), "{key}");
        }
        // It writes: the first write takes the room the probe
        // found, and each one after it evicts the oldest entry
        // and lands.
        for key in ["new/1", "new/2", "new/3"] {
            store.put(key, &image(b"fresh"));
            assert!(store.get(key).is_some(), "{key}");
        }
        assert_eq!(files_in(&dir), 6);
        assert_eq!(store.errors(), 0);
        assert!(block_bytes_add_up(&store));
    }

    #[cfg(unix)]
    #[test]
    fn a_boot_stops_deleting_once_three_deletes_free_no_room_and_fails_its_check() {
        // Issue #777 review: deleting an entry can free no room
        // for the probe file: a snapshot keeps its blocks, a quota
        // counts other files, another writer takes the room. The
        // boot deleted every entry and then failed anyway, where it
        // used to fail and delete none. It now reads the volume's
        // room before and after each delete, and stops once three
        // in a row free none: the check fails with the probe's
        // error, as for a directory the process may not write, and
        // the other entries stay.
        let dir = temp_dir("boot-frees-nothing");
        let old: Vec<String> = (0..6).map(|i| format!("old/{i}")).collect();
        left_by_a_previous_run(&dir, &old, &[7u8; 100]);
        let store = Arc::new(DiskStore::unscanned(&dir, 1_000_000, test_entry_key()));
        stand_in_volume(&store, &dir, 0, rustix::io::Errno::NOSPC);
        store.begin_scan();
        let report = scan_ended(&store);
        match &report.phase {
            ScanPhase::Failed(e) => assert!(
                e.contains("is not writable") && e.contains("No space left on device"),
                "{e}"
            ),
            other => panic!("{other:?}"),
        }
        assert_eq!(report.deleted, FRUITLESS_DELETES as u64);
        for key in &old[..FRUITLESS_DELETES] {
            assert!(!store.file_for(&key_stem(key)).exists(), "{key}");
        }
        for key in &old[FRUITLESS_DELETES..] {
            assert!(store.file_for(&key_stem(key)).exists(), "{key}");
        }
        assert!(matches!(
            store.begin_write("k", &[], Bucket::Unknown, true),
            WritePlan::Off
        ));
        // A full volume that holds no entry fails the check as
        // before, deleting nothing.
        let empty = temp_dir("boot-full-empty");
        let store = Arc::new(DiskStore::unscanned(&empty, 1_000_000, test_entry_key()));
        stand_in_volume(&store, &empty, 0, rustix::io::Errno::NOSPC);
        store.begin_scan();
        let report = scan_ended(&store);
        assert!(matches!(report.phase, ScanPhase::Failed(_)), "{report:?}");
        assert_eq!(report.deleted, 0);
    }

    #[cfg(unix)]
    #[test]
    fn a_boot_whose_oldest_entry_frees_no_room_when_deleted_goes_on_to_the_next() {
        // Issue #777 re-review: a file that another process holds
        // open keeps its room once deleted, until it is closed, so
        // a boot that stopped at the first delete that freed
        // nothing failed where the next delete made room. One
        // such delete no longer stops it.
        let dir = temp_dir("boot-oldest-held-open");
        let old: Vec<String> = (0..6).map(|i| format!("old/{i}")).collect();
        left_by_a_previous_run(&dir, &old, &[7u8; 100]);
        let store = Arc::new(DiskStore::unscanned(&dir, 1_000_000, test_entry_key()));
        // A volume of room for 6 files, whose oldest entry's file
        // keeps its room once deleted.
        let open = Arc::new(AtomicBool::new(false));
        let taken = |dir: &Path, open: &AtomicBool| {
            files_in(dir) + usize::from(open.load(Ordering::Relaxed))
        };
        let (volume, held_open) = (dir.to_path_buf(), open.clone());
        store.set_room(Some(Arc::new(move || {
            let left = 6usize.saturating_sub(taken(&volume, &held_open));
            Some(Room {
                bytes: 1 << 40,
                inodes: Some(left as u64),
            })
        })));
        let (volume, oldest) = (dir.to_path_buf(), store.file_for(&key_stem(&old[0])));
        store.set_hold(Some(Arc::new(move |kind, path| {
            match kind {
                OpKind::Write if taken(&volume, &open) >= 6 => {
                    let errno = rustix::io::Errno::NOSPC.raw_os_error();
                    return Err(std::io::Error::from_raw_os_error(errno));
                }
                OpKind::Unlink if path == oldest => open.store(true, Ordering::Relaxed),
                _ => {}
            }
            Ok(())
        })));
        store.begin_scan();
        let report = scan_ended(&store);
        assert_eq!(report.phase, ScanPhase::Done);
        assert_eq!((report.entries, report.deleted), (4, 2));
        assert_eq!(lru_order(&store), old[2..].to_vec());
    }

    #[cfg(unix)]
    #[test]
    fn a_boot_on_a_full_volume_whose_deletes_fail_stops_after_three() {
        // Issue #777: a delete that fails frees no room either, so
        // a boot on a full volume that also refuses deletes stops
        // after three, not after trying every entry, and fails its
        // check as before.
        let dir = temp_dir("boot-deletes-fail");
        let old: Vec<String> = (0..6).map(|i| format!("old/{i}")).collect();
        left_by_a_previous_run(&dir, &old, &[7u8; 100]);
        let store = Arc::new(DiskStore::unscanned(&dir, 1_000_000, test_entry_key()));
        let (nospc, eio) = (
            rustix::io::Errno::NOSPC.raw_os_error(),
            rustix::io::Errno::IO.raw_os_error(),
        );
        store.set_hold(Some(Arc::new(move |kind, _| match kind {
            OpKind::Write => Err(std::io::Error::from_raw_os_error(nospc)),
            OpKind::Unlink => Err(std::io::Error::from_raw_os_error(eio)),
            OpKind::Read => Ok(()),
        })));
        store.begin_scan();
        let report = scan_ended(&store);
        assert!(matches!(report.phase, ScanPhase::Failed(_)), "{report:?}");
        assert_eq!(
            (report.deleted, report.undeleted),
            (0, FRUITLESS_DELETES as u64)
        );
        assert_eq!(files_in(&dir), old.len());
    }

    #[cfg(unix)]
    #[test]
    fn a_boot_probe_refused_by_a_read_only_volume_or_a_permission_still_fails_the_check() {
        // Issue #777: only a volume that is full is read for
        // room. A read-only mount, or a directory the process may
        // not write, fails the check at once, as before: nothing
        // is read, deleted or written.
        use rustix::io::Errno;
        for errno in [Errno::ROFS, Errno::ACCESS] {
            let dir = temp_dir("boot-refused");
            let old: Vec<String> = (0..3).map(|i| format!("old/{i}")).collect();
            left_by_a_previous_run(&dir, &old, &[7u8; 100]);
            let store = Arc::new(DiskStore::unscanned(&dir, 1_000_000, test_entry_key()));
            store.set_hold(Some(Arc::new(move |kind, _| match kind {
                OpKind::Write => Err(std::io::Error::from_raw_os_error(errno.raw_os_error())),
                _ => Ok(()),
            })));
            store.begin_scan();
            let report = scan_ended(&store);
            match &report.phase {
                ScanPhase::Failed(e) => assert!(e.contains("is not writable"), "{errno:?}: {e}"),
                other => panic!("{errno:?}: {other:?}"),
            }
            assert_eq!((report.files, report.deleted), (0, 0), "{errno:?}");
            for key in &old {
                assert!(store.file_for(&key_stem(key)).exists(), "{errno:?}: {key}");
            }
            assert!(matches!(
                store.begin_write("k", &[], Bucket::Unknown, true),
                WritePlan::Off
            ));
        }
    }

    #[test]
    fn failed_writes_are_logged_at_most_once_every_10_seconds_and_each_counts() {
        // Issue #777: each write that failed printed its own line
        // on stderr, so a disk that refused writes printed one for
        // every render. The log now has the first at once, then
        // at most one line every 10 seconds with a count of the
        // rest, as for the background jobs; every failure still
        // counts.
        let dir = temp_dir("write-lines");
        let store = DiskStore::open(&dir, 1_000_000, test_entry_key()).unwrap();
        store.set_hold(Some(Arc::new(|kind, _| match kind {
            OpKind::Write => Err(std::io::Error::other("the disk refuses writes")),
            _ => Ok(()),
        })));
        for i in 0..50 {
            store.put(&format!("k{i}"), &image(b"x"));
        }
        assert_eq!(store.errors(), 50);
        assert_eq!(store.write_log.since.load(Ordering::Relaxed), 49);
        let next = store.write_log.note(
            monotonic_ms() + STALL_LOG_EVERY_MS,
            "cannot write a cache entry: x",
        );
        assert_eq!(
            next.unwrap(),
            "result storage: cannot write a cache entry: x; 49 more cache entry writes failed since the last line"
        );
    }

    /// A store over `dir`, which a previous run filled with 4
    /// entries, whose boot scan waits at its first read until the
    /// test lets it go, on a volume of room for `files` files
    /// whose oldest entry file cannot be deleted (EIO).
    #[cfg(unix)]
    fn boot_whose_oldest_file_cannot_go(
        dir: &Path,
        files: usize,
    ) -> (
        Arc<DiskStore>,
        Vec<String>,
        std::sync::mpsc::Receiver<()>,
        std::sync::mpsc::Sender<()>,
    ) {
        let old: Vec<String> = (0..4).map(|i| format!("old/{i}")).collect();
        left_by_a_previous_run(dir, &old, &[7u8; 100]);
        let store = Arc::new(DiskStore::unscanned(dir, 1_000_000, test_entry_key()));
        let (held_tx, held_rx) = std::sync::mpsc::channel();
        let (open_tx, open_rx) = std::sync::mpsc::channel::<()>();
        let (held_tx, open_rx) = (Mutex::new(held_tx), Mutex::new(open_rx));
        let size = Arc::new(std::sync::atomic::AtomicUsize::new(files));
        stand_in_room(&store, dir, &size);
        let (volume, failing) = (dir.to_path_buf(), store.file_for(&key_stem(&old[0])));
        store.set_hold(Some(Arc::new(move |kind, path| match kind {
            OpKind::Read => {
                let _ = held_tx.lock().unwrap().send(());
                let _ = open_rx
                    .lock()
                    .unwrap()
                    .recv_timeout(std::time::Duration::from_secs(10));
                Ok(())
            }
            OpKind::Write if files_in(&volume) >= files => Err(std::io::Error::from_raw_os_error(
                rustix::io::Errno::NOSPC.raw_os_error(),
            )),
            OpKind::Unlink if path == failing => Err(std::io::Error::from_raw_os_error(
                rustix::io::Errno::IO.raw_os_error(),
            )),
            _ => Ok(()),
        })));
        (store, old, held_rx, open_tx)
    }

    #[cfg(unix)]
    #[test]
    fn a_purged_file_a_full_boot_cannot_delete_keeps_the_purge_waiting() {
        // Issue #777 review: on a volume with no room for the
        // probe file, the boot deleted the oldest entries inline.
        // One that a purge sent while it read covered, and that
        // could not be deleted, was dropped from the scan with no
        // deletion queued: the purge stopped waiting while the
        // copy it covers was still on disk, and the next boot
        // could index and serve it. Such a file now gets a
        // deletion the purge holds, retried until it goes.
        let dir = temp_dir("full-boot-purge");
        let (store, old, held, open) = boot_whose_oldest_file_cannot_go(&dir, 4);
        store.begin_scan();
        held.recv().unwrap();
        assert_eq!(store.scan_report().phase, ScanPhase::Checking);
        // A purge of the oldest entry while the boot reads.
        let (_, wait) = store.purge_waiting(&PurgeTarget::Key(old[0].clone()));
        drop(open);
        let report = scan_ended(&store);
        assert_eq!(report.phase, ScanPhase::Done);
        assert_eq!(
            (report.entries, report.deleted, report.undeleted),
            (2, 1, 1)
        );
        assert!(store.file_for(&key_stem(&old[0])).exists());
        assert_eq!(store.queued().1, 1, "its deletion is queued");
        assert!(wait.pending(), "the purge waits for the file");
        // Once the disk deletes it, the purge is done.
        store.set_hold(None);
        store.drain_now();
        assert!(!store.file_for(&key_stem(&old[0])).exists());
        assert!(!wait.pending());
    }

    #[cfg(unix)]
    #[test]
    fn a_purge_sent_while_the_boot_scan_reads_waits_for_a_file_it_cannot_delete() {
        // Issue #777 review: the same purge and failed delete on
        // a volume with room, the way the scan always held them.
        let dir = temp_dir("boot-purge-undeleted");
        let (store, old, held, open) = boot_whose_oldest_file_cannot_go(&dir, usize::MAX);
        store.begin_scan();
        held.recv().unwrap();
        let (_, wait) = store.purge_waiting(&PurgeTarget::Key(old[0].clone()));
        drop(open);
        let report = scan_ended(&store);
        assert_eq!(report.phase, ScanPhase::Done);
        assert_eq!((report.entries, report.deleted), (3, 0));
        assert_eq!(store.queued().1, 1);
        assert!(store.file_for(&key_stem(&old[0])).exists());
        assert!(wait.pending());
    }

    /// The directory a live check runs in (issue #777): `name`
    /// under the small tmpfs at `CRABCROP_TEST_TMPFS`, mounted by
    /// hand with few inodes, or `None` without one. It goes when
    /// the check ends, so the next one has the volume's inodes.
    #[cfg(unix)]
    fn tmpfs_dir(name: &str) -> Option<crate::test_support::ScratchDir> {
        let dir = PathBuf::from(std::env::var_os("CRABCROP_TEST_TMPFS")?).join(name);
        Some(crate::test_support::ScratchDir::fresh(dir))
    }

    /// Fill the volume under `dir` with one-byte files until it
    /// refuses one, and return how many it took.
    #[cfg(unix)]
    fn fill_volume(dir: &Path) -> usize {
        std::fs::create_dir_all(dir).unwrap();
        let mut n = 0;
        loop {
            match std::fs::write(dir.join(format!("f{n}")), b"x") {
                Ok(()) => n += 1,
                Err(e) => {
                    assert!(no_room(&e), "{e}");
                    let _ = std::fs::remove_file(dir.join(format!("f{n}")));
                    return n;
                }
            }
        }
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "needs a small tmpfs at CRABCROP_TEST_TMPFS (env-configured)"]
    fn on_a_tmpfs_full_of_other_files_a_write_evicts_the_tiers_entry_and_lands() {
        let Some(root) = tmpfs_dir("one-entry") else {
            return;
        };
        let dir = root.join("results");
        let store = DiskStore::open(&dir, 1_000_000, test_entry_key()).unwrap();
        store.put("a", &image(b"small"));
        assert!(store.contains("a"));
        let other = root.join("other");
        assert!(fill_volume(&other) > 0);
        store.put("b", &image(b"small"));
        assert!(store.contains("b") && !store.contains("a"));
        std::fs::remove_dir_all(&other).unwrap();
        for i in 0..10 {
            store.put(&format!("c{i}"), &image(b"small"));
        }
        let landed = (0..10).filter(|i| store.contains(&format!("c{i}"))).count();
        assert_eq!(landed, 10);
        assert_eq!(store.errors(), 0);
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "needs a small tmpfs at CRABCROP_TEST_TMPFS (env-configured)"]
    fn on_a_tmpfs_at_its_inode_limit_a_purge_leaves_the_tier_room_to_fill_back() {
        let Some(root) = tmpfs_dir("purge") else {
            return;
        };
        let dir = root.join("results");
        let store = DiskStore::open(&dir, 100_000_000, test_entry_key()).unwrap();
        let key = |i: usize| format!("{i:04}/http://127.0.0.1/a.png");
        // Past the volume's capacity, writes keep landing.
        for i in 0..200 {
            store.put(&key(i), &image(&[7u8; 100]));
            assert!(store.contains(&key(i)), "{i}");
        }
        let (held, _) = store.stats();
        assert!(held < 200, "{held}");
        let mut live = store.keys();
        live.sort();
        for k in &live[..held / 2] {
            store.purge(&PurgeTarget::Key(k.clone()));
        }
        for i in 200..202 {
            store.put(&key(i), &image(&[7u8; 100]));
            assert!(store.contains(&key(i)), "{i}");
        }
        store.drain_now();
        for i in 300..(300 + 2 * held) {
            store.put(&key(i), &image(&[7u8; 100]));
        }
        assert_eq!(store.stats().0, held);
        assert_eq!(store.errors(), 0);
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "needs a small tmpfs at CRABCROP_TEST_TMPFS (env-configured)"]
    fn on_a_tmpfs_the_tier_grows_once_other_files_go() {
        let Some(root) = tmpfs_dir("grows") else {
            return;
        };
        let dir = root.join("results");
        let store = DiskStore::open(&dir, 100_000_000, test_entry_key()).unwrap();
        let key = |i: usize| format!("{i:04}/http://127.0.0.1/a.png");
        // Other files take half the volume, and the tier the rest.
        let other = root.join("other");
        let filled = fill_volume(&other);
        for n in (0..filled).step_by(2) {
            std::fs::remove_file(other.join(format!("f{n}"))).unwrap();
        }
        let mut i = 0;
        for _ in 0..(2 * filled) {
            store.put(&key(i), &image(&[7u8; 100]));
            i += 1;
        }
        let (held, _) = store.stats();
        // The other files go, and the tier grows into their room.
        std::fs::remove_dir_all(&other).unwrap();
        for _ in 0..(2 * filled) {
            store.put(&key(i), &image(&[7u8; 100]));
            i += 1;
        }
        assert!(store.stats().0 > held, "{} <= {held}", store.stats().0);
        assert_eq!(store.errors(), 0);
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "needs a small tmpfs at CRABCROP_TEST_TMPFS (env-configured)"]
    fn on_a_tmpfs_at_its_inode_limit_a_large_write_lands_and_so_do_the_small_ones_after_it() {
        let Some(root) = tmpfs_dir("large") else {
            return;
        };
        let dir = root.join("results");
        let store = DiskStore::open(&dir, 100_000_000, test_entry_key()).unwrap();
        let key = |i: usize| format!("{i:04}/http://127.0.0.1/a.png");
        let busy = store.permits.clone().try_acquire_many_owned(4).unwrap();
        for i in 0..200 {
            store.put(&key(i), &image(&[7u8; 100]));
        }
        store.put("large", &image(&vec![7u8; 64 * 1024]));
        drop(busy);
        assert!(store.contains("large"));
        for i in 500..510 {
            store.put(&key(i), &image(&[7u8; 100]));
            assert!(store.contains(&key(i)), "{i}");
        }
        assert_eq!(store.errors(), 0);
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "needs a small tmpfs at CRABCROP_TEST_TMPFS (env-configured)"]
    fn on_a_full_tmpfs_a_boot_whose_oldest_file_is_open_elsewhere_deletes_the_next_and_serves() {
        let Some(root) = tmpfs_dir("open") else {
            return;
        };
        let dir = root.join("results");
        let old = {
            let store = DiskStore::open(&dir, 1_000_000, test_entry_key()).unwrap();
            let free = rustix::fs::statvfs(&dir).unwrap().f_favail as usize;
            let old: Vec<String> = (0..free).map(|i| format!("old/{i:02}")).collect();
            drop(store);
            left_by_a_previous_run(&dir, &old, &[7u8; 100]);
            old
        };
        assert_eq!(rustix::fs::statvfs(&dir).unwrap().f_favail, 0);
        // Another process holds the oldest entry's file open.
        let held = std::fs::File::open(dir.join(format!("{}.bin", key_stem(&old[0])))).unwrap();
        let store = Arc::new(DiskStore::unscanned(&dir, 1_000_000, test_entry_key()));
        store.begin_scan();
        let report = scan_ended(&store);
        drop(held);
        assert_eq!(report.phase, ScanPhase::Done);
        assert_eq!((report.entries, report.deleted), (old.len() - 2, 2));
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "needs a small tmpfs at CRABCROP_TEST_TMPFS (env-configured)"]
    fn on_a_full_tmpfs_a_write_larger_than_the_tier_evicts_nothing_and_is_dropped() {
        let Some(root) = tmpfs_dir("larger") else {
            return;
        };
        let dir = root.join("results");
        let store = DiskStore::open(&dir, 100_000_000, test_entry_key()).unwrap();
        for i in 0..40 {
            store.put(&format!("small/{i:02}"), &image(&[7u8; 100]));
        }
        // Another program's file fills the rest of the volume.
        let mut other = std::fs::File::create(root.join("other.bin")).unwrap();
        while std::io::Write::write_all(&mut other, &[0u8; 4096]).is_ok() {}
        drop(other);
        // A 512 KiB render: the whole tier, 40 one-block entries,
        // cannot make room for it.
        store.put("large", &image(&vec![7u8; 512 * 1024]));
        eprintln!(
            "live: a 512 KiB write on a volume full of another file: {} of 40 entries left, landed {}, errors {}",
            store.stats().0,
            store.contains("large"),
            store.errors()
        );
        assert!(!store.contains("large"));
        assert_eq!((store.stats().0, store.errors()), (40, 1));
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "needs a small tmpfs at CRABCROP_TEST_TMPFS (env-configured)"]
    fn on_a_full_tmpfs_whose_deletes_free_nothing_writes_stop_evicting_after_three() {
        let Some(root) = tmpfs_dir("frees-nothing") else {
            return;
        };
        let dir = root.join("results");
        let store = DiskStore::open(&dir, 100_000_000, test_entry_key()).unwrap();
        let key = |i: usize| format!("{i:02}/http://127.0.0.1/a.png");
        for i in 0..20 {
            store.put(&key(i), &image(&[7u8; 100]));
        }
        assert!(fill_volume(&root.join("other")) > 0);
        // Every entry file stays open, as a snapshot keeps the
        // blocks: deleting one frees nothing.
        let open: Vec<std::fs::File> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|entry| std::fs::File::open(entry.unwrap().path()).unwrap())
            .collect();
        for i in 20..30 {
            store.put(&key(i), &image(&[7u8; 100]));
        }
        let evicted = FRUITLESS_WRITES * ROOM_TRIES;
        eprintln!(
            "live: 10 writes on a full volume whose deletes free nothing: {} of 20 entries left, errors {}",
            store.stats().0,
            store.errors()
        );
        assert_eq!((store.stats().0, store.errors()), (20 - evicted, 10));
        for i in evicted..20 {
            assert!(store.get(&key(i)).is_some(), "{i}");
        }
        // The files close, and the room of those deleted comes
        // back: writes land again, and make room once it is used.
        drop(open);
        for i in 30..40 {
            store.put(&key(i), &image(&[7u8; 100]));
        }
        assert_eq!((store.stats().0, store.errors()), (20, 10));
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "needs a small tmpfs at CRABCROP_TEST_TMPFS (env-configured)"]
    fn on_a_full_tmpfs_another_program_takes_the_room_and_writes_stop_evicting_after_three() {
        let Some(root) = tmpfs_dir("taken") else {
            return;
        };
        let dir = root.join("results");
        let store = DiskStore::open(&dir, 100_000_000, test_entry_key()).unwrap();
        let key = |i: usize| format!("{i:02}/http://127.0.0.1/a.png");
        for i in 0..20 {
            store.put(&key(i), &image(&[7u8; 100]));
        }
        let other = root.join("other");
        assert!(fill_volume(&other) > 0);
        // Another program takes whatever room there is before each
        // of the store's writes.
        let (taker, taken) = (other.clone(), Arc::new(AtomicU64::new(0)));
        store.set_hold(Some(Arc::new(move |kind, _| {
            if kind == OpKind::Write {
                let n = taken.fetch_add(1, Ordering::Relaxed);
                let _ = std::fs::write(taker.join(format!("taken{n}")), b"x");
            }
            Ok(())
        })));
        for i in 20..30 {
            store.put(&key(i), &image(&[7u8; 100]));
        }
        let evicted = FRUITLESS_WRITES * ROOM_TRIES;
        eprintln!(
            "live: 10 writes on a full volume another program keeps filling: {} of 20 entries left, errors {}",
            store.stats().0,
            store.errors()
        );
        assert_eq!((store.stats().0, store.errors()), (20 - evicted, 10));
        for i in evicted..20 {
            assert!(store.get(&key(i)).is_some(), "{i}");
        }
        // The other program's files go: writes land again.
        store.set_hold(None);
        std::fs::remove_dir_all(&other).unwrap();
        for i in 30..40 {
            store.put(&key(i), &image(&[7u8; 100]));
        }
        assert_eq!((store.stats().0, store.errors()), (20 - evicted + 10, 10));
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "needs a small tmpfs at CRABCROP_TEST_TMPFS (env-configured)"]
    fn on_a_tmpfs_at_its_inode_limit_eight_writers_keep_the_index_and_the_files_in_step() {
        let Some(root) = tmpfs_dir("eight") else {
            return;
        };
        let dir = root.join("results");
        let payload = |k: &str| k.as_bytes().repeat(4);
        let store = DiskStore::open(&dir, 100_000_000, test_entry_key()).unwrap();
        let mut filled = 0;
        while rustix::fs::statvfs(&dir).unwrap().f_favail > 0 {
            let k = format!("fill/{filled}");
            store.put(&k, &image(&payload(&k)));
            filled += 1;
        }
        let start = store.errors();
        let (landed, hits, wrong) = (AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0));
        let done = AtomicBool::new(false);
        std::thread::scope(|s| {
            for _ in 0..2 {
                s.spawn(|| {
                    while !done.load(Ordering::Relaxed) {
                        for w in 0..8 {
                            for n in 0..200 {
                                let k = format!("w{w}/{n}");
                                if let Some(image) = store.get(&k) {
                                    hits.fetch_add(1, Ordering::Relaxed);
                                    if image.bytes[..] != payload(&k)[..] {
                                        wrong.fetch_add(1, Ordering::Relaxed);
                                    }
                                }
                            }
                        }
                    }
                });
            }
            let writers: Vec<_> = (0..8)
                .map(|w| {
                    let (store, landed) = (&store, &landed);
                    s.spawn(move || {
                        for n in 0..200 {
                            let k = format!("w{w}/{n}");
                            store.put(&k, &image(&payload(&k)));
                            if store.contains(&k) {
                                landed.fetch_add(1, Ordering::Relaxed);
                            }
                        }
                    })
                })
                .collect();
            for writer in writers {
                writer.join().unwrap();
            }
            done.store(true, Ordering::Relaxed);
        });
        let order = lru_order(&store);
        let missing = order
            .iter()
            .filter(|k| !store.file_for(&key_stem(k)).exists())
            .count();
        let claims = store.inner.lock().unwrap().claims.len();
        eprintln!(
            "live: 1,600 writes by 8 writers at the capacity of {filled} entries, {ROOM_TRIES} tries: {} dropped, {} landed; {} indexed, {} files, {missing} indexed without a file, {claims} claims left; readers: {} hits, {} wrong",
            store.errors() - start,
            landed.load(Ordering::Relaxed),
            order.len(),
            files_in(&dir),
            hits.load(Ordering::Relaxed),
            wrong.load(Ordering::Relaxed)
        );
        assert_eq!((missing, claims, wrong.load(Ordering::Relaxed)), (0, 0, 0));
        assert_eq!(files_in(&dir), order.len());
        assert!(block_bytes_add_up(&store));
        assert!(store.fruitless_writes.load(Ordering::Relaxed) < FRUITLESS_WRITES);
    }

    #[test]
    fn a_truncated_file_is_a_miss_and_is_removed() {
        let dir = temp_dir("corrupt");
        let store = DiskStore::open(&dir, 1_000_000, test_entry_key()).unwrap();
        store.put("k", &image(b"payload"));
        let file = store.file_for(&key_stem("k"));
        let data = std::fs::read(&file).unwrap();
        std::fs::write(&file, &data[..data.len() / 2]).unwrap();
        assert_eq!(store.get("k"), None);
        assert!(!file.exists(), "the corrupt file was cleaned up");
        // A payload-only truncation (header intact) is caught
        // by the header's payload length too.
        store.put("k", &image(b"payload"));
        let data = std::fs::read(&file).unwrap();
        std::fs::write(&file, &data[..data.len() - 3]).unwrap();
        assert_eq!(store.get("k"), None);
        // And the slot simply works again on the next store.
        store.put("k", &image(b"payload"));
        assert!(store.get("k").is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn groups_round_trip_and_group_purge_survives_reopen() {
        let dir = temp_dir("groups");
        {
            let store = DiskStore::open(&dir, 1_000_000, test_entry_key()).unwrap();
            store.put("a", &grouped_image(b"1", &["thumb"]));
            store.put("b", &grouped_image(b"2", &["thumb", "hero"]));
            store.put("c", &grouped_image(b"3", &["hero"]));
            assert_eq!(store.get("b").unwrap().groups, ["thumb", "hero"]);
        }
        // Reopen: the scan re-indexes groups from the file
        // headers, so group purge works across restarts.
        let store = DiskStore::open(&dir, 1_000_000, test_entry_key()).unwrap();
        assert_eq!(store.purge_group("thumb"), 2);
        assert!(store.get("a").is_none());
        assert!(store.get("b").is_none());
        assert!(store.get("c").is_some());
        assert_eq!(store.purge_group("thumb"), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A stored entry with the given raw header count and
    /// length fields, for parser hardening tests. The MAC
    /// is computed correctly over the crafted body, so the
    /// field checks are what reject these, never the MAC.
    fn crafted_entry(group_count: &str, key_len: &str, payload_len: &str, tail: &[u8]) -> Vec<u8> {
        let mut body = format!(
            "png\n-\n{group_count}\n{key_len}\n{payload_len}\n\"00000000000000000000000000000000\"\n-\n"
        )
        .into_bytes();
        body.extend_from_slice(tail);
        let mac = entry_mac(&test_entry_key(), &body);
        let mac_hex: String = mac.iter().map(|b| format!("{b:02x}")).collect();
        let mut v = format!("{MAGIC}\n{mac_hex}\n").into_bytes();
        v.extend_from_slice(&body);
        v
    }

    #[test]
    fn parser_rejects_counts_and_lengths_it_cannot_trust() {
        // Control: a normal entry with groups parses.
        let good = serialize_entry("k", &grouped_image(b"x", &["a", "b"]), &test_entry_key());
        let (key, parsed) = parse_entry(&good, &test_entry_key()).unwrap();
        assert_eq!(key, "k");
        assert_eq!(parsed.groups, ["a", "b"]);
        // A group count far beyond the bytes present is
        // rejected before any allocation is sized by it
        // (R2-13b: a tiny header used to force a multi-GB
        // with_capacity, or a capacity-overflow panic).
        let huge = usize::MAX.to_string();
        let key = test_entry_key();
        assert_eq!(
            parse_entry(&crafted_entry(&huge, "0", "0", b""), &key),
            None
        );
        assert_eq!(
            parse_entry(&crafted_entry("1000000", "1", "0", b"k\n"), &key),
            None
        );
        // Length fields at usize::MAX must fail the parse,
        // not wrap the offset arithmetic: key length,
        // payload length, and a group's length alike.
        assert_eq!(
            parse_entry(&crafted_entry("0", &huge, "0", b""), &key),
            None
        );
        assert_eq!(
            parse_entry(&crafted_entry("0", "1", &huge, b"k\n"), &key),
            None
        );
        let tail = format!("k\n{huge}\n");
        assert_eq!(
            parse_entry(&crafted_entry("1", "1", "0", tail.as_bytes()), &key),
            None
        );
        // Truncated headers and a foreign magic are misses.
        assert_eq!(parse_entry(b"CRABDISK4\n", &key), None);
        assert_eq!(parse_entry(b"CRABDISK4\npng\n", &key), None);
        // The previous format version is a miss too: its
        // files carry no MAC line, and the upgrade behavior
        // is delete on sight.
        assert_eq!(parse_entry(b"CRABDISK3\npng\n-\n0\n1\n1\nk\nx", &key), None);
        let mut foreign = serialize_entry("k", &image(b"x"), &test_entry_key());
        foreign[..9].copy_from_slice(b"CRABDISK2");
        assert_eq!(parse_entry(&foreign, &test_entry_key()), None);
    }

    #[test]
    fn boot_scan_skips_poisoned_files_and_serves_valid_entries() {
        let dir = temp_dir("poison");
        {
            let store = DiskStore::open(&dir, 1_000_000, test_entry_key()).unwrap();
            store.put("good", &image(b"payload"));
        }
        let plant = |key: &str, data: &[u8]| {
            let path = dir.join(format!("{}.bin", key_stem(key)));
            std::fs::write(&path, data).unwrap();
            path
        };
        // A header claiming a huge group count, a truncated
        // entry, and an entry larger than the whole budget
        // (internally consistent, but `put` never writes
        // one, so its size alone marks it as foreign).
        let p1 = plant(
            "evil1",
            &crafted_entry(&usize::MAX.to_string(), "0", "0", b""),
        );
        let p2 = plant("evil2", b"CRABDISK4\npng\n-");
        let big = serialize_entry("evil3", &image(&vec![7u8; 1_100_000]), &test_entry_key());
        assert!(big.len() > 1_000_000);
        let p3 = plant("evil3", &big);
        // The scan succeeds, drops all three, and still
        // serves the valid entry.
        let store = DiskStore::open(&dir, 1_000_000, test_entry_key()).unwrap();
        assert_eq!(store.stats().0, 1);
        assert!(store.get("good").is_some());
        assert!(!p1.exists() && !p2.exists() && !p3.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_entry_grown_past_the_budget_is_a_miss_on_get() {
        let dir = temp_dir("grown");
        let store = DiskStore::open(&dir, 100_000, test_entry_key()).unwrap();
        store.put("k", &image(b"small"));
        assert!(store.get("k").is_some());
        // Replace the file with a larger, internally
        // consistent entry than the budget allows, as a
        // hostile cache writer could: the read refuses it
        // instead of buffering and serving it (R2-19).
        let big = serialize_entry("k", &image(&vec![7u8; 200_000]), &test_entry_key());
        let file = store.file_for(&key_stem("k"));
        std::fs::write(&file, &big).unwrap();
        assert_eq!(store.get("k"), None);
        assert!(!file.exists(), "the oversized file was cleaned up");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_capped_read_takes_a_file_up_to_the_cap_and_no_further() {
        // Issue #644: the read sizes its buffer from the
        // file's length. A file within the cap is read whole,
        // the cap's last byte included, and one past it is
        // refused, as before.
        let dir = temp_dir("read-cap");
        let path = dir.join("entry.bin");
        const CAP: usize = 20_000;
        let bytes: Vec<u8> = (0..CAP + 1).map(|n| (n % 251) as u8).collect();
        for len in [0, 1, 4_096, 8_192, CAP - 1, CAP] {
            std::fs::write(&path, &bytes[..len]).unwrap();
            assert_eq!(
                read_capped(&path, CAP).as_deref(),
                Some(&bytes[..len]),
                "{len} bytes"
            );
        }
        std::fs::write(&path, &bytes).unwrap();
        assert_eq!(read_capped(&path, CAP), None, "a byte past the cap");
        assert_eq!(read_capped(&path, CAP + 1), Some(bytes));
        assert_eq!(read_capped(&dir.join("absent.bin"), CAP), None);
    }

    #[test]
    fn a_capped_read_sizes_its_buffer_once() {
        // Issue #644: a buffer that starts empty doubles its
        // way up, a dozen reads and as many reallocations for
        // a 20 KB entry, and ends up to twice the entry's
        // size. Sized from the file's length it is filled as
        // it stands.
        let dir = temp_dir("read-sized");
        let path = dir.join("entry.bin");
        let bytes = vec![7u8; 20_000];
        std::fs::write(&path, &bytes).unwrap();
        let data = read_capped(&path, 1_000_000).unwrap();
        assert_eq!(data, bytes);
        assert!(
            data.capacity() < bytes.len() + bytes.len() / 4,
            "a {}-byte entry was read into a buffer of {}",
            bytes.len(),
            data.capacity()
        );
    }

    #[test]
    fn a_file_that_changes_under_a_capped_read_is_read_within_the_cap_or_refused() {
        // Issue #644: the length is read when the file is
        // opened, and the file can change before it is read.
        // The read stays capped whatever that length said:
        // a file that has grown past the cap since is refused,
        // one that has grown within it or shrunk is read as
        // it now stands (and fails its MAC upstream).
        use std::io::Write;
        let dir = temp_dir("read-grown");
        let path = dir.join("entry.bin");
        const CAP: usize = 10_000;
        let append = |more: usize| {
            let mut file = std::fs::OpenOptions::new()
                .append(true)
                .open(&path)
                .unwrap();
            file.write_all(&vec![9u8; more]).unwrap();
        };
        // Grown past the cap.
        std::fs::write(&path, vec![1u8; CAP - 100]).unwrap();
        let (file, meta) = open_regular(&path).unwrap();
        let len = meta.len();
        assert_eq!(len, (CAP - 100) as u64);
        append(101);
        assert_eq!(read_open_capped(file, len, CAP), None);
        // Grown, but within the cap.
        std::fs::write(&path, vec![1u8; 4_000]).unwrap();
        let (file, meta) = open_regular(&path).unwrap();
        let len = meta.len();
        append(5_000);
        let data = read_open_capped(file, len, CAP).unwrap();
        assert_eq!(data.len(), 9_000);
        assert_eq!(data, std::fs::read(&path).unwrap());
        // Shrunk.
        std::fs::write(&path, vec![1u8; 4_000]).unwrap();
        let (file, meta) = open_regular(&path).unwrap();
        let len = meta.len();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_len(1_000)
            .unwrap();
        assert_eq!(read_open_capped(file, len, CAP), Some(vec![1u8; 1_000]));
        // A length past the cap is refused before any read,
        // whatever the file now holds.
        std::fs::write(&path, vec![1u8; 10]).unwrap();
        let (file, _) = open_regular(&path).unwrap();
        assert_eq!(read_open_capped(file, CAP as u64 + 1, CAP), None);
    }

    #[test]
    fn purge_removes_the_base_and_its_variants_only() {
        let dir = temp_dir("purge");
        let store = DiskStore::open(&dir, 1_000_000, test_entry_key()).unwrap();
        store.put("300x200/http://x/a.png", &image(b"1"));
        store.put("300x200/http://x/a.png#avif", &image(b"2"));
        store.put("300x200/http://x/a.png#avif#dpr2", &image(b"3"));
        store.put("300x200/http://x/a.png2", &image(b"4"));
        assert_eq!(store.purge_matching("300x200/http://x/a.png"), 3);
        assert!(store.get("300x200/http://x/a.png").is_none());
        assert!(store.get("300x200/http://x/a.png#avif").is_none());
        assert!(store.get("300x200/http://x/a.png2").is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tampered_entries_fail_the_mac_and_read_as_misses() {
        let key = test_entry_key();
        let good = serialize_entry("k", &grouped_image(b"payload", &["hero"]), &key);
        assert!(parse_entry(&good, &key).is_some());
        // A flipped payload byte: the entry is internally
        // consistent in every field, but it is not what the
        // key holder wrote (R2-13 part a).
        let mut tampered = good.clone();
        let last = tampered.len() - 1;
        tampered[last] ^= 0xFF;
        assert_eq!(parse_entry(&tampered, &key), None);
        // A flipped header byte (the stored key itself).
        let mut tampered = good.clone();
        let pos = tampered.windows(1).position(|w| w == b"k").unwrap();
        tampered[pos] = b'X';
        assert_eq!(parse_entry(&tampered, &key), None);
        // A forged MAC line over an attacker's own body.
        let mut forged = good.clone();
        forged[10] = if forged[10] == b'a' { b'b' } else { b'a' };
        assert_eq!(parse_entry(&forged, &key), None);
        // An entry written under one secret does not verify
        // under another (a replica with the wrong secret, or
        // a rotation that has closed): a miss, never served.
        let other = crate::url::entry_key(b"a different secret entirely");
        assert_eq!(parse_entry(&good, &other), None);
        // End to end through the store: a file tampered on
        // disk after indexing is a miss and is cleaned up, and
        // so is a file planted before boot, which the boot scan
        // indexes by its header (issue #803) and the first read
        // deletes.
        let dir = temp_dir("tampered");
        let store = DiskStore::open(&dir, 1_000_000, key.clone()).unwrap();
        store.put("k", &image(b"payload"));
        let file = store.file_for(&key_stem("k"));
        let mut data = std::fs::read(&file).unwrap();
        let last = data.len() - 1;
        data[last] ^= 0xFF;
        std::fs::write(&file, &data).unwrap();
        assert_eq!(store.get("k"), None);
        assert!(!file.exists());
        let planted = dir.join(format!("{}.bin", key_stem("planted")));
        let mut forged = serialize_entry("planted", &image(b"forged"), &key);
        let last = forged.len() - 1;
        forged[last] ^= 0xFF;
        std::fs::write(&planted, &forged).unwrap();
        let store = DiskStore::open(&dir, 1_000_000, key).unwrap();
        assert_eq!(store.stats().0, 1, "the planted file indexed by its header");
        assert_eq!(store.get("planted"), None);
        assert_eq!(store.stats(), (0, 0));
        assert!(!planted.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn learned_groups_union_provenance_and_persist() {
        let dir = temp_dir("merge");
        {
            let store = DiskStore::open(&dir, 1_000_000, test_entry_key()).unwrap();
            store.put("k", &grouped_image(b"x", &["thumb"]));
            // A later spelling brings a second group: the
            // stored set grows to the union (R2-15), and a
            // repeat learn changes nothing.
            let grew = |learned| matches!(learned, Learned::Indexed { grew: true, .. });
            assert!(grew(store.learn_groups(
                "k",
                &["hero".to_string()],
                Bucket::Unknown
            )));
            assert!(!grew(store.learn_groups(
                "k",
                &["thumb".to_string()],
                Bucket::Unknown
            )));
            assert_eq!(store.get("k").unwrap().groups, ["hero", "thumb"]);
            assert_eq!(
                store.learn_groups("missing", &["hero".to_string()], Bucket::Unknown),
                Learned::Absent
            );
            // The drain writes the union into the file.
            store.drain_now();
        }
        // The union is in the file, so it survives a
        // reopen and either group purges the entry.
        let store = DiskStore::open(&dir, 1_000_000, test_entry_key()).unwrap();
        assert_eq!(store.purge_group("hero"), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn purge_source_removes_every_derivative_of_the_source() {
        let dir = temp_dir("purgesource");
        let store = DiskStore::open(&dir, 1_000_000, test_entry_key()).unwrap();
        store.put("300x200/file:///heroes/cat.jpg", &image(b"1"));
        store.put("300x200/file:///heroes/cat.jpg#cfgab12#avif", &image(b"2"));
        store.put("600x400/file:///heroes/cat.jpg", &image(b"3"));
        store.put("300x200/file:///heroes/cat.jpg2", &image(b"4"));
        store.put("300x200/file:///heroes/dog.jpg", &image(b"5"));
        assert_eq!(store.purge_source("file:///heroes/cat.jpg"), 3);
        assert!(store.get("300x200/file:///heroes/cat.jpg").is_none());
        assert!(store.get("600x400/file:///heroes/cat.jpg").is_none());
        // A different source that merely shares a prefix,
        // and an unrelated source, are untouched.
        assert!(store.get("300x200/file:///heroes/cat.jpg2").is_some());
        assert!(store.get("300x200/file:///heroes/dog.jpg").is_some());
        assert_eq!(store.purge_source("file:///heroes/cat.jpg"), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Replaces whatever is at `path` with a FIFO.
    #[cfg(unix)]
    fn make_fifo(path: &Path) {
        let _ = std::fs::remove_file(path);
        let status = std::process::Command::new("mkfifo")
            .arg(path)
            .status()
            .expect("run mkfifo");
        assert!(status.success(), "mkfifo {}: {status}", path.display());
    }

    /// Runs `f` on a thread of its own and returns its result,
    /// failing the test if `f` is still running after a while
    /// (issue #545). A plain open of a FIFO for reading waits
    /// until a writer appears, so a store that opens the FIFO
    /// at `fifo` that way never returns. A read of a FIFO
    /// whose `writer` stays open waits for its data, so a
    /// store that reads one never returns either. Past the
    /// limit, this closes `writer` and opens the FIFO's write
    /// end until the thread finishes, so the test fails naming
    /// `what` instead of hanging.
    #[cfg(unix)]
    fn unparked<T: Send>(
        fifo: &Path,
        mut writer: Option<rustix::fd::OwnedFd>,
        what: &str,
        f: impl FnOnce() -> T + Send,
    ) -> T {
        use std::sync::mpsc::RecvTimeoutError;
        const LIMIT: std::time::Duration = std::time::Duration::from_secs(10);
        std::thread::scope(|scope| {
            let (done_tx, done_rx) = std::sync::mpsc::channel();
            let worker = scope.spawn(move || {
                let out = f();
                let _ = done_tx.send(());
                out
            });
            if let Err(RecvTimeoutError::Timeout) = done_rx.recv_timeout(LIMIT) {
                // With its only writer gone, a read of the FIFO
                // sees the end of file.
                drop(writer.take());
                while !worker.is_finished() {
                    // Opening the write end lets a reader waiting
                    // in open(2) go, and closing it is the end of
                    // file that reader sees. With no reader the
                    // open fails at once (ENXIO), so this never
                    // waits itself.
                    use rustix::fs::{Mode, OFlags};
                    drop(rustix::fs::open(
                        fifo,
                        OFlags::WRONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
                        Mode::empty(),
                    ));
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                panic!("{what} was still blocked on the FIFO after {LIMIT:?}");
            }
            worker.join().unwrap()
        })
    }

    #[cfg(unix)]
    #[test]
    fn a_fifo_at_an_entry_path_is_a_miss_and_is_removed() {
        // Issue #545: a lookup must not open a FIFO that took
        // an entry's place and wait for a writer. It is a
        // corrupt entry: a miss, never served, and deleted.
        let dir = temp_dir("fifo-get");
        let store = DiskStore::open(&dir, 1_000_000, test_entry_key()).unwrap();
        store.put("k", &image(b"payload"));
        let path = store.file_for(&key_stem("k"));
        make_fifo(&path);
        let got = unparked(&path, None, "a lookup", || store.get("k"));
        assert!(got.is_none(), "a FIFO is never served");
        assert!(!store.contains("k"), "the key leaves the index");
        assert!(
            std::fs::symlink_metadata(&path).is_err(),
            "the FIFO is deleted like a corrupt entry"
        );
        // The key stores and serves again.
        store.put("k", &image(b"payload"));
        assert_eq!(store.get("k").unwrap().bytes.as_ref(), b"payload");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn the_boot_scan_skips_a_fifo_at_an_entry_path_unopened() {
        // Issue #545: a FIFO named like an entry held the boot
        // scan in open(2), so the server never listened. The
        // scan skips anything that is not a regular file
        // without opening it, and leaves it in place.
        let dir = temp_dir("fifo-scan");
        {
            let store = DiskStore::open(&dir, 1_000_000, test_entry_key()).unwrap();
            store.put("good", &image(b"payload"));
        }
        let fifo = dir.join(format!("{}.bin", key_stem("planted")));
        make_fifo(&fifo);
        let store = unparked(&fifo, None, "the boot scan", || {
            DiskStore::open(&dir, 1_000_000, test_entry_key())
        })
        .unwrap();
        assert_eq!(store.stats().0, 1, "only the real entry is indexed");
        assert_eq!(store.get("good").unwrap().bytes.as_ref(), b"payload");
        let meta = std::fs::symlink_metadata(&fifo).expect("the FIFO is left in place");
        assert!(std::os::unix::fs::FileTypeExt::is_fifo(&meta.file_type()));
        // A write of that key replaces the FIFO with an entry.
        store.put("planted", &image(b"fresh"));
        assert_eq!(store.get("planted").unwrap().bytes.as_ref(), b"fresh");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn a_fifo_with_a_writer_at_an_entry_path_is_a_miss() {
        // Issue #545: while a writer holds the FIFO open, the
        // open does not wait but a read does, for data that
        // may never come. The type check on the open file is
        // what keeps a lookup from reading it.
        use rustix::fs::{Mode, OFlags};
        let dir = temp_dir("fifo-writer-get");
        let store = DiskStore::open(&dir, 1_000_000, test_entry_key()).unwrap();
        store.put("k", &image(b"payload"));
        let path = store.file_for(&key_stem("k"));
        make_fifo(&path);
        // A write end opens without waiting only while the
        // FIFO has a reader, so a reader opens first and goes
        // once the writer is in.
        let reader = rustix::fs::open(
            &path,
            OFlags::RDONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .expect("open the FIFO's read end");
        let writer = rustix::fs::open(
            &path,
            OFlags::WRONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .expect("open the FIFO's write end");
        drop(reader);
        let got = unparked(&path, Some(writer), "a lookup", || store.get("k"));
        assert!(got.is_none(), "a FIFO is never served");
        assert!(!store.contains("k"), "the key leaves the index");
        assert!(
            std::fs::symlink_metadata(&path).is_err(),
            "the FIFO is deleted like a corrupt entry"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_at_an_entry_path_is_a_miss_and_is_removed() {
        // Issue #545: the boot scan skips a symlink, and a
        // lookup does not follow one either, even to a valid
        // entry. It is a corrupt entry: a miss, never served,
        // and the link is deleted while its target stays.
        let dir = temp_dir("symlink-get");
        let store = DiskStore::open(&dir, 1_000_000, test_entry_key()).unwrap();
        store.put("k", &image(b"payload"));
        let path = store.file_for(&key_stem("k"));
        let target = dir.join("moved-entry");
        std::fs::rename(&path, &target).unwrap();
        std::os::unix::fs::symlink(&target, &path).unwrap();
        assert!(store.get("k").is_none(), "a symlink is never followed");
        assert!(!store.contains("k"), "the key leaves the index");
        assert!(
            std::fs::symlink_metadata(&path).is_err(),
            "the link is deleted like a corrupt entry"
        );
        assert!(target.is_file(), "the link's target is left alone");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_read_with_no_wait_serves_only_a_regular_entry_of_its_own_key() {
        // Issue #797, keeping issue #545: the read a request
        // makes on its own task opens and checks what is at the
        // entry path as a slot's read does. It does not follow a
        // symlink, even to the key's own valid copy, does not
        // wait on a FIFO with a writer, reads nothing that is not
        // a regular file, and serves no copy of another key, none
        // past its size limit and none whose record went. Each is
        // left to the slot's read, which removes what is not the
        // key's entry, and none turns the reads off.
        use rustix::fs::{Mode, OFlags};
        let dir = temp_dir("cached-kinds");
        let store = DiskStore::open(&dir, 1_000_000, test_entry_key()).unwrap();
        store.put("k", &image(b"payload"));
        if !store.cached_reads.on.load(Ordering::Relaxed) {
            eprintln!("skipped: this volume takes no reads without a wait");
            return;
        }
        let id = match store.get_cached("k") {
            CachedRead::Hit(image, id) => {
                assert_eq!(image.bytes.as_ref(), b"payload");
                id
            }
            other => panic!("the cached entry read {other:?}"),
        };
        let waits = |read: CachedRead| matches!(read, CachedRead::Wait);
        let path = store.file_for(&key_stem("k"));
        let moved = dir.join("moved-entry");
        std::fs::rename(&path, &moved).unwrap();
        std::os::unix::fs::symlink(&moved, &path).unwrap();
        assert!(waits(store.get_cached("k")), "a symlink was followed");
        std::fs::remove_file(&path).unwrap();
        store.put("other", &image(b"other"));
        std::fs::copy(store.file_for(&key_stem("other")), &path).unwrap();
        assert!(waits(store.get_cached("k")), "another key's copy served");
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        assert!(waits(store.get_cached("k")), "a directory was read");
        std::fs::remove_dir(&path).unwrap();
        make_fifo(&path);
        // A write end opens without waiting only while the FIFO
        // has a reader, so a reader opens first.
        let flags = OFlags::NONBLOCK | OFlags::CLOEXEC;
        let reader = rustix::fs::open(&path, OFlags::RDONLY | flags, Mode::empty()).unwrap();
        let writer = rustix::fs::open(&path, OFlags::WRONLY | flags, Mode::empty()).unwrap();
        drop(reader);
        let read = unparked(&path, Some(writer), "a read with no wait", || {
            store.get_cached("k")
        });
        assert!(waits(read), "a FIFO was read");
        assert!(store.cached_reads.on.load(Ordering::Relaxed));
        // The slot's read removes the FIFO as before.
        assert!(store.get("k").is_none());
        assert!(!store.contains("k"));
        assert!(std::fs::symlink_metadata(&path).is_err());
        // A copy past the limit is read through a slot.
        let large = vec![7u8; CACHED_READ_MAX + 1];
        store.put("large", &image(&large));
        assert!(waits(store.get_cached("large")), "a large copy read");
        assert_eq!(store.get("large").unwrap().bytes.as_ref(), &large[..]);
        // A copy whose record went is a miss, as for a slot.
        store.put("k", &image(b"payload"));
        assert!(!store.forget_if("k", id), "the old record came back");
        let CachedRead::Hit(_, id) = store.get_cached("k") else {
            panic!("the rewritten entry was not read");
        };
        assert!(store.forget_if("k", id));
        assert!(matches!(store.get_cached("k"), CachedRead::Miss));
        assert!(matches!(store.get_cached("unknown"), CachedRead::Miss));
        assert!(store.cached_reads.on.load(Ordering::Relaxed));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_read_with_no_wait_opens_another_users_entry_again_without_o_noatime() {
        // Issue #797: a file another user owns refuses O_NOATIME
        // with EPERM, as an entry directory a deployment copied
        // in as another user would. The read opens it again
        // without the flag and serves it, the opens go without
        // it from then on, and the reads stay on. Making such a
        // file needs root, so the store refuses the flag here as
        // the kernel does.
        let dir = temp_dir("cached-owner");
        let store = DiskStore::open(&dir, 1_000_000, test_entry_key()).unwrap();
        store.put("k", &image(b"payload"));
        if !store.cached_reads.on.load(Ordering::Relaxed) {
            eprintln!("skipped: this volume takes no reads without a wait");
            return;
        }
        let reads = &store.cached_reads;
        reads.owned_by_another.store(true, Ordering::Relaxed);
        let hit = |opens: usize| {
            let before = store.cached_read_opens();
            let read = store.get_cached("k");
            assert!(
                matches!(&read, CachedRead::Hit(image, _) if image.bytes.as_ref() == b"payload"),
                "another user's entry read {read:?}"
            );
            assert_eq!(store.cached_read_opens() - before, opens);
        };
        hit(2);
        assert!(reads.updates_atime.load(Ordering::Relaxed));
        assert!(
            reads.on.load(Ordering::Relaxed),
            "EPERM turned the reads off"
        );
        hit(1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn the_boot_scan_leaves_a_symlink_or_directory_at_an_entry_path_unindexed() {
        // Issue #545: the scan skips anything that is not a
        // regular file, not only a FIFO. A symlink, even to a
        // valid entry, is not followed, indexed or deleted, and
        // neither is a directory. Only the symlink pins the
        // skip: a directory that reached the read would be
        // refused there, and `remove_file` cannot delete it.
        let dir = temp_dir("symlink-dir-scan");
        let (link, target) = {
            let store = DiskStore::open(&dir, 1_000_000, test_entry_key()).unwrap();
            store.put("good", &image(b"payload"));
            store.put("linked", &image(b"payload"));
            let link = store.file_for(&key_stem("linked"));
            let target = dir.join("moved-entry");
            std::fs::rename(&link, &target).unwrap();
            std::os::unix::fs::symlink(&target, &link).unwrap();
            (link, target)
        };
        let planted = dir.join(format!("{}.bin", key_stem("planted")));
        std::fs::create_dir(&planted).unwrap();
        let store = DiskStore::open(&dir, 1_000_000, test_entry_key()).unwrap();
        assert!(!store.contains("linked"), "a symlink is never indexed");
        let meta = std::fs::symlink_metadata(&link).expect("the symlink is left in place");
        assert!(meta.file_type().is_symlink());
        assert!(target.is_file(), "the link's target is left alone");
        assert!(planted.is_dir(), "the directory is left in place");
        assert_eq!(store.stats().0, 1, "only the real entry is indexed");
        assert_eq!(store.get("good").unwrap().bytes.as_ref(), b"payload");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // Issue #572: the index as the groups' authority, the
    // claims, and the background drain.

    fn groups(names: &[&str]) -> Vec<String> {
        names.iter().map(|g| g.to_string()).collect()
    }

    /// The groups in `key`'s entry file, as the boot scan
    /// reads them.
    fn file_groups(store: &DiskStore, key: &str) -> Vec<String> {
        let data = std::fs::read(store.file_for(&key_stem(key))).unwrap();
        parse_entry_header(&data, data.len()).unwrap().groups
    }

    fn grew(learned: Learned) -> bool {
        matches!(learned, Learned::Indexed { grew: true, .. })
    }

    /// A hook that holds every operation of `kind` until the
    /// returned sender sends or drops, and reports each one it
    /// holds on the returned receiver.
    fn hold_kind(
        kind: OpKind,
    ) -> (
        TestHold,
        std::sync::mpsc::Receiver<()>,
        std::sync::mpsc::Sender<()>,
    ) {
        let (held_tx, held_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let held_tx = Mutex::new(held_tx);
        let release_rx = Mutex::new(release_rx);
        let hook: TestHold = Arc::new(move |op, _| {
            if op == kind {
                let _ = held_tx.lock().unwrap().send(());
                let _ = release_rx.lock().unwrap().recv();
            }
            Ok(())
        });
        (hook, held_rx, release_tx)
    }

    #[test]
    fn learn_groups_records_in_the_index_and_get_unions_while_the_file_is_behind() {
        let dir = temp_dir("learn");
        let store = DiskStore::open(&dir, 1_000_000, test_entry_key()).unwrap();
        store.put("k", &grouped_image(b"x", &["a"]));
        assert!(grew(store.learn_groups(
            "k",
            &groups(&["c"]),
            Bucket::Unknown
        )));
        assert_eq!(store.get("k").unwrap().groups, ["a", "c"]);
        assert_eq!(file_groups(&store, "k"), ["a"], "no file I/O at learn");
        assert_eq!(store.backlog().behind, 1);
        store.drain_now();
        assert_eq!(file_groups(&store, "k"), ["a", "c"]);
        assert_eq!(store.backlog(), Backlog::default());
        assert!(!grew(store.learn_groups(
            "k",
            &groups(&["c"]),
            Bucket::Unknown
        )));
        assert_eq!(
            store.learn_groups("missing", &groups(&["c"]), Bucket::Unknown),
            Learned::Absent
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn get_keeps_the_file_group_order_when_up_to_date() {
        let dir = temp_dir("order");
        let store = DiskStore::open(&dir, 1_000_000, test_entry_key()).unwrap();
        store.put("k", &grouped_image(b"x", &["thumb", "hero"]));
        assert!(!grew(store.learn_groups(
            "k",
            &groups(&["hero"]),
            Bucket::Unknown
        )));
        assert_eq!(store.get("k").unwrap().groups, ["thumb", "hero"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_write_for_an_indexed_key_learns_and_never_replaces() {
        let dir = temp_dir("held");
        let store = Arc::new(DiskStore::open(&dir, 1_000_000, test_entry_key()).unwrap());
        store.put("k", &grouped_image(b"x", &["a"]));
        let etag = store.get("k").unwrap().etag;
        let writes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = writes.clone();
        store.set_hold(Some(Arc::new(move |kind, _| {
            if kind == OpKind::Write {
                counted.fetch_add(1, Ordering::SeqCst);
            }
            Ok(())
        })));
        let plan = store.begin_write("k", &groups(&["c"]), Bucket::Unknown, true);
        assert!(matches!(
            plan,
            WritePlan::Held(Learned::Indexed { grew: true, .. })
        ));
        assert_eq!(writes.load(Ordering::SeqCst), 0);
        let held = store.get("k").unwrap();
        assert_eq!((held.etag, held.groups), (etag, groups(&["a", "c"])));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_write_in_flight_collects_groups_learned_meanwhile() {
        let dir = temp_dir("in-flight");
        let store = Arc::new(DiskStore::open(&dir, 1_000_000, test_entry_key()).unwrap());
        let WritePlan::Claimed(claim) =
            store.begin_write("k", &groups(&["c"]), Bucket::Unknown, true)
        else {
            panic!("the key was not claimed");
        };
        assert_eq!(
            store.learn_groups("k", &groups(&["d"]), Bucket::Unknown),
            Learned::InFlight
        );
        assert_eq!(store.known_groups("k").unwrap(), ["c", "d"]);
        // A group learned while the file is written lands too.
        let (hook, held, release) = hold_kind(OpKind::Write);
        store.set_hold(Some(hook));
        let writer = {
            let store = store.clone();
            std::thread::spawn(move || store.land(claim, &grouped_image(b"x", &["c"])))
        };
        held.recv().unwrap();
        store.learn_groups("k", &groups(&["e"]), Bucket::Unknown);
        drop(release);
        let landed = writer.join().unwrap().unwrap();
        assert_eq!(landed.groups, ["c", "d", "e"]);
        store.set_hold(None);
        assert_eq!(file_groups(&store, "k"), ["c", "d"]);
        store.drain_now();
        assert_eq!(file_groups(&store, "k"), ["c", "d", "e"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_dropped_write_claim_unregisters() {
        let dir = temp_dir("dropped-claim");
        let store = Arc::new(DiskStore::open(&dir, 1_000_000, test_entry_key()).unwrap());
        let plan = store.begin_write("k", &groups(&["c"]), Bucket::Unknown, true);
        assert!(matches!(plan, WritePlan::Claimed(_)));
        drop(plan);
        assert_eq!(store.known_groups("k"), None);
        let plan = store.begin_write("k", &[], Bucket::Unknown, true);
        assert!(matches!(plan, WritePlan::Claimed(_)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_second_write_of_a_key_joins_the_first() {
        let dir = temp_dir("join");
        let store = Arc::new(DiskStore::open(&dir, 1_000_000, test_entry_key()).unwrap());
        let WritePlan::Claimed(claim) =
            store.begin_write("k", &groups(&["c"]), Bucket::Unknown, true)
        else {
            panic!("the key was not claimed");
        };
        assert!(matches!(
            store.begin_write("k", &groups(&["d"]), Bucket::Unknown, true),
            WritePlan::Joined
        ));
        let landed = store.land(claim, &grouped_image(b"x", &["c"])).unwrap();
        assert_eq!(landed.groups, ["c", "d"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_write_in_flight_when_its_key_is_purged_never_lands() {
        // A purge that covers a write in flight dooms it: the
        // write began before the purge, and its copy must not
        // stand once the purge's tombstones are gone.
        let dir = temp_dir("doomed");
        let store = Arc::new(DiskStore::open(&dir, 1_000_000, test_entry_key()).unwrap());
        for (key, target) in [
            ("k1", PurgeTarget::Group("g".into())),
            ("k2", PurgeTarget::Key("k2".into())),
        ] {
            let WritePlan::Claimed(claim) =
                store.begin_write(key, &groups(&["g"]), Bucket::Unknown, true)
            else {
                panic!("the key was not claimed");
            };
            assert_eq!(store.purge(&target).0, 0);
            assert_eq!(store.land(claim, &grouped_image(b"x", &["g"])), None);
            assert!(!store.contains(key));
            assert!(!store.file_for(&key_stem(key)).exists());
            // The key is free for the next write.
            assert!(matches!(
                store.begin_write(key, &[], Bucket::Unknown, true),
                WritePlan::Claimed(_)
            ));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_doomed_write_teaches_no_known_groups() {
        // A copy written below takes the groups this process
        // knows. Those of a write a purge doomed are under the
        // purge, and would make that copy one the purge drops.
        let dir = temp_dir("doomed-known");
        let store = Arc::new(DiskStore::open(&dir, 1_000_000, test_entry_key()).unwrap());
        let WritePlan::Claimed(claim) =
            store.begin_write("k", &groups(&["g"]), Bucket::Unknown, true)
        else {
            panic!("the key was not claimed");
        };
        assert_eq!(store.known_groups("k"), Some(groups(&["g"])));
        store.purge(&PurgeTarget::Group("g".into()));
        assert_eq!(store.known_groups("k"), None);
        drop(claim);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A hook that fails the next unlink, as a disk with a
    /// passing fault does, and lets the rest through.
    fn fail_next_unlink() -> TestHold {
        let failed = std::sync::atomic::AtomicBool::new(false);
        Arc::new(move |op, _| {
            if op == OpKind::Unlink && !failed.swap(true, Ordering::SeqCst) {
                return Err(std::io::Error::from_raw_os_error(5));
            }
            Ok(())
        })
    }

    /// Claim `key` for a write of `bytes` in `group` and land it
    /// on another thread, held in its file write until the
    /// returned sender sends or drops.
    fn held_write(
        store: &Arc<DiskStore>,
        key: &str,
        bytes: &'static [u8],
        group: &str,
    ) -> (
        std::thread::JoinHandle<Option<Landed>>,
        std::sync::mpsc::Sender<()>,
    ) {
        let WritePlan::Claimed(claim) =
            store.begin_write(key, &groups(&[group]), Bucket::Unknown, true)
        else {
            panic!("the key was not claimed");
        };
        let (hook, held, release) = hold_kind(OpKind::Write);
        store.set_hold(Some(hook));
        let writer = {
            let (store, group) = (store.clone(), group.to_string());
            std::thread::spawn(move || store.land(claim, &grouped_image(bytes, &[&group])))
        };
        held.recv().unwrap();
        (writer, release)
    }

    #[test]
    fn a_purge_deletes_the_file_of_a_write_it_dooms_though_the_first_unlink_fails() {
        // Issue #572 second review: a doomed write unlinked its
        // file once when it landed, a failure ignored, and its
        // purge queued nothing, so the purge's waits and its
        // bucket tombstone did not wait for the file, and a
        // restart indexed it in the purged group.
        let dir = temp_dir("doomed-deletion");
        let store = Arc::new(DiskStore::open(&dir, 1_000_000, test_entry_key()).unwrap());
        let (writer, release) = held_write(&store, "k", b"v", "g");
        let (removed, seqs) = store.purge(&PurgeTarget::Group("g".into()));
        assert_eq!(removed, 0);
        assert!(store.deletions_pending(&seqs));
        store.set_hold(Some(fail_next_unlink()));
        drop(release);
        assert_eq!(writer.join().unwrap(), None);
        assert!(store.file_for(&key_stem("k")).exists());
        assert!(
            store.deletions_pending(&seqs),
            "the failed unlink is not retried"
        );
        store.set_hold(None);
        store.drain_now();
        assert!(!store.deletions_pending(&seqs));
        assert!(!store.file_for(&key_stem("k")).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_doomed_write_keeps_an_earlier_purges_deletion_of_its_key() {
        // The first purge queues the deletion of k's file. A
        // fresh write of k claims it and is doomed by a second
        // purge, so the key's one deletion job stays the first
        // purge's. The doomed landing removed that job, as a
        // landing that stands does, and its own unlink failed:
        // nothing deleted the file, and a restart served it.
        let dir = temp_dir("doomed-earlier");
        let store = Arc::new(DiskStore::open(&dir, 1_000_000, test_entry_key()).unwrap());
        store.put("k", &grouped_image(b"v1", &["g"]));
        let (_, first) = store.purge(&PurgeTarget::Group("g".into()));
        let (writer, release) = held_write(&store, "k", b"v2", "g");
        store.purge(&PurgeTarget::Group("g".into()));
        store.set_hold(Some(fail_next_unlink()));
        drop(release);
        assert_eq!(writer.join().unwrap(), None);
        assert!(store.deletions_pending(&first));
        store.set_hold(None);
        store.drain_now();
        assert!(!store.file_for(&key_stem("k")).exists());
        drop(store);
        let reopened = DiskStore::open(&dir, 1_000_000, test_entry_key()).unwrap();
        assert!(
            reopened.get("k").is_none(),
            "a restart serves the doomed copy"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_deletion_queued_outside_a_purge_is_held_by_the_first_purge_that_covers_it() {
        // Issue #572 fourth review: a lookup that finds a copy
        // under a purge removes it and queues its deletion before
        // the purge's disk step, or after a restart. The first
        // purge that covers the copy takes that deletion over and
        // holds its tombstones for it; a purge that does not
        // cover it, and a repeat purge, record nothing.
        let dir = temp_dir("unheld-taken-over");
        let store = Arc::new(DiskStore::open(&dir, 1_000_000, test_entry_key()).unwrap());
        store.put("k", &grouped_image(b"v1", &["g"]));
        let (_, id) = store.get_with_id("k").unwrap();
        assert!(store.forget_if("k", id));
        let (_, other) = store.purge_waiting(&PurgeTarget::Group("h".into()));
        assert!(other.earlier.is_empty() && !other.pending());
        let (_, first) = store.purge_waiting(&PurgeTarget::Group("g".into()));
        assert_eq!(first.earlier.len(), 1);
        assert!(first.pending());
        let (_, repeat) = store.purge_waiting(&PurgeTarget::Group("g".into()));
        assert!(repeat.earlier.is_empty() && !repeat.pending());
        store.drain_now();
        assert!(!store.file_for(&key_stem("k")).exists());
        assert!(!first.pending());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn purges_remove_records_at_once_and_queue_the_files() {
        let dir = temp_dir("purge-queue");
        let store = DiskStore::open(&dir, 1_000_000, test_entry_key()).unwrap();
        store.put("a", &image(b"1"));
        store.put("a#avif", &image(b"2"));
        store.put("b", &image(b"3"));
        let (removed, seqs) = store.purge(&PurgeTarget::Key("a".into()));
        assert_eq!((removed, seqs.end - seqs.start), (2, 2));
        assert!(!store.contains("a") && !store.contains("a#avif"));
        assert!(
            store.file_for(&key_stem("a")).exists(),
            "no file I/O at purge"
        );
        assert!(store.deletions_pending(&seqs));
        assert_eq!(store.backlog().deletions, 2);
        store.drain_now();
        assert!(!store.file_for(&key_stem("a")).exists());
        assert!(!store.file_for(&key_stem("a#avif")).exists());
        assert!(!store.deletions_pending(&seqs));
        assert!(store.get("b").is_some());
        // A purge that matched nothing queued nothing.
        let (removed, seqs) = store.purge(&PurgeTarget::Group("none".into()));
        assert_eq!(removed, 0);
        assert!(seqs.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn learned_groups_are_charged_and_the_next_landing_evicts_to_fit() {
        let dir = temp_dir("learn-charge");
        let payload = vec![7u8; 100];
        let file = serialize_entry("a", &image(&payload), &test_entry_key()).len();
        let budget = 2 * charge_in(&dir, "a", file) + 200;
        let store = DiskStore::open(&dir, budget, test_entry_key()).unwrap();
        store.put("a", &image(&payload));
        store.put("b", &image(&payload));
        let before = store.stats().1;
        let group = "g".repeat(300);
        store.learn_groups("a", std::slice::from_ref(&group), Bucket::Unknown);
        assert!(
            store.stats().1 > before,
            "the learned group was not charged"
        );
        assert!(store.stats().1 > budget, "the learn itself evicts nothing");
        store.put("c", &image(&payload));
        assert!(store.stats().1 <= budget);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_evicted_key_is_unlinked_under_a_claim() {
        let dir = temp_dir("evict-claim");
        let payload = vec![7u8; 100];
        let file = serialize_entry("a", &image(&payload), &test_entry_key()).len();
        let budget = charge_in(&dir, "a", file) + 50;
        let store = Arc::new(DiskStore::open(&dir, budget, test_entry_key()).unwrap());
        store.put("a", &image(&payload));
        let (hook, held, release) = hold_kind(OpKind::Unlink);
        store.set_hold(Some(hook));
        let writer = {
            let store = store.clone();
            let payload = payload.clone();
            std::thread::spawn(move || store.put("b", &image(&payload)))
        };
        // The landing of `b` evicts `a` and deletes its file
        // under `a`'s claim: a fresh write of `a` meanwhile
        // writes nothing.
        held.recv().unwrap();
        assert!(!store.contains("a"));
        assert!(matches!(
            store.begin_write("a", &[], Bucket::Unknown, true),
            WritePlan::Busy
        ));
        drop(release);
        writer.join().unwrap();
        store.set_hold(None);
        assert!(!store.file_for(&key_stem("a")).exists());
        assert!(matches!(
            store.begin_write("a", &[], Bucket::Unknown, true),
            WritePlan::Claimed(_)
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn get_misses_when_the_record_is_replaced_during_the_read() {
        // A read of copy X whose record a purge removes and a
        // fresh write Y replaces before the read returns: X's
        // bytes are a purged copy's, and they must not serve
        // with Y's groups, which may lack the purged group.
        let dir = temp_dir("replaced-read");
        let store = Arc::new(DiskStore::open(&dir, 1_000_000, test_entry_key()).unwrap());
        store.put("k", &grouped_image(b"x", &["a"]));
        store.learn_groups("k", &groups(&["g"]), Bucket::Unknown);
        let (hook, held, release) = hold_kind(OpKind::Read);
        store.set_hold(Some(hook));
        let reader = {
            let store = store.clone();
            std::thread::spawn(move || store.get_with_id("k"))
        };
        held.recv().unwrap();
        store.set_hold(None);
        assert_eq!(store.purge(&PurgeTarget::Group("g".into())).0, 1);
        store.drain_now();
        store.put("k", &grouped_image(b"y", &["b"]));
        drop(release);
        assert_eq!(reader.join().unwrap(), None);
        assert_eq!(store.get("k").unwrap().bytes.as_ref(), b"y");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stall_lines_are_rate_limited() {
        let log = StallLog::new("disk waits ran out");
        let t0 = 1_000_000;
        let first = log.note(t0, "a disk wait ran out").unwrap();
        assert_eq!(first, "result storage: a disk wait ran out");
        for i in 1..50 {
            assert_eq!(log.note(t0 + i * 100, "a disk wait ran out"), None);
        }
        let next = log.note(t0 + STALL_LOG_EVERY_MS, "a disk wait ran out");
        assert_eq!(
            next.unwrap(),
            "result storage: a disk wait ran out; 49 more disk waits ran out since the last line"
        );
        // Every stall counts, logged or not.
        let dir = temp_dir("stall-count");
        let store = DiskStore::open(&dir, 1_000_000, test_entry_key()).unwrap();
        for _ in 0..50 {
            store.note_stall(Stall::LookupRead);
        }
        assert_eq!(store.errors(), 50);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_failed_rewrite_stays_queued_and_counted_until_it_lands() {
        let dir = temp_dir("failed-rewrite");
        let store = Arc::new(DiskStore::open(&dir, 1_000_000, test_entry_key()).unwrap());
        store.put("k", &grouped_image(b"x", &["a"]));
        store.set_hold(Some(Arc::new(|kind, _| match kind {
            OpKind::Write => Err(std::io::Error::other("disk full")),
            _ => Ok(()),
        })));
        store.learn_groups("k", &groups(&["g"]), Bucket::Unknown);
        store.kick();
        let failed = async {
            while store.errors() == 0 {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        };
        tokio::time::timeout(std::time::Duration::from_secs(5), failed)
            .await
            .unwrap();
        let backlog = store.backlog();
        assert_eq!((backlog.behind, backlog.failing), (1, 1));
        // A shutdown does not wait for a job that keeps failing.
        let started = std::time::Instant::now();
        let left = store
            .settle(tokio::time::Instant::now() + std::time::Duration::from_secs(5))
            .await;
        assert!(started.elapsed() < std::time::Duration::from_secs(1));
        assert_eq!(left.behind, 1);
        // Once the disk takes writes, the retry lands.
        store.set_hold(None);
        let landed = async {
            while file_groups(&store, "k") != ["a", "g"] {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        };
        tokio::time::timeout(std::time::Duration::from_secs(10), landed)
            .await
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while store.backlog() != Backlog::default() {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_panicking_drain_job_releases_its_claim_and_requeues() {
        let dir = temp_dir("panicking-job");
        let store = Arc::new(DiskStore::open(&dir, 1_000_000, test_entry_key()).unwrap());
        store.put("k", &image(b"x"));
        store.purge(&PurgeTarget::Key("k".into()));
        store.set_hold(Some(Arc::new(|kind, _| {
            if kind == OpKind::Unlink {
                panic!("the disk went away");
            }
            Ok(())
        })));
        let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| store.run_one_job()));
        assert!(ran.is_err());
        store.set_hold(None);
        assert_eq!(store.backlog().deletions, 1, "the deletion is not queued");
        let plan = store.begin_write("k", &[], Bucket::Unknown, true);
        assert!(matches!(plan, WritePlan::Claimed(_)), "{plan:?}");
        drop(plan);
        store.drain_now();
        assert!(!store.file_for(&key_stem("k")).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_queued_deletion_never_unlinks_a_fresh_write() {
        // No runtime here, so nothing starts the deletion the
        // purge queues before the fresh write lands.
        let dir = temp_dir("fresh-over-deletion");
        let store = Arc::new(DiskStore::open(&dir, 1_000_000, test_entry_key()).unwrap());
        store.put("k", &image(b"old"));
        store.purge(&PurgeTarget::Key("k".into()));
        let WritePlan::Claimed(claim) = store.begin_write("k", &[], Bucket::Unknown, true) else {
            panic!("the key was not claimed");
        };
        store.land(claim, &image(b"new")).unwrap();
        store.drain_now();
        assert!(store.file_for(&key_stem("k")).exists());
        assert_eq!(store.get("k").unwrap().bytes.as_ref(), b"new");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_purge_during_a_rewrite_deletes_the_rewritten_file() {
        let dir = temp_dir("purge-rewrite");
        let store = Arc::new(DiskStore::open(&dir, 1_000_000, test_entry_key()).unwrap());
        store.put("k", &grouped_image(b"x", &["a"]));
        store.learn_groups("k", &groups(&["g"]), Bucket::Unknown);
        let (hook, held, release) = hold_kind(OpKind::Write);
        store.set_hold(Some(hook));
        let drain = {
            let store = store.clone();
            std::thread::spawn(move || store.run_one_job())
        };
        held.recv().unwrap();
        assert_eq!(store.purge(&PurgeTarget::Group("a".into())).0, 1);
        // The rewrite holds the file: a fresh write of the key
        // waits for nothing and writes nothing.
        assert!(matches!(
            store.begin_write("k", &[], Bucket::Unknown, true),
            WritePlan::Busy
        ));
        drop(release);
        assert!(drain.join().unwrap());
        store.set_hold(None);
        assert!(
            !store.file_for(&key_stem("k")).exists(),
            "the rewrite left its file behind a purged record"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_fresh_write_during_a_deletion_is_busy() {
        let dir = temp_dir("busy-delete");
        let store = Arc::new(DiskStore::open(&dir, 1_000_000, test_entry_key()).unwrap());
        store.put("k", &image(b"x"));
        store.purge(&PurgeTarget::Key("k".into()));
        let (hook, held, release) = hold_kind(OpKind::Unlink);
        store.set_hold(Some(hook));
        let drain = {
            let store = store.clone();
            std::thread::spawn(move || store.run_one_job())
        };
        held.recv().unwrap();
        assert!(matches!(
            store.begin_write("k", &[], Bucket::Unknown, true),
            WritePlan::Busy
        ));
        drop(release);
        assert!(drain.join().unwrap());
        store.set_hold(None);
        assert!(matches!(
            store.begin_write("k", &[], Bucket::Unknown, true),
            WritePlan::Claimed(_)
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn groups_learned_for_many_keys_during_a_stall_all_land() {
        // Issue #572, race 3: group merges queued during a
        // stall overwrote each other. Each key's file now has
        // one writer at a time, and a group learned while it
        // writes queues the key again.
        let dir = temp_dir("stall-groups");
        let store = Arc::new(DiskStore::open(&dir, 1_000_000, test_entry_key()).unwrap());
        let keys: Vec<String> = (0..15).map(|i| format!("k{i}")).collect();
        for key in &keys {
            store.put(key, &grouped_image(key.as_bytes(), &["a"]));
        }
        let (hook, _held, release) = hold_kind(OpKind::Write);
        store.set_hold(Some(hook));
        for key in &keys {
            store.learn_groups(key, &groups(&["c"]), Bucket::Unknown);
        }
        store.kick();
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        for key in &keys {
            store.learn_groups(key, &groups(&["d"]), Bucket::Unknown);
        }
        store.kick();
        store.set_hold(None);
        drop(release);
        let left = store
            .settle(tokio::time::Instant::now() + std::time::Duration::from_secs(10))
            .await;
        assert_eq!(left, Backlog::default());
        drop(store);
        let reopened = DiskStore::open(&dir, 1_000_000, test_entry_key()).unwrap();
        for key in &keys {
            assert_eq!(file_groups(&reopened, key), ["a", "c", "d"], "{key}");
        }
        assert_eq!(reopened.purge(&PurgeTarget::Group("c".into())).0, 15);
        let reopened = DiskStore::open(&dir, 1_000_000, test_entry_key()).unwrap();
        assert_eq!(reopened.purge(&PurgeTarget::Group("d".into())).0, 15);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn settle_returns_at_its_deadline_with_the_backlog_and_at_once_when_idle() {
        let dir = temp_dir("settle");
        let store = Arc::new(DiskStore::open(&dir, 1_000_000, test_entry_key()).unwrap());
        let started = std::time::Instant::now();
        let left = store
            .settle(tokio::time::Instant::now() + std::time::Duration::from_secs(5))
            .await;
        assert_eq!(left, Backlog::default());
        assert!(started.elapsed() < std::time::Duration::from_secs(1));
        store.put("k", &grouped_image(b"x", &["a"]));
        let (hook, _held, release) = hold_kind(OpKind::Write);
        store.set_hold(Some(hook));
        store.learn_groups("k", &groups(&["g"]), Bucket::Unknown);
        let started = std::time::Instant::now();
        let left = store
            .settle(tokio::time::Instant::now() + std::time::Duration::from_millis(300))
            .await;
        assert!(started.elapsed() >= std::time::Duration::from_millis(300));
        assert_eq!(left.behind, 1);
        store.set_hold(None);
        drop(release);
        let left = store
            .settle(tokio::time::Instant::now() + std::time::Duration::from_secs(10))
            .await;
        assert_eq!(left, Backlog::default());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_purge_waits_only_for_its_own_deletions_and_not_for_failed_ones() {
        let dir = temp_dir("own-deletions");
        let store = Arc::new(DiskStore::open(&dir, 1_000_000, test_entry_key()).unwrap());
        store.put("a", &image(b"1"));
        store.put("b", &image(b"2"));
        let failing = store.file_for(&key_stem("a"));
        store.set_hold(Some(Arc::new(move |kind, path| {
            if kind == OpKind::Unlink && path == failing {
                return Err(std::io::Error::other("read-only"));
            }
            Ok(())
        })));
        let wait = |seqs| {
            let store = store.clone();
            async move {
                let started = std::time::Instant::now();
                let waited = store
                    .wait_deletions(
                        seqs,
                        std::time::Duration::from_secs(1),
                        std::time::Duration::from_secs(30),
                    )
                    .await;
                (waited == Waited::Done, started.elapsed())
            }
        };
        let (_, a) = store.purge(&PurgeTarget::Key("a".into()));
        store.kick();
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while store.backlog().failing == 0 {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        let (_, b) = store.purge(&PurgeTarget::Key("b".into()));
        let (done, took) = wait(b).await;
        assert!(
            done && took < std::time::Duration::from_millis(900),
            "{took:?}"
        );
        assert!(!store.file_for(&key_stem("b")).exists());
        // The failed one is retried and counted, not waited for.
        let (done, took) = wait(a.clone()).await;
        assert!(
            done && took < std::time::Duration::from_millis(900),
            "{took:?}"
        );
        assert!(store.deletions_pending(&a));
        let (done, _) = wait(store.purge(&PurgeTarget::Key("none".into())).1).await;
        assert!(done);
        store.set_hold(None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Index `n` keys, `k0` and on, each in `group(i)`, with
    /// no files: for tests of what the queues cost.
    fn index_without_files(store: &DiskStore, n: usize, group: impl Fn(usize) -> String) {
        let mut guard = store.inner.lock().unwrap();
        let inner = &mut *guard;
        for i in 0..n {
            let key = format!("k{i}");
            let groups = vec![group(i)];
            let charge = entry_charge(&key, 10, &groups, inner.block);
            inner.next_id += 1;
            inner.clock += 1;
            inner.order.insert(inner.clock, key.clone());
            inner.total_bytes += charge;
            inner.block_bytes += in_blocks(10, inner.block);
            let record = Record {
                stem: key_stem(&key),
                file_bytes: 10,
                charge,
                groups,
                written: None,
                id: inner.next_id,
                owes_shared: false,
                stamp: inner.clock,
            };
            inner.entries.insert(key, record);
        }
    }

    #[test]
    fn a_purge_of_keys_with_queued_rewrites_takes_time_linear_in_them() {
        // Issue #572 review: a purge dropped each key's queued
        // rewrite with a scan of the whole queue, under the
        // index lock, so 20,000 keys held it for seconds.
        let dir = temp_dir("purge-queued-rewrites");
        let store = DiskStore::open(&dir, usize::MAX / 4, test_entry_key()).unwrap();
        let n = 20_000;
        index_without_files(&store, n, |_| "a".to_string());
        for i in 0..n {
            store.learn_groups(&format!("k{i}"), &groups(&["g"]), Bucket::Unknown);
        }
        assert_eq!(store.queued(), (n, 0));
        let started = std::time::Instant::now();
        let (removed, _) = store.purge(&PurgeTarget::Group("g".into()));
        let took = started.elapsed();
        assert_eq!(removed, n);
        assert_eq!(store.queued(), (0, n));
        assert!(took < std::time::Duration::from_millis(1500), "{took:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A store whose `n` purged keys each failed their deletion
    /// once, as on a disk remounted read-only, and wait out a
    /// backoff, with one drain task left waiting for them.
    async fn failing_backlog(
        tag: &str,
        n: usize,
    ) -> (crate::test_support::ScratchDir, Arc<DiskStore>) {
        let dir = temp_dir(tag);
        let store = Arc::new(DiskStore::open(&dir, usize::MAX / 4, test_entry_key()).unwrap());
        index_without_files(&store, n, |_| "g".to_string());
        store.purge(&PurgeTarget::Group("g".into()));
        store.set_hold(Some(Arc::new(|kind, _| match kind {
            OpKind::Unlink => Err(std::io::Error::from_raw_os_error(30)),
            _ => Ok(()),
        })));
        store.kick();
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while store.backlog().failing < n || store.inner.lock().unwrap().workers > 1 {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        (dir, store)
    }

    #[tokio::test]
    async fn while_every_job_waits_out_a_backoff_kicks_start_no_drain_task() {
        // Issue #572 review: jobs in a backoff stayed in the
        // queue, and each kick started a drain task that
        // scanned them all, so every disk operation paid for
        // the whole failing backlog.
        let (dir, store) = failing_backlog("backoff-kicks", 50).await;
        assert_eq!(store.inner.lock().unwrap().deletions.order.len(), 0);
        for _ in 0..100 {
            store.kick();
            assert_eq!(store.inner.lock().unwrap().workers, 1);
        }
        store.set_hold(None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn failed_background_jobs_are_logged_at_most_once_per_interval() {
        let (dir, store) = failing_backlog("job-lines", 50).await;
        assert_eq!(store.errors(), 50, "every failure counts");
        assert_eq!(
            store.job_log.since.load(Ordering::Relaxed),
            49,
            "every failure logged"
        );
        store.set_hold(None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_purge_wait_runs_out_when_its_own_deletions_stop_while_other_jobs_finish() {
        // Issue #572 review: the purge's idle bound restarted
        // whenever any background job ended, so a purge whose
        // own deletion hung waited its whole cap.
        let dir = temp_dir("own-idle");
        let store = Arc::new(DiskStore::open(&dir, 1_000_000, test_entry_key()).unwrap());
        store.put("stuck", &image(b"s"));
        for i in 0..20 {
            store.put(&format!("other{i}"), &image(b"o"));
        }
        let stuck = store.file_for(&key_stem("stuck"));
        let (release, released) = std::sync::mpsc::channel::<()>();
        let released = Mutex::new(released);
        store.set_hold(Some(Arc::new(move |kind, path| {
            if kind == OpKind::Unlink && path == stuck {
                let _ = released
                    .lock()
                    .unwrap()
                    .recv_timeout(std::time::Duration::from_secs(20));
            }
            Ok(())
        })));
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let teacher = {
            let (store, stop) = (store.clone(), stop.clone());
            tokio::spawn(async move {
                let mut i = 0;
                while !stop.load(Ordering::Relaxed) {
                    let key = format!("other{}", i % 20);
                    store.learn_groups(&key, &[format!("t{i}")], Bucket::Unknown);
                    store.kick();
                    i += 1;
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                }
            })
        };
        let (_, seqs) = store.purge(&PurgeTarget::Key("stuck".into()));
        let started = std::time::Instant::now();
        let waited = store
            .wait_deletions(
                seqs,
                std::time::Duration::from_millis(500),
                std::time::Duration::from_secs(10),
            )
            .await;
        let took = started.elapsed();
        stop.store(true, Ordering::Relaxed);
        teacher.await.unwrap();
        drop(release);
        store.set_hold(None);
        // Other jobs finish, but this one has hung.
        assert_eq!(waited, Waited::Stalled);
        assert!(took < std::time::Duration::from_secs(3), "{took:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// How long the queued deletions of `purges` purges of
    /// `files` keys each take to drain once a stuck disk
    /// answers, with `waits` waits on each purge's deletions.
    async fn drain_after_a_stall(purges: usize, files: usize, waits: usize) -> std::time::Duration {
        let dir = temp_dir(&format!("drain-waiters-{purges}-{files}-{waits}"));
        let store = Arc::new(DiskStore::open(&dir, usize::MAX / 4, test_entry_key()).unwrap());
        index_without_files(&store, purges * files, |i| format!("g{}", i / files));
        let gate = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
        let hook = gate.clone();
        store.set_hold(Some(Arc::new(move |kind, _| {
            if kind == OpKind::Unlink {
                let (released, wake) = &*hook;
                let released = released.lock().unwrap();
                let _ = wake
                    .wait_timeout_while(released, std::time::Duration::from_secs(30), |r| !*r)
                    .unwrap();
            }
            Ok(())
        })));
        let mut tasks = Vec::new();
        for g in 0..purges {
            let (_, seqs) = store.purge(&PurgeTarget::Group(format!("g{g}")));
            for _ in 0..waits {
                let (store, seqs) = (store.clone(), seqs.clone());
                tasks.push(tokio::spawn(async move {
                    store
                        .wait_deletions(
                            seqs,
                            std::time::Duration::from_secs(60),
                            std::time::Duration::from_secs(120),
                        )
                        .await
                }));
            }
        }
        store.kick();
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        let started = std::time::Instant::now();
        *gate.0.lock().unwrap() = true;
        gate.1.notify_all();
        tokio::time::timeout(std::time::Duration::from_secs(60), async {
            while store.queued().1 > 0 {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        for task in tasks {
            assert_eq!(task.await.unwrap(), Waited::Done);
        }
        let took = started.elapsed();
        store.set_hold(None);
        let _ = std::fs::remove_dir_all(&dir);
        took
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn purges_waiting_on_their_deletions_do_not_slow_the_drain() {
        // Issue #572 review: each wait scanned every queued
        // deletion whenever any job ended, so 1,000 waiting
        // purges made the drain after a stall 60 times slower.
        let alone = drain_after_a_stall(1_000, 4, 0).await;
        let waited = drain_after_a_stall(1_000, 4, 1).await;
        assert!(
            waited < alone * 5 + std::time::Duration::from_secs(1),
            "{alone:?} with no waits, {waited:?} with 1,000"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_purge_waiting_on_its_own_many_deletions_does_not_slow_them() {
        // Issue #572 second review: each of a purge's deletions
        // woke its waits, and each wake counted what was left of
        // the purge's whole range under the index lock, so one
        // purge of n files cost n²/2 steps there. 10,000 took
        // 20 s to drain under the request's wait and the bucket
        // tombstone's, against 0.3 s with no wait.
        let alone = drain_after_a_stall(1, 10_000, 0).await;
        let waited = drain_after_a_stall(1, 10_000, 2).await;
        assert!(
            waited < alone * 3 + std::time::Duration::from_secs(1),
            "{alone:?} with no waits, {waited:?} with two"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_job_queued_while_another_runs_starts_at_once() {
        // A job that can run gets a drain task of its own while
        // another job holds one, up to the limit.
        let dir = temp_dir("parallel-jobs");
        let store = Arc::new(DiskStore::open(&dir, 1_000_000, test_entry_key()).unwrap());
        store.put("a", &image(b"1"));
        store.put("b", &image(b"2"));
        let (hook, held, release) = hold_kind(OpKind::Write);
        store.set_hold(Some(hook));
        store.learn_groups("a", &groups(&["g"]), Bucket::Unknown);
        store.kick();
        tokio::task::spawn_blocking(move || {
            held.recv_timeout(std::time::Duration::from_secs(5))
                .unwrap();
        })
        .await
        .unwrap();
        let (_, seqs) = store.purge(&PurgeTarget::Key("b".into()));
        let waited = store
            .wait_deletions(
                seqs,
                std::time::Duration::from_secs(2),
                std::time::Duration::from_secs(5),
            )
            .await;
        store.set_hold(None);
        drop(release);
        assert_eq!(
            waited,
            Waited::Done,
            "the deletion waited for the held rewrite"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_failed_job_runs_again_when_its_backoff_ends_while_another_job_is_stuck() {
        // Issue #572 second review: a drain task that found only
        // a job waiting out its backoff stopped whenever another
        // task ran, even one stuck in the kernel, and kicks start
        // no task for such a job, so its retry waited for the
        // stuck job to return.
        let dir = temp_dir("retry-beside-stuck");
        let store = Arc::new(DiskStore::open(&dir, 1_000_000, test_entry_key()).unwrap());
        store.put("stuck", &image(b"s"));
        store.put("flaky", &image(b"f"));
        let stuck = store.file_for(&key_stem("stuck"));
        let flaky = store.file_for(&key_stem("flaky"));
        let (release, released) = std::sync::mpsc::channel::<()>();
        let released = Mutex::new(released);
        let failed = std::sync::atomic::AtomicBool::new(false);
        let flaky_path = flaky.clone();
        store.set_hold(Some(Arc::new(move |kind, path| {
            if kind == OpKind::Unlink && path == stuck {
                let _ = released
                    .lock()
                    .unwrap()
                    .recv_timeout(std::time::Duration::from_secs(20));
            }
            if kind == OpKind::Unlink && path == flaky_path && !failed.swap(true, Ordering::SeqCst)
            {
                return Err(std::io::Error::from_raw_os_error(5));
            }
            Ok(())
        })));
        store.purge(&PurgeTarget::Key("stuck".into()));
        store.kick();
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while store.inner.lock().unwrap().deletions.running == 0 {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        store.purge(&PurgeTarget::Key("flaky".into()));
        store.kick();
        // Its first run fails, and the retry is due a second later.
        let retried = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while flaky.exists() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await;
        drop(release);
        store.set_hold(None);
        assert!(
            retried.is_ok(),
            "the failed deletion waited for the stuck one: {:?}",
            store.backlog()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn work_queued_without_a_kick_starts_after_the_next_disk_operation() {
        // Each operation on the blocking pool kicks the drain
        // before it ends, so a caller that stops waiting for it
        // cannot leave work it queued unstarted.
        let dir = temp_dir("kick-after-op");
        let store = Arc::new(DiskStore::open(&dir, 1_000_000, test_entry_key()).unwrap());
        store.put("k", &grouped_image(b"x", &["a"]));
        store.learn_groups("k", &groups(&["g"]), Bucket::Unknown);
        assert_eq!(store.queued(), (1, 0));
        store.blocking(|store| store.contains("other")).await;
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while store.queued() != (0, 0) {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(file_groups(&store, "k"), ["a", "g"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_failed_job_runs_again_when_the_task_waiting_for_it_takes_a_job_that_gets_stuck() {
        // Issue #572 third review: the one drain task waiting
        // out a failed job's backoff was woken for a new job,
        // took it, and that job got stuck in the kernel. No
        // task was left to wait, and kicks start none for a job
        // in its backoff while a task runs, so the retry waited
        // for the stuck job to return.
        let dir = temp_dir("retry-waiter-stuck");
        let store = Arc::new(DiskStore::open(&dir, 1_000_000, test_entry_key()).unwrap());
        store.put("flaky", &image(b"f"));
        store.put("stuck", &image(b"s"));
        let flaky = store.file_for(&key_stem("flaky"));
        let stuck = store.file_for(&key_stem("stuck"));
        let (release, released) = std::sync::mpsc::channel::<()>();
        let released = Mutex::new(released);
        let failed = std::sync::atomic::AtomicBool::new(false);
        let flaky_path = flaky.clone();
        store.set_hold(Some(Arc::new(move |kind, path| {
            if kind == OpKind::Unlink && path == stuck {
                let _ = released
                    .lock()
                    .unwrap()
                    .recv_timeout(std::time::Duration::from_secs(20));
            }
            if kind == OpKind::Unlink && path == flaky_path && !failed.swap(true, Ordering::SeqCst)
            {
                return Err(std::io::Error::from_raw_os_error(5));
            }
            Ok(())
        })));
        store.purge(&PurgeTarget::Key("flaky".into()));
        store.kick();
        // Its first run fails, and the retry is due a second
        // later.
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while store.inner.lock().unwrap().deletions.failing == 0 {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        store.purge(&PurgeTarget::Key("stuck".into()));
        store.kick();
        let retried = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while flaky.exists() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await;
        drop(release);
        store.set_hold(None);
        assert!(
            retried.is_ok(),
            "the failed deletion waited for the stuck one: {:?}",
            store.backlog()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_failed_job_runs_again_while_a_rewrite_deletes_the_file_of_a_purged_record() {
        // Issue #572 third review: a rewrite whose record a
        // purge removed while it wrote the file ended its job
        // before deleting that file, so a task stuck in that
        // delete counted as free, and the task waiting out a
        // failed job's backoff stopped for it.
        let dir = temp_dir("retry-rewrite-unlink");
        let store = Arc::new(DiskStore::open(&dir, 1_000_000, test_entry_key()).unwrap());
        store.put("flaky", &image(b"f"));
        store.put("k", &grouped_image(b"k", &["a"]));
        let flaky = store.file_for(&key_stem("flaky"));
        let k_path = store.file_for(&key_stem("k"));
        let k_stem = key_stem("k");
        let (write_go, write_wait) = std::sync::mpsc::channel::<()>();
        let (unlink_go, unlink_wait) = std::sync::mpsc::channel::<()>();
        let (seen_tx, seen_rx) = std::sync::mpsc::channel::<OpKind>();
        let write_wait = Mutex::new(write_wait);
        let unlink_wait = Mutex::new(unlink_wait);
        let seen_tx = Mutex::new(seen_tx);
        let failed = std::sync::atomic::AtomicBool::new(false);
        let flaky_path = flaky.clone();
        store.set_hold(Some(Arc::new(move |kind, path| {
            let name = path.file_name().unwrap().to_string_lossy().to_string();
            if kind == OpKind::Write && name.starts_with(&k_stem) {
                let _ = seen_tx.lock().unwrap().send(kind);
                let _ = write_wait
                    .lock()
                    .unwrap()
                    .recv_timeout(std::time::Duration::from_secs(20));
            }
            if kind == OpKind::Unlink && path == k_path {
                let _ = seen_tx.lock().unwrap().send(kind);
                let _ = unlink_wait
                    .lock()
                    .unwrap()
                    .recv_timeout(std::time::Duration::from_secs(20));
            }
            if kind == OpKind::Unlink && path == flaky_path && !failed.swap(true, Ordering::SeqCst)
            {
                return Err(std::io::Error::from_raw_os_error(5));
            }
            Ok(())
        })));
        // A rewrite of k runs and is held in its write.
        assert!(grew(store.learn_groups(
            "k",
            &groups(&["b"]),
            Bucket::Unknown
        )));
        store.kick();
        let seen = seen_rx.recv_timeout(std::time::Duration::from_secs(5));
        assert_eq!(seen.unwrap(), OpKind::Write);
        // flaky's deletion fails once, and another task waits
        // for its retry.
        store.purge(&PurgeTarget::Key("flaky".into()));
        store.kick();
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while store.inner.lock().unwrap().deletions.failing == 0 {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        // k is purged while its rewrite writes; the rewrite then
        // finds the record gone and deletes the file, and that
        // delete is stuck.
        store.purge(&PurgeTarget::Key("k".into()));
        store.kick();
        drop(write_go);
        let seen = seen_rx.recv_timeout(std::time::Duration::from_secs(5));
        assert_eq!(seen.unwrap(), OpKind::Unlink);
        store.kick();
        let retried = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while flaky.exists() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await;
        drop(unlink_go);
        store.set_hold(None);
        assert!(
            retried.is_ok(),
            "the failed deletion waited for the stuck rewrite: {:?}",
            store.backlog()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    // Issue #708: the boot scan on a thread of its own, and the
    // index ordered by last use.

    /// Holds the boot scan's file operations of the given kinds,
    /// on the scan's own thread only, so the test's lookups and
    /// writes go on meanwhile (issue #708). Each operation held
    /// is reported with its path and waits until the gate opens
    /// or drops, or a backstop passes, so a failed test cannot
    /// leave the scan thread waiting.
    struct ScanGate {
        open: Arc<(Mutex<bool>, Condvar)>,
        held: std::sync::mpsc::Receiver<(OpKind, PathBuf)>,
    }

    impl ScanGate {
        fn hold(store: &DiskStore, kinds: &[OpKind]) -> Self {
            let open = Arc::new((Mutex::new(false), Condvar::new()));
            let (held_tx, held) = std::sync::mpsc::channel();
            let held_tx = Mutex::new(held_tx);
            let kinds = kinds.to_vec();
            let gate = open.clone();
            store.set_hold(Some(Arc::new(move |kind, path| {
                if kinds.contains(&kind) && std::thread::current().name() == Some(SCAN_THREAD) {
                    let _ = held_tx.lock().unwrap().send((kind, path.to_path_buf()));
                    let (flag, wake) = &*gate;
                    let opened = flag.lock().unwrap();
                    let _ = wake
                        .wait_timeout_while(opened, std::time::Duration::from_secs(20), |open| {
                            !*open
                        })
                        .unwrap();
                }
                Ok(())
            })));
            ScanGate { open, held }
        }

        /// The next operation the scan is held at.
        fn next(&self) -> (OpKind, PathBuf) {
            self.held
                .recv_timeout(std::time::Duration::from_secs(10))
                .expect("the boot scan reached no operation the gate holds")
        }

        fn release(&self) {
            let (flag, wake) = &*self.open;
            *flag.lock().unwrap() = true;
            wake.notify_all();
        }
    }

    impl Drop for ScanGate {
        fn drop(&mut self) {
            self.release();
        }
    }

    /// A store over `dir` whose boot scan runs on its own thread
    /// under a gate that holds the given operations.
    fn started_under_gate(
        dir: &Path,
        max_bytes: usize,
        kinds: &[OpKind],
    ) -> (Arc<DiskStore>, ScanGate) {
        let store = Arc::new(DiskStore::unscanned(dir, max_bytes, test_entry_key()));
        let gate = ScanGate::hold(&store, kinds);
        store.begin_scan();
        (store, gate)
    }

    fn scan_ended(store: &DiskStore) -> ScanReport {
        store.wait_scan(
            std::time::Instant::now() + std::time::Duration::from_secs(10),
            ScanPhase::ended,
        )
    }

    /// Store `keys` with `payload` through a store that is then
    /// dropped, as a previous run leaves them, and give their
    /// files modification times in that order, oldest first.
    fn left_by_a_previous_run(dir: &Path, keys: &[String], payload: &[u8]) {
        let store = DiskStore::open(dir, 1_000_000, test_entry_key()).unwrap();
        for (i, key) in keys.iter().enumerate() {
            store.put(key, &image(payload));
            let when = std::time::SystemTime::UNIX_EPOCH
                + std::time::Duration::from_secs(1_000_000 + i as u64);
            std::fs::File::options()
                .write(true)
                .open(store.file_for(&key_stem(key)))
                .unwrap()
                .set_modified(when)
                .unwrap();
        }
    }

    /// The indexed keys from the least recently used, checking
    /// on the way that the order and the records name each other
    /// and that the total is the sum of the charges.
    fn lru_order(store: &DiskStore) -> Vec<String> {
        let inner = store.inner.lock().unwrap();
        assert_eq!(inner.order.len(), inner.entries.len());
        for (stamp, key) in &inner.order {
            assert_eq!(inner.entries[key].stamp, *stamp, "{key}");
        }
        assert_eq!(
            inner.total_bytes,
            inner.entries.values().map(|r| r.charge).sum::<usize>()
        );
        inner.order.values().cloned().collect()
    }

    #[test]
    fn a_held_boot_scan_lets_the_store_miss_and_write_and_then_indexes_below_those_writes() {
        // Issue #708: the scan read and verified every entry
        // before the server listened, so a slow or hung disk
        // kept it from listening. It runs on a thread of its own
        // now. While it is held, the boot's wait ends at its
        // deadline, an entry the scan has not indexed is a miss,
        // and a write lands and serves. Once the scan ends, what
        // it found is indexed, oldest first, as older than that
        // write.
        let dir = temp_dir("scan-held");
        let old: Vec<String> = (0..3).map(|i| format!("old/{i}")).collect();
        left_by_a_previous_run(&dir, &old, b"old");
        let (store, gate) = started_under_gate(&dir, 1_000_000, &[OpKind::Read]);
        gate.next();
        let started = std::time::Instant::now();
        let report = store.wait_scan(
            started + std::time::Duration::from_millis(200),
            ScanPhase::ended,
        );
        assert_eq!(report.phase, ScanPhase::Scanning);
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
        for key in &old {
            assert!(store.get(key).is_none(), "{key} is a miss until indexed");
        }
        store.put("new", &image(b"fresh"));
        assert_eq!(store.get("new").unwrap().bytes.as_ref(), b"fresh");
        gate.release();
        let report = scan_ended(&store);
        assert_eq!(report.phase, ScanPhase::Done);
        assert_eq!(report.entries, 3);
        assert!(report.files >= 3, "{report:?}");
        let mut expected = old.clone();
        expected.push("new".to_string());
        assert_eq!(lru_order(&store), expected);
        for key in &old {
            assert_eq!(store.get(key).unwrap().bytes.as_ref(), b"old");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_purge_sent_while_the_boot_scan_runs_deletes_the_files_it_covers_instead_of_indexing_them()
    {
        // Issue #708: an entry purged before the scan reaches it
        // must not come back. The purge finds nothing indexed;
        // the scan, which read the files first, deletes the ones
        // it covers instead of indexing them, and the purge's
        // tombstones wait for those deletions, so a restart
        // before they are done finds the purge still in force.
        let dir = temp_dir("scan-purge");
        {
            let store = DiskStore::open(&dir, 1_000_000, test_entry_key()).unwrap();
            store.put("a", &grouped_image(b"a", &["g"]));
            store.put("b", &image(b"b"));
            store.put("c", &grouped_image(b"c", &["g"]));
        }
        let (store, gate) = started_under_gate(&dir, 1_000_000, &[OpKind::Read]);
        gate.next();
        let (removed, wait) = store.purge_waiting(&PurgeTarget::Group("g".into()));
        assert_eq!(removed, 0, "nothing is indexed yet");
        assert!(wait.pending(), "the scan has yet to apply the purge");
        let (_, again) = store.purge_waiting(&PurgeTarget::Group("g".into()));
        gate.release();
        assert_eq!(scan_ended(&store).phase, ScanPhase::Done);
        assert_eq!(store.keys(), vec!["b".to_string()]);
        assert!(store.get("a").is_none() && store.get("c").is_none());
        assert!(wait.pending(), "the purge waits for the scan's deletions");
        assert!(again.pending(), "so does the same purge sent again");
        store.drain_now();
        assert!(!wait.pending() && !again.pending());
        for key in ["a", "c"] {
            assert!(!store.file_for(&key_stem(key)).exists(), "{key}");
        }
        drop(store);
        let reopened = DiskStore::open(&dir, 1_000_000, test_entry_key()).unwrap();
        assert_eq!(reopened.keys(), vec!["b".to_string()]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn writes_while_the_boot_scan_runs_keep_their_copies_and_the_budget_holds_once_it_ends() {
        // Issue #708: a write that lands while the scan runs
        // replaces the file the scan read for its key, and evicts
        // as a write always does. The scan does not index what
        // it read for that key, indexes the rest below the
        // writes, and deletes the oldest until the budget holds
        // beside them.
        let dir = temp_dir("scan-writes");
        let payload = [7u8; 200];
        let old: Vec<String> = (0..5).map(|i| format!("old/{i}")).collect();
        left_by_a_previous_run(&dir, &old, &payload);
        let file = serialize_entry(&old[0], &image(&payload), &test_entry_key()).len();
        let one = charge_in(&dir, &old[0], file);
        let budget = 4 * one + one / 2;
        let (store, gate) = started_under_gate(&dir, budget, &[OpKind::Read]);
        let (_, held) = gate.next();
        let rewritten = old
            .iter()
            .find(|key| store.file_for(&key_stem(key)) == held)
            .unwrap()
            .clone();
        // The scan has read this key's file and waits; a fresh
        // copy replaces it, and a new key lands beside it.
        store.put(&rewritten, &image(b"fresh copy"));
        store.put("new", &image(&payload));
        gate.release();
        assert_eq!(scan_ended(&store).phase, ScanPhase::Done);
        let order = lru_order(&store);
        let (entries, total) = store.stats();
        assert!(total <= budget, "{entries} entries, {total} over {budget}");
        // The newest of the other files fill what the writes
        // leave, and the older ones are deleted.
        let others: Vec<&String> = old.iter().filter(|key| **key != rewritten).collect();
        let mut expected: Vec<String> = others[2..].iter().map(|key| key.to_string()).collect();
        expected.push(rewritten.clone());
        expected.push("new".to_string());
        assert_eq!(order, expected);
        for key in &others[..2] {
            assert!(!store.file_for(&key_stem(key)).exists(), "{key}");
        }
        assert_eq!(store.get(&rewritten).unwrap().bytes.as_ref(), b"fresh copy");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_entry_evicted_while_the_boot_scan_runs_does_not_come_back_from_the_file_it_read() {
        // Issue #708: writes that land while the scan runs evict
        // as always. A key the scan read a file for, written
        // afresh and then evicted, has no file left, and the scan
        // must not index the copy it read: it would charge the
        // budget for a file that is gone. The files left are
        // small and the writes large, so every file the scan
        // read would fit beside the writes. A file is charged in
        // whole blocks (issue #777), so the large ones span
        // several.
        let dir = temp_dir("scan-evict");
        let small = [7u8; 10];
        let large = vec![7u8; 8 * volume_block(&dir)];
        let old: Vec<String> = (0..3).map(|i| format!("old/{i}")).collect();
        left_by_a_previous_run(&dir, &old, &small);
        let charge = |payload: &[u8]| {
            let file = serialize_entry(&old[0], &image(payload), &test_entry_key()).len();
            charge_in(&dir, &old[0], file)
        };
        let budget = 2 * charge(&large) + 3 * charge(&small) + charge(&small) / 2;
        assert!(3 * charge(&large) > budget);
        let (store, gate) = started_under_gate(&dir, budget, &[OpKind::Read]);
        let (_, held) = gate.next();
        let evicted = old
            .iter()
            .find(|key| store.file_for(&key_stem(key)) == held)
            .unwrap()
            .clone();
        store.put(&evicted, &image(&large));
        store.put("new/1", &image(&large));
        store.put("new/2", &image(&large));
        assert!(
            !store.contains(&evicted),
            "the third write evicted the first"
        );
        assert!(!held.exists());
        gate.release();
        assert_eq!(scan_ended(&store).phase, ScanPhase::Done);
        let mut expected: Vec<String> =
            old.iter().filter(|key| **key != evicted).cloned().collect();
        expected.push("new/1".to_string());
        expected.push("new/2".to_string());
        assert_eq!(lru_order(&store), expected);
        assert!(store.get(&evicted).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_file_the_boot_scan_cannot_trust_is_deleted_only_while_no_write_can_land_over_it() {
        // Issue #708: the scan deletes a file that does not
        // verify by name, not knowing its key, while writes run.
        // A write of that key that lands first renamed a good
        // copy over it, so the scan leaves the file of a key a
        // write was begun for, and while it deletes one, a write
        // of its key writes nothing.
        let bad = |dir: &Path, key: &str| {
            std::fs::create_dir_all(dir).unwrap();
            std::fs::write(
                dir.join(format!("{}.bin", key_stem(key))),
                b"CRABDISK6\nnot an entry",
            )
            .unwrap();
        };
        // The scan has read the bad file when the write lands.
        let dir = temp_dir("scan-bad-landed");
        bad(&dir, "k");
        let (store, gate) = started_under_gate(&dir, 1_000_000, &[OpKind::Read]);
        gate.next();
        store.put("k", &image(b"fresh"));
        gate.release();
        assert_eq!(scan_ended(&store).phase, ScanPhase::Done);
        assert_eq!(store.get("k").unwrap().bytes.as_ref(), b"fresh");
        let _ = std::fs::remove_dir_all(&dir);
        // The scan deletes the bad file when the write begins.
        let dir = temp_dir("scan-bad-deleting");
        bad(&dir, "k");
        let (store, gate) = started_under_gate(&dir, 1_000_000, &[OpKind::Unlink]);
        gate.next();
        assert!(matches!(
            store.begin_write("k", &[], Bucket::Unknown, true),
            WritePlan::Busy
        ));
        store.put("k", &image(b"fresh"));
        assert!(!store.contains("k"), "nothing was written");
        gate.release();
        assert_eq!(scan_ended(&store).phase, ScanPhase::Done);
        assert!(!store.file_for(&key_stem("k")).exists());
        store.put("k", &image(b"fresh"));
        assert_eq!(store.get("k").unwrap().bytes.as_ref(), b"fresh");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_shutdown_stops_the_boot_scan_and_leaves_the_purges_it_held_pending() {
        // Issue #708: a shutdown during the scan stops it at its
        // next file. It indexes and deletes nothing more, the
        // files stay for the next boot's scan, and the purges
        // sent while it ran stay pending, so their bucket
        // tombstones are never marked ended.
        let dir = temp_dir("scan-stop");
        {
            let store = DiskStore::open(&dir, 1_000_000, test_entry_key()).unwrap();
            store.put("a", &grouped_image(b"a", &["g"]));
            store.put("b", &image(b"b"));
        }
        let (store, gate) = started_under_gate(&dir, 1_000_000, &[OpKind::Read]);
        gate.next();
        let (_, wait) = store.purge_waiting(&PurgeTarget::Group("g".into()));
        let (_, again) = store.purge_waiting(&PurgeTarget::Group("g".into()));
        assert_eq!(store.stop_scan(), Some(2));
        gate.release();
        assert_eq!(scan_ended(&store).phase, ScanPhase::Stopped);
        assert!(store.keys().is_empty());
        assert!(wait.pending() && again.pending());
        assert_eq!(store.stop_scan(), None);
        for key in ["a", "b"] {
            assert!(store.file_for(&key_stem(key)).exists(), "{key}");
        }
        store.put("c", &image(b"c"));
        assert_eq!(store.get("c").unwrap().bytes.as_ref(), b"c");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_directory_that_does_not_answer_holds_every_write_until_it_does() {
        // Issue #708: the boot waits for the directory check up
        // to its deadline only. Until the directory answers,
        // nothing is written to it.
        let dir = temp_dir("scan-check");
        let (store, gate) = started_under_gate(&dir, 1_000_000, &[OpKind::Write]);
        let (kind, path) = gate.next();
        assert_eq!(kind, OpKind::Write);
        assert!(path.ends_with(PROBE_NAME), "{}", path.display());
        let report = store.wait_scan(
            std::time::Instant::now() + std::time::Duration::from_millis(200),
            |phase| *phase != ScanPhase::Checking,
        );
        assert_eq!(report.phase, ScanPhase::Checking);
        assert!(matches!(
            store.begin_write("k", &[], Bucket::Unknown, true),
            WritePlan::Busy
        ));
        store.put("k", &image(b"k"));
        assert!(!store.contains("k"));
        gate.release();
        assert_eq!(scan_ended(&store).phase, ScanPhase::Done);
        store.put("k", &image(b"k"));
        assert_eq!(store.get("k").unwrap().bytes.as_ref(), b"k");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_directory_check_that_fails_in_the_background_leaves_the_tier_off_and_counted() {
        // Issue #708: a check that fails once the boot went on
        // without it writes nothing, ever, and counts as an
        // error, so /metrics shows the tier failing.
        let dir = temp_dir("scan-check-fails");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("file"), b"").unwrap();
        let store = Arc::new(DiskStore::unscanned(
            &dir.join("file").join("cache"),
            1_000_000,
            test_entry_key(),
        ));
        store.begin_scan();
        let report = scan_ended(&store);
        assert!(
            matches!(&report.phase, ScanPhase::Failed(e) if e.contains("cannot create the result storage directory")),
            "{report:?}"
        );
        assert!(matches!(
            store.begin_write("k", &[], Bucket::Unknown, true),
            WritePlan::Off
        ));
        assert_eq!(store.errors(), 1);
    }

    #[test]
    fn the_boot_scan_deletes_an_entry_stored_under_another_keys_name() {
        // Issue #708: `put` writes each entry under its own key's
        // stem. A verified entry under another name was copied
        // there by someone else; the scan deletes it like a file
        // that cannot be an entry, so every record's file is the
        // one a write of its key replaces.
        let dir = temp_dir("scan-misnamed");
        let copy = {
            let store = DiskStore::open(&dir, 1_000_000, test_entry_key()).unwrap();
            store.put("k", &image(b"payload"));
            let copy = store.file_for(&key_stem("other"));
            std::fs::copy(store.file_for(&key_stem("k")), &copy).unwrap();
            copy
        };
        let store = DiskStore::open(&dir, 1_000_000, test_entry_key()).unwrap();
        assert_eq!(store.keys(), vec!["k".to_string()]);
        assert!(!copy.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_write_refused_before_the_directory_answers_keeps_the_scan_from_indexing_the_old_file() {
        // Issue #708: until the directory answers, a write is
        // refused, but the copy it was for still serves from
        // memory, under groups the file a previous run left for
        // its key may lack. Indexed, that file would be a copy a
        // purge of those groups does not reach, so the scan
        // treats the key as written: it deletes the file, and
        // indexes the others.
        let dir = temp_dir("scan-check-refused");
        left_by_a_previous_run(&dir, &["k".to_string(), "other".to_string()], b"old");
        let (store, gate) = started_under_gate(&dir, 1_000_000, &[OpKind::Write]);
        let (_, path) = gate.next();
        assert!(path.ends_with(PROBE_NAME), "{}", path.display());
        let groups = ["g".to_string()];
        assert!(matches!(
            store.begin_write("k", &groups, Bucket::Unknown, true),
            WritePlan::Busy
        ));
        assert!(matches!(
            store.learn_groups("k", &groups, Bucket::Unknown),
            Learned::Absent
        ));
        gate.release();
        assert_eq!(scan_ended(&store).phase, ScanPhase::Done);
        assert_eq!(store.keys(), vec!["other".to_string()]);
        assert!(!store.file_for(&key_stem("k")).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// What the boot scan holds, in bytes, for the keys written
    /// while it runs.
    fn written_bytes(store: &DiskStore) -> usize {
        let inner = store.inner.lock().unwrap();
        let written = &inner.scan.as_ref().unwrap().written;
        written.bits.capacity() * size_of::<u64>()
    }

    #[test]
    fn a_scan_that_outlasts_many_writes_holds_a_fixed_amount_of_memory_for_them() {
        // Issue #708: the scan remembers every key written while
        // it runs, refused writes included. On a disk that hangs
        // it runs as long as the hang, and every key rendered
        // meanwhile is written, so what it holds for them must
        // not grow with their number. It still finds each one.
        let dir = temp_dir("scan-many-writes");
        left_by_a_previous_run(&dir, &["kept".to_string(), "w/77777".to_string()], b"old");
        let (store, gate) = started_under_gate(&dir, 1_000_000, &[OpKind::Write]);
        gate.next();
        let write = |key: &str| {
            assert!(matches!(
                store.begin_write(key, &[], Bucket::Unknown, true),
                WritePlan::Busy
            ));
        };
        write("w/0");
        let first = written_bytes(&store);
        assert!(first <= 2 << 20, "{first} bytes for one key");
        for n in 1..100_000 {
            write(&format!("w/{n}"));
        }
        assert_eq!(written_bytes(&store), first);
        gate.release();
        assert_eq!(scan_ended(&store).phase, ScanPhase::Done);
        assert_eq!(store.keys(), vec!["kept".to_string()]);
        assert!(!store.file_for(&key_stem("w/77777")).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_stem_filter_never_misses_a_stem_and_seldom_claims_another() {
        // Issue #708: the filter that keeps the stems written
        // while the scan runs answers yes for every stem it
        // holds, so the scan never indexes a written key's old
        // file. It may answer yes for a stem it does not hold,
        // which only costs that file; at 100,000 stems that
        // happens about once in three million.
        let mut filter = StemFilter::default();
        assert!(!filter.contains(&key_stem("k")));
        assert!(filter.bits.is_empty(), "nothing is held before a stem");
        let held: Vec<String> = (0..100_000)
            .map(|n| key_stem(&format!("held/{n}")))
            .collect();
        for stem in &held {
            filter.insert(stem);
        }
        assert_eq!(filter.bits.len() * 64, StemFilter::BITS);
        assert!(held.iter().all(|stem| filter.contains(stem)));
        let claimed = (0..100_000)
            .filter(|n| filter.contains(&key_stem(&format!("other/{n}"))))
            .count();
        assert!(claimed <= 2, "{claimed} of 100000 others claimed");
        // A stem in capitals, as a file name can spell one, is
        // the same stem.
        assert!(filter.contains(&held[0].to_uppercase()));
    }

    #[test]
    fn the_scan_finds_the_purges_that_cover_a_file_as_each_purge_judges_it() {
        // Issue #708: the scan files the purges sent while it ran
        // by name and looks up the names that could cover a file,
        // instead of trying every target on every file under the
        // index lock. It must find exactly the targets whose own
        // rule covers the file, for keys with and without `#`
        // variants, digest-form bases, and sources with and
        // without a path.
        let keys = [
            "300x200/https://example.com/a.png",
            "300x200/https://example.com/a.png#avif",
            "300x200/https://example.com/a.png#avif#dpr2",
            "fit-in/0x0/filters:blur(2)/s3://bucket/dir/a.png#webp#w300",
            "sha256 0123abcd/https://example.com/a.png#jxl",
            "100x100/a.png",
            "a.png",
            "x/",
            "/#",
            "",
        ];
        let mut names: Vec<String> = ["g", "h", "/", "#", "a.png#avif", "elsewhere"]
            .map(String::from)
            .to_vec();
        for key in keys {
            for (at, _) in key.char_indices().chain([(key.len(), ' ')]) {
                names.push(key[..at].to_string());
                names.push(key[at..].to_string());
            }
        }
        names.sort();
        names.dedup();
        let mut purges = ScanPurges::default();
        let mut targets = Vec::new();
        for name in &names {
            for target in [
                PurgeTarget::Key(name.clone()),
                PurgeTarget::Group(name.clone()),
                PurgeTarget::Source(name.clone()),
            ] {
                let hold = purges.add(&target);
                let at = purges
                    .holds
                    .iter()
                    .position(|held| Arc::ptr_eq(held, &hold))
                    .unwrap();
                // A repeat shares the hold.
                assert!(Arc::ptr_eq(&purges.add(&target), &hold));
                targets.push((target, at));
            }
        }
        assert_eq!(purges.holds.len(), targets.len());
        assert_eq!(purges.sent, 2 * targets.len());
        let mut checked = 0;
        for key in keys {
            for groups in [
                Vec::new(),
                vec!["g".to_string()],
                vec!["g".to_string(), "h".to_string(), key.to_string()],
            ] {
                let mut found = purges.covering(key, &groups);
                found.sort_unstable();
                found.dedup();
                let mut expected: Vec<usize> = targets
                    .iter()
                    .filter(|(target, _)| target.covers(key, &groups))
                    .map(|(_, at)| *at)
                    .collect();
                expected.sort_unstable();
                assert_eq!(found, expected, "{key:?} in {groups:?}");
                checked += expected.len();
            }
        }
        assert!(checked > 100, "{checked}");
    }

    #[test]
    fn the_boot_scan_counts_the_files_it_deletes_and_those_it_cannot() {
        // Issue #708: the scan deleted files that do not verify,
        // copies under another key's name and the oldest entries
        // past the budget without a word, and a delete that
        // failed left the file with nothing said either. Each
        // file it deletes now counts in its report; each it
        // cannot delete stays, and counts there and in the tier's
        // errors; both are logged at a limited rate.
        let payload = [7u8; 200];
        let old: Vec<String> = (0..3).map(|i| format!("old/{i}")).collect();
        let file = serialize_entry(&old[0], &image(&payload), &test_entry_key()).len();
        let one = charge_in(&std::env::temp_dir(), &old[0], file);
        // Three entries, a file that is not an entry, and a copy
        // of the newest under another key's name, in a budget
        // that holds two entries.
        let left = |dir: &Path| {
            left_by_a_previous_run(dir, &old, &payload);
            std::fs::write(
                dir.join(format!("{}.bin", key_stem("bad"))),
                b"CRABDISK6\nnot an entry",
            )
            .unwrap();
            std::fs::copy(
                dir.join(format!("{}.bin", key_stem(&old[2]))),
                dir.join(format!("{}.bin", key_stem("copy"))),
            )
            .unwrap();
        };
        let budget = 2 * one + one / 2;
        let dir = temp_dir("scan-deletes");
        left(&dir);
        let store = DiskStore::open(&dir, budget, test_entry_key()).unwrap();
        let report = store.scan_report();
        assert_eq!(report.phase, ScanPhase::Done);
        assert_eq!(
            (
                report.files,
                report.entries,
                report.deleted,
                report.undeleted
            ),
            (5, 2, 3, 0)
        );
        assert_eq!(report.skipped(), 0);
        assert_eq!(store.errors(), 0);
        assert_eq!(lru_order(&store), old[1..].to_vec());
        for key in [old[0].as_str(), "bad", "copy"] {
            assert!(!store.file_for(&key_stem(key)).exists(), "{key}");
        }
        let _ = std::fs::remove_dir_all(&dir);
        // A disk that refuses the deletes: the files stay, out of
        // the index, and each refusal is an error.
        let dir = temp_dir("scan-undeleted");
        left(&dir);
        let store = Arc::new(DiskStore::unscanned(&dir, budget, test_entry_key()));
        store.set_hold(Some(Arc::new(|kind, _| match kind {
            OpKind::Unlink => Err(std::io::Error::from_raw_os_error(30)),
            _ => Ok(()),
        })));
        store.begin_scan();
        let report = scan_ended(&store);
        assert_eq!(report.phase, ScanPhase::Done);
        assert_eq!(
            (
                report.files,
                report.entries,
                report.deleted,
                report.undeleted
            ),
            (5, 2, 0, 3)
        );
        assert_eq!(report.skipped(), 0);
        assert_eq!(store.errors(), 3);
        assert_eq!(lru_order(&store), old[1..].to_vec());
        for key in [old[0].as_str(), "bad", "copy"] {
            assert!(store.file_for(&key_stem(key)).exists(), "{key}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_delete_the_boot_scan_cannot_make_counts_with_the_inline_ones() {
        // Issue #708 counts a delete the boot scan cannot make
        // in its report and the tier's errors, and issue #709 an
        // inline one that fails in
        // `crabcrop_cache_disk_unlinks_failed_total`, which
        // counts the scan's too: either way the file stays on
        // disk, out of the index, until the next boot.
        let dir = temp_dir("scan-unlink-fails");
        let bad = dir.join(format!("{}.bin", key_stem("bad")));
        std::fs::write(&bad, b"CRABDISK6\nnot an entry").unwrap();
        let store = Arc::new(DiskStore::unscanned(&dir, 1_000_000, test_entry_key()));
        store.set_hold(Some(Arc::new(|kind, _| match kind {
            OpKind::Unlink => Err(std::io::Error::from_raw_os_error(30)),
            _ => Ok(()),
        })));
        store.begin_scan();
        let report = scan_ended(&store);
        assert_eq!(report.phase, ScanPhase::Done);
        assert_eq!((report.deleted, report.undeleted), (0, 1));
        assert_eq!(store.unlinks_failed(), 1);
        assert_eq!(store.errors(), 1);
        assert!(bad.exists());
        // A delete the scan makes counts in neither.
        let dir = temp_dir("scan-unlink-works");
        std::fs::write(
            dir.join(format!("{}.bin", key_stem("bad"))),
            b"CRABDISK6\nnot an entry",
        )
        .unwrap();
        let store = DiskStore::open(&dir, 1_000_000, test_entry_key()).unwrap();
        assert_eq!(store.scan_report().deleted, 1);
        assert_eq!(store.unlinks_failed(), 0);
        assert_eq!(store.errors(), 0);
    }

    /// The index's bookkeeping as it was before issue #708: the
    /// stamps in a hash map, and each eviction a scan of them
    /// all for the smallest. Only what decides which entries
    /// stay and what each is charged.
    mod min_scan {
        use super::super::{ALLOCATION_OVERHEAD, entry_charge, with_groups};
        use crate::cache::{PurgeTarget, WriteStamp};
        use std::collections::HashMap;

        /// The record as it was, for its size.
        #[expect(dead_code, reason = "kept for its size; no field is read")]
        pub struct Record {
            stem: String,
            file_bytes: usize,
            charge: usize,
            groups: Vec<String>,
            written: Option<WriteStamp>,
            id: u64,
            owes_shared: bool,
        }

        pub const RECORD_OVERHEAD: usize = 2
            * (size_of::<(String, Record)>() + size_of::<(String, u64)>())
            + 3 * ALLOCATION_OVERHEAD;

        pub struct Entry {
            pub file_bytes: usize,
            pub charge: usize,
            pub groups: Vec<String>,
        }

        #[derive(Default)]
        pub struct Index {
            max_bytes: usize,
            /// The block size the store charges files in
            /// (issue #777).
            block: usize,
            pub entries: HashMap<String, Entry>,
            stamps: HashMap<String, u64>,
            clock: u64,
            pub total_bytes: usize,
        }

        impl Index {
            pub fn new(max_bytes: usize, block: usize) -> Self {
                Index {
                    max_bytes,
                    block,
                    ..Default::default()
                }
            }

            /// The keys, from the least recently used.
            pub fn order(&self) -> Vec<String> {
                let mut stamped: Vec<(u64, &String)> = self
                    .stamps
                    .iter()
                    .map(|(key, stamp)| (*stamp, key))
                    .collect();
                stamped.sort();
                stamped.into_iter().map(|(_, key)| key.clone()).collect()
            }

            fn touch(&mut self, key: &str) {
                self.clock += 1;
                let stamp = self.clock;
                if let Some(s) = self.stamps.get_mut(key) {
                    *s = stamp;
                }
            }

            pub fn get(&mut self, key: &str) -> bool {
                if self.max_bytes == 0 || !self.entries.contains_key(key) {
                    return false;
                }
                self.touch(key);
                true
            }

            /// `None` for a key not held, else whether it grew.
            pub fn learn(&mut self, key: &str, groups: &[String]) -> Option<bool> {
                if self.max_bytes == 0 {
                    return None;
                }
                let entry = self.entries.get_mut(key)?;
                let merged = with_groups(&entry.groups, groups);
                let grew = merged.len() > entry.groups.len();
                if grew {
                    entry.groups = merged;
                    let charge = entry_charge(key, entry.file_bytes, &entry.groups, self.block);
                    self.total_bytes = self.total_bytes - entry.charge + charge;
                    entry.charge = charge;
                    self.clock += 1;
                    let stamp = self.clock;
                    if let Some(s) = self.stamps.get_mut(key) {
                        *s = stamp;
                    }
                }
                Some(grew)
            }

            pub fn remove(&mut self, key: &str) -> Option<Entry> {
                let entry = self.entries.remove(key)?;
                self.total_bytes -= entry.charge;
                self.stamps.remove(key);
                Some(entry)
            }

            /// [`super::super::DiskStore::put`] of a copy in
            /// `groups` whose file, in the groups it lands with,
            /// is `file_bytes` long. Returns how many entries it
            /// evicted.
            pub fn put(
                &mut self,
                key: &str,
                groups: &[String],
                file_bytes: impl Fn(&[String]) -> usize,
            ) -> usize {
                if self.max_bytes == 0 {
                    return 0;
                }
                let held = self
                    .remove(key)
                    .map(|entry| entry.groups)
                    .unwrap_or_default();
                let groups = with_groups(groups, &held);
                let file_bytes = file_bytes(&groups);
                let charge = entry_charge(key, file_bytes, &groups, self.block);
                if charge > self.max_bytes {
                    return 0;
                }
                let mut evicted = 0;
                while self.total_bytes + charge > self.max_bytes {
                    let oldest = self
                        .stamps
                        .iter()
                        .min_by_key(|(_, stamp)| *stamp)
                        .map(|(k, _)| k.clone());
                    let Some(oldest) = oldest else { break };
                    self.remove(&oldest);
                    evicted += 1;
                }
                self.total_bytes += charge;
                self.clock += 1;
                self.stamps.insert(key.to_string(), self.clock);
                self.entries.insert(
                    key.to_string(),
                    Entry {
                        file_bytes,
                        charge,
                        groups,
                    },
                );
                evicted
            }

            pub fn purge(&mut self, target: &PurgeTarget) -> usize {
                let covered: Vec<String> = self
                    .entries
                    .iter()
                    .filter(|(key, entry)| target.covers(key, &entry.groups))
                    .map(|(key, _)| key.clone())
                    .collect();
                for key in &covered {
                    self.remove(key);
                }
                covered.len()
            }
        }
    }

    #[test]
    fn an_index_record_is_charged_what_it_was_before_the_order_was_a_map() {
        // Issue #708: the record gained a stamp, and the charge
        // did not move with it. A budget holds the entries it
        // held, whatever their keys, groups and files.
        assert_eq!(RECORD_OVERHEAD, min_scan::RECORD_OVERHEAD);
    }

    #[test]
    fn the_index_evicts_what_the_min_scan_evicted_in_every_order_of_operations() {
        // Issue #708: eviction takes its victim from the front of
        // an ordered map and no longer reads every stamp to find
        // it. Whatever is done to the store (writes that replace
        // and writes that evict, hits, misses, learned groups that
        // grow an entry, removals and the three purges), it must
        // hold the same entries, in the same order of use, under
        // the same charges, and give every call the same answer,
        // as the bookkeeping that scanned.
        let ops = ["100x100", "200x0", "filters:blur(2)"];
        let sources = ["http://x/a.png", "http://x/b.png", "http://y/a.png"];
        let variants = ["", "#avif", "#webp#w300"];
        let mut keys = Vec::new();
        for op in ops {
            for source in sources {
                for variant in variants {
                    keys.push(format!("{op}/{source}{variant}"));
                }
            }
        }
        let names = ["thumb", "card", "hero"];
        let some_groups = |rng: &mut crate::test_support::Rng| -> Vec<String> {
            let mut some = Vec::new();
            for name in names {
                if rng.below(4) == 0 {
                    some.push(name.to_string());
                }
            }
            some
        };
        let one = charge_in(
            &std::env::temp_dir(),
            &keys[0],
            serialize_entry(&keys[0], &image(&[7; 900]), &test_entry_key()).len(),
        );
        // Files of one to five blocks, as each is charged in whole
        // blocks (issue #777).
        let block = volume_block(&std::env::temp_dir());
        let lengths = [10, 900, block, 2 * block + 500, 4 * block];
        let mut steps = 0;
        let mut evictions = 0;
        // A budget of about six entries, one of sixty, one that
        // holds everything, and none.
        for budget in [6 * one, 60 * one, usize::MAX / 4, 0] {
            for seed in 0..20 {
                let dir = temp_dir(&format!("min-scan-{budget}-{seed}"));
                let mut rng = crate::test_support::Rng::new(seed);
                let store = DiskStore::open(&dir, budget, test_entry_key()).unwrap();
                let block = store.inner.lock().unwrap().block;
                let mut model = min_scan::Index::new(budget, block);
                for step in 0..300 {
                    let key = rng.pick(&keys).clone();
                    let what = match rng.below(100) {
                        0..35 => {
                            let len = lengths[rng.below(5)];
                            let copy = CachedImage {
                                groups: some_groups(&mut rng),
                                ..image(&vec![7; len])
                            };
                            let file_bytes = |groups: &[String]| {
                                let landed = CachedImage {
                                    groups: groups.to_vec(),
                                    ..copy.clone()
                                };
                                serialize_entry(&key, &landed, &test_entry_key()).len()
                            };
                            store.put(&key, &copy);
                            evictions += model.put(&key, &copy.groups, file_bytes);
                            "put"
                        }
                        35..65 => {
                            assert_eq!(store.get(&key).is_some(), model.get(&key));
                            "get"
                        }
                        65..77 => {
                            let more = some_groups(&mut rng);
                            let grew = match store.learn_groups(&key, &more, Bucket::Unknown) {
                                Learned::Indexed { grew, .. } => Some(grew),
                                _ => None,
                            };
                            assert_eq!(grew, model.learn(&key, &more));
                            "learn_groups"
                        }
                        77..85 => {
                            assert_eq!(store.remove(&key), model.remove(&key).is_some());
                            "remove"
                        }
                        85..90 => {
                            let base = key.split('#').next().unwrap().to_string();
                            let target = PurgeTarget::Key(base);
                            assert_eq!(store.purge(&target).0, model.purge(&target));
                            "purge key"
                        }
                        90..95 => {
                            let target = PurgeTarget::Group(rng.pick(&names).to_string());
                            assert_eq!(store.purge(&target).0, model.purge(&target));
                            "purge group"
                        }
                        _ => {
                            let target = PurgeTarget::Source(rng.pick(&sources).to_string());
                            assert_eq!(store.purge(&target).0, model.purge(&target));
                            "purge source"
                        }
                    };
                    let at = format!("budget {budget}, seed {seed}, step {step}: {what} {key}");
                    assert_eq!(lru_order(&store), model.order(), "{at}");
                    let inner = store.inner.lock().unwrap();
                    for (key, record) in &inner.entries {
                        let entry = &model.entries[key];
                        assert_eq!(
                            (record.charge, record.file_bytes, &record.groups),
                            (entry.charge, entry.file_bytes, &entry.groups),
                            "{at}: {key}"
                        );
                    }
                    assert_eq!(inner.total_bytes, model.total_bytes, "{at}");
                    assert!(inner.total_bytes <= budget, "{at}");
                    let block_bytes: usize = inner
                        .entries
                        .values()
                        .map(|record| in_blocks(record.file_bytes, inner.block))
                        .sum();
                    assert_eq!(inner.block_bytes, block_bytes, "{at}");
                    drop(inner);
                    steps += 1;
                }
                drop(store);
                let _ = std::fs::remove_dir_all(&dir);
            }
        }
        assert_eq!(steps, 4 * 20 * 300);
        assert!(evictions > 1_000, "{evictions} evictions");
    }

    /// Replace the file at `path` with `data`, keeping the
    /// modification time that orders it among the entries a
    /// previous run left.
    fn rewrite_in_place(path: &Path, data: &[u8]) {
        let when = std::fs::metadata(path).unwrap().modified().unwrap();
        std::fs::write(path, data).unwrap();
        std::fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(when)
            .unwrap();
    }

    /// Flip the last payload byte of the entry file at `path`:
    /// the header stays right, the MAC no longer verifies.
    fn forge_payload(path: &Path) {
        let mut data = std::fs::read(path).unwrap();
        let last = data.len() - 1;
        data[last] ^= 0xFF;
        rewrite_in_place(path, &data);
    }

    #[test]
    fn an_entry_that_does_not_verify_is_indexed_by_its_header_and_deleted_at_its_first_read() {
        // Issue #803: the boot scan reads each entry's header,
        // not the whole file, so it no longer checks the MAC,
        // which covers the payload. An entry that does not
        // verify, forged (the right header over other bytes) or
        // written under an earlier secret, is indexed and
        // charged like any other until its first read, which
        // checks the MAC as every read does: a miss, whose
        // record goes with its charge and whose file is deleted.
        let dir = temp_dir("unverified");
        let payload = [7u8; 300];
        let keys: Vec<String> = ["forged", "stale", "good"].map(String::from).to_vec();
        left_by_a_previous_run(&dir, &keys, &payload);
        let file = |key: &str| dir.join(format!("{}.bin", key_stem(key)));
        forge_payload(&file("forged"));
        let earlier = crate::url::entry_key(b"an earlier storage secret");
        rewrite_in_place(
            &file("stale"),
            &serialize_entry("stale", &image(&payload), &earlier),
        );
        let charges: Vec<usize> = keys
            .iter()
            .map(|key| {
                charge_in(
                    &dir,
                    key,
                    std::fs::metadata(file(key)).unwrap().len() as usize,
                )
            })
            .collect();
        let store = DiskStore::open(&dir, 1_000_000, test_entry_key()).unwrap();
        let report = store.scan_report();
        assert_eq!((report.files, report.entries, report.deleted), (3, 3, 0));
        assert_eq!(store.stats(), (3, charges.iter().sum()));
        assert_eq!(lru_order(&store), keys);
        assert!(block_bytes_add_up(&store));
        // A read with no wait finds that it does not verify and
        // leaves it to a read through a slot, as for any corrupt
        // entry.
        assert!(matches!(store.get_cached("forged"), CachedRead::Wait));
        assert!(store.contains("forged"));
        // That read is a miss and cleans up.
        assert_eq!(store.get("forged"), None);
        assert!(!file("forged").exists());
        assert_eq!(store.stats(), (2, charges[1] + charges[2]));
        assert!(block_bytes_add_up(&store));
        assert_eq!(store.get("stale"), None);
        assert!(!file("stale").exists());
        assert_eq!(store.stats(), (1, charges[2]));
        assert!(block_bytes_add_up(&store));
        assert_eq!(store.get("good").unwrap().bytes.as_ref(), &payload);
        // A write of the key lands again and serves.
        store.put("forged", &image(b"fresh"));
        assert_eq!(store.get("forged").unwrap().bytes.as_ref(), b"fresh");
        assert_eq!(lru_order(&store), ["good", "forged"]);
        assert_eq!((store.errors(), store.unlinks_failed()), (0, 0));
        assert_eq!(store.queued(), (0, 0));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_entry_that_does_not_verify_is_evicted_in_its_turn_and_a_rewrite_drops_it() {
        // Issue #803: until its first read, an entry the boot
        // scan indexed by its header is charged against the
        // budget like any other, so a write evicts it in its
        // turn and deletes its file. A group learned for one
        // queues a rewrite, which reads it, finds that it does
        // not verify and drops it. Throughout, the total is the
        // sum of the charges indexed.
        let dir = temp_dir("unverified-evicted");
        let payload = [7u8; 300];
        let keys: Vec<String> = (0..3).map(|i| format!("old/{i}")).collect();
        left_by_a_previous_run(&dir, &keys, &payload);
        let file = |key: &str| dir.join(format!("{}.bin", key_stem(key)));
        forge_payload(&file(&keys[0]));
        forge_payload(&file(&keys[1]));
        let len = std::fs::metadata(file(&keys[2])).unwrap().len() as usize;
        let one = charge_in(&dir, &keys[0], len);
        let store = DiskStore::open(&dir, 3 * one + one / 2, test_entry_key()).unwrap();
        assert_eq!(lru_order(&store), keys);
        store.put("new/0", &image(&payload));
        assert_eq!(lru_order(&store), [&keys[1], &keys[2], "new/0"]);
        assert!(!file(&keys[0]).exists());
        assert!(block_bytes_add_up(&store));
        assert!(matches!(
            store.learn_groups(&keys[1], &groups(&["g"]), Bucket::Unknown),
            Learned::Indexed { grew: true, .. }
        ));
        assert_eq!(store.queued(), (1, 0));
        store.drain_now();
        assert_eq!(lru_order(&store), [&keys[2], "new/0"]);
        assert!(!file(&keys[1]).exists());
        assert!(block_bytes_add_up(&store));
        assert_eq!(store.queued(), (0, 0));
        assert_eq!(store.stats().1, 2 * one);
        assert_eq!((store.errors(), store.unlinks_failed()), (0, 0));
        assert_eq!(store.get(&keys[2]).unwrap().bytes.as_ref(), &payload);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The bytes this thread's reads have returned so far, as
    /// Linux counts them.
    #[cfg(target_os = "linux")]
    fn thread_bytes_read() -> u64 {
        std::fs::read_to_string("/proc/thread-self/io")
            .unwrap()
            .lines()
            .find_map(|line| line.strip_prefix("rchar: "))
            .unwrap()
            .parse()
            .unwrap()
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_boot_scan_reads_the_head_of_each_entry_file_not_the_whole_file() {
        // Issue #803: the scan read each entry whole to check
        // its MAC, so its time grew with the tier's bytes. It
        // reads at most `SCAN_HEAD_BYTES` of each now, counted
        // here as the bytes this thread's reads returned: the
        // scan of `DiskStore::open` runs on the calling thread.
        let dir = temp_dir("scan-head");
        let keys: Vec<String> = (0..4).map(|i| format!("large/{i}")).collect();
        let payload = vec![7u8; 192 * 1024];
        left_by_a_previous_run(&dir, &keys, &payload);
        let before = thread_bytes_read();
        let store = DiskStore::open(&dir, 4_000_000, test_entry_key()).unwrap();
        let read = thread_bytes_read() - before;
        assert_eq!(store.scan_report().entries, 4);
        // The first count's own read of /proc counts too.
        assert!(
            read <= (keys.len() * SCAN_HEAD_BYTES + 4096) as u64,
            "the scan read {read} bytes of {} entries of {} bytes",
            keys.len(),
            payload.len()
        );
        for key in &keys {
            assert_eq!(store.get(key).unwrap().bytes.as_ref(), &payload[..]);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_scans_head_and_rest_read_a_file_as_a_capped_read_does() {
        // Issue #803: the head the boot scan reads, with the rest
        // when it reads on, is the file as a capped read takes
        // it, up to the cap and no further, and the head says it
        // holds the whole file only when it does.
        let dir = temp_dir("read-head");
        let path = dir.join("entry.bin");
        let head = SCAN_HEAD_BYTES;
        let bytes: Vec<u8> = (0..3 * head).map(|n| (n % 251) as u8).collect();
        let sizes = [
            0,
            1,
            99,
            100,
            101,
            head - 1,
            head,
            head + 1,
            2 * head,
            3 * head,
        ];
        for cap in [100, head - 1, head, head + 1, 2 * head, usize::MAX] {
            for len in sizes {
                std::fs::write(&path, &bytes[..len]).unwrap();
                let (mut file, meta) = open_regular(&path).unwrap();
                let read =
                    read_open_head(&mut file, meta.len(), cap).and_then(|(mut data, whole)| {
                        assert!(
                            !whole || data.len() == len,
                            "{len} bytes under a cap of {cap}"
                        );
                        assert!(data.len() <= head, "{len} bytes under a cap of {cap}");
                        if !whole {
                            read_open_rest(file, &mut data, meta.len(), cap)?;
                        }
                        Some(data)
                    });
                assert_eq!(
                    read,
                    read_capped(&path, cap),
                    "{len} bytes under a cap of {cap}"
                );
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_boot_scan_indexes_exactly_the_files_a_whole_read_parses() {
        // Issue #803: the scan reads a file's first
        // `SCAN_HEAD_BYTES`, parses its header against the file's
        // length, and reads the whole file only when that does
        // not parse, as for a header longer than the head. It
        // indexes a file exactly when the whole file parses as
        // an entry of its name's key, as the scan that read every
        // file whole did (every file here that parses verifies
        // too), and deletes the rest: entries with a header
        // longer than the head, entries with a short header and
        // a payload past it, and small ones, each whole, cut at
        // and around the head's end and its header's, with a
        // byte added, and with a payload length one off, and an
        // empty file.
        let key = test_entry_key();
        let many: Vec<String> = (0..700)
            .map(|i| format!("group-{i:04}-of-a-long-list"))
            .collect();
        let many: Vec<&str> = many.iter().map(String::as_str).collect();
        let shapes: [(&str, Vec<u8>, &[&str]); 3] = [
            ("long", vec![3u8; 4096], &many),
            ("big", vec![5u8; 64 * 1024], &[]),
            ("small", vec![9u8; 100], &["hero"]),
        ];
        let mut files: Vec<(String, Vec<u8>)> = Vec::new();
        for (shape, payload, groups) in &shapes {
            let whole = |n: usize| {
                let name = format!("{shape}/{n}");
                let data = serialize_entry(&name, &grouped_image(payload, groups), &key);
                (name, data)
            };
            // Where to cut an entry `len` bytes long whose header
            // takes `header` of them.
            let cuts: [fn(usize, usize) -> usize; 10] = [
                |_, _| 0,
                |_, _| 1,
                |_, _| 10,
                |_, header| header - 1,
                |_, header| header,
                |_, header| header + 1,
                |_, _| SCAN_HEAD_BYTES - 1,
                |_, _| SCAN_HEAD_BYTES,
                |_, _| SCAN_HEAD_BYTES + 1,
                |len, _| len - 1,
            ];
            files.push(whole(files.len()));
            for cut in cuts {
                let (name, data) = whole(files.len());
                let at = cut(data.len(), data.len() - payload.len());
                if at < data.len() {
                    files.push((name, data[..at].to_vec()));
                }
            }
            let (name, mut data) = whole(files.len());
            data.push(0);
            files.push((name, data));
            for off_by in [-1i64, 1] {
                let name = format!("{shape}/{}", files.len());
                let tail = [format!("{name}\n").as_bytes(), payload].concat();
                let length = (payload.len() as i64 + off_by).to_string();
                files.push((
                    name.clone(),
                    crafted_entry("0", &name.len().to_string(), &length, &tail),
                ));
            }
            let name = format!("{shape}/{}", files.len());
            let tail = [format!("{name}\n").as_bytes(), payload].concat();
            let length = payload.len().to_string();
            files.push((
                name.clone(),
                crafted_entry("0", &name.len().to_string(), &length, &tail),
            ));
        }
        let long = &files.iter().find(|(name, _)| name == "long/0").unwrap().1;
        assert!(
            long.len() - 4096 > SCAN_HEAD_BYTES,
            "the long header fits the head"
        );
        let dir = temp_dir("scan-edges");
        std::fs::create_dir_all(&dir).unwrap();
        for (name, data) in &files {
            std::fs::write(dir.join(format!("{}.bin", key_stem(name))), data).unwrap();
        }
        let parses = |name: &str, data: &[u8]| {
            parse_header_bytes(data, data.len()).is_some_and(|header| header.key == name)
                && parse_entry(data, &key).is_some()
        };
        let expected: Vec<&str> = files
            .iter()
            .filter(|(name, data)| parses(name, data))
            .map(|(name, _)| name.as_str())
            .collect();
        assert_eq!(expected.len(), 3 * 2, "{expected:?}");
        let store = DiskStore::open(&dir, 16_000_000, key.clone()).unwrap();
        let report = store.scan_report();
        assert_eq!(
            (
                report.files,
                report.entries,
                report.deleted,
                report.skipped()
            ),
            (
                files.len() as u64,
                expected.len(),
                (files.len() - expected.len()) as u64,
                0
            )
        );
        for (name, data) in &files {
            let kept = expected.contains(&name.as_str());
            assert_eq!(store.contains(name), kept, "{name}: {} bytes", data.len());
            assert_eq!(store.file_for(&key_stem(name)).exists(), kept, "{name}");
            if kept {
                assert_eq!(
                    store.get(name).unwrap(),
                    parse_entry(data, &key).unwrap().1,
                    "{name}"
                );
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_lookup_that_deletes_an_entry_that_does_not_verify_logs_it_at_a_limited_rate() {
        // Issue #803 review: the boot scan deleted the entries that
        // do not verify, counted them in its line and logged them.
        // It indexes them by their header now, so the lookup that
        // deletes one logs it instead, the first at once and then
        // at most one line every 10 seconds with a count of the
        // rest. A file that is not an entry stays silent at a
        // lookup, as it was: the boot scan deletes those.
        let dir = temp_dir("unverified-logged");
        let payload = [7u8; 300];
        let keys: Vec<String> = ["forged", "stale", "cut", "good"]
            .map(String::from)
            .to_vec();
        left_by_a_previous_run(&dir, &keys, &payload);
        let file = |key: &str| dir.join(format!("{}.bin", key_stem(key)));
        forge_payload(&file("forged"));
        let earlier = crate::url::entry_key(b"an earlier storage secret");
        rewrite_in_place(
            &file("stale"),
            &serialize_entry("stale", &image(&payload), &earlier),
        );
        let store = DiskStore::open(&dir, 1_000_000, test_entry_key()).unwrap();
        assert_eq!(store.scan_report().entries, 4);
        let cut = std::fs::read(file("cut")).unwrap();
        rewrite_in_place(&file("cut"), &cut[..cut.len() - 1]);
        let log = &store.unverified_log;
        assert!(store.get("cut").is_none());
        assert!(!file("cut").exists());
        assert_eq!(log.next_line_ms.load(Ordering::Relaxed), 0, "not logged");
        assert!(store.get("forged").is_none());
        let first = log.next_line_ms.load(Ordering::Relaxed);
        assert!(first > 0, "the first is logged at once");
        assert_eq!(log.since.load(Ordering::Relaxed), 0);
        assert!(store.get("stale").is_none());
        assert_eq!(log.since.load(Ordering::Relaxed), 1, "counted for the next");
        assert_eq!(
            log.note(first, "a lookup deleted f").unwrap(),
            "result storage: a lookup deleted f; 1 more entry files that do not verify \
             deleted by lookups since the last line"
        );
        assert!(!file("forged").exists() && !file("stale").exists());
        assert_eq!(store.get("good").unwrap().bytes.as_ref(), &payload);
        assert_eq!((store.errors(), store.unlinks_failed()), (0, 0));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Check that `store`'s index and the entry files in `dir`
    /// agree once the queued jobs have run (issue #803 review):
    /// one file per record, of the length the record holds, and
    /// no other; each charge what the record's key, file and
    /// groups cost; the totals their sums; and the counts
    /// `/metrics` reads say that nothing failed and nothing
    /// waits. A learned group grows a charge without a write to
    /// evict for it, so the budget is checked where a write or
    /// the boot made room.
    fn index_and_files_in_step(store: &DiskStore, dir: &Path) {
        store.drain_now();
        let mut on_disk: Vec<(String, usize)> = std::fs::read_dir(dir)
            .unwrap()
            .flatten()
            .filter_map(|entry| {
                let name = entry.file_name().into_string().ok()?;
                let stem = name.strip_suffix(".bin")?.to_string();
                let len = entry.metadata().unwrap().len() as usize;
                (stem.len() == 64).then_some((stem, len))
            })
            .collect();
        on_disk.sort();
        let inner = store.inner.lock().unwrap();
        let mut indexed: Vec<(String, usize)> = inner
            .entries
            .values()
            .map(|record| (record.stem.clone(), record.file_bytes))
            .collect();
        indexed.sort();
        assert_eq!(indexed, on_disk, "the index and the files on disk");
        for (key, record) in &inner.entries {
            assert_eq!(record.stem, key_stem(key));
            assert_eq!(
                record.charge,
                entry_charge(key, record.file_bytes, &record.groups, inner.block),
                "{key}"
            );
            assert_eq!(inner.order.get(&record.stamp), Some(key));
        }
        assert_eq!(inner.order.len(), inner.entries.len());
        let charged: usize = inner.entries.values().map(|record| record.charge).sum();
        let blocks: usize = inner
            .entries
            .values()
            .map(|record| in_blocks(record.file_bytes, inner.block))
            .sum();
        assert_eq!((inner.total_bytes, inner.block_bytes), (charged, blocks));
        drop(inner);
        assert_eq!((store.errors(), store.unlinks_failed()), (0, 0));
        assert_eq!(store.queued(), (0, 0));
        assert_eq!(store.ops_in_flight(), 0);
    }

    #[test]
    fn entries_that_do_not_verify_among_real_ones_under_a_tight_budget_keep_the_index_and_the_files_in_step()
     {
        // Issue #803 review: entries that do not verify, indexed
        // by their header, are charged, evicted, rewritten,
        // purged and read among real ones, in a budget that holds
        // about a third of what a previous run left. The boot
        // keeps the newest that fit, verified or not. Then writes,
        // lookups, reads with no wait, learned groups and group
        // purges run in a seeded random order. No lookup serves an
        // entry that does not verify; and after every step the
        // index, its totals and the counts /metrics reads agree
        // with the files on disk.
        let key = test_entry_key();
        let earlier = crate::url::entry_key(b"an earlier storage secret");
        let dir = temp_dir("unverified-budget");
        std::fs::create_dir_all(&dir).unwrap();
        let block = volume_block(&dir);
        let mut seed = 0x2545_F491_4F6C_DD1Du64;
        let mut next = move |n: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % n as u64) as usize
        };
        let all_groups = ["a", "b", "c"];
        let pick_groups = |next: &mut dyn FnMut(usize) -> usize| -> Vec<&str> {
            all_groups.into_iter().filter(|_| next(3) == 0).collect()
        };
        // The keys whose indexed copy does not verify, and the
        // payload of every real copy.
        let mut forged: HashSet<String> = HashSet::new();
        let mut payloads: HashMap<String, Vec<u8>> = HashMap::new();
        let mut charges = Vec::new();
        for i in 0..60 {
            let name = format!("old/{i}");
            let payload = vec![i as u8; 100 + next(20_000)];
            let image = grouped_image(&payload, &pick_groups(&mut next));
            let data = match i % 3 {
                0 => serialize_entry(&name, &image, &key),
                1 => serialize_entry(&name, &image, &earlier),
                _ => {
                    let mut data = serialize_entry(&name, &image, &key);
                    let last = data.len() - 1;
                    data[last] ^= 0xFF;
                    data
                }
            };
            let path = dir.join(format!("{}.bin", key_stem(&name)));
            std::fs::write(&path, &data).unwrap();
            std::fs::File::options()
                .write(true)
                .open(&path)
                .unwrap()
                .set_modified(
                    std::time::SystemTime::UNIX_EPOCH
                        + std::time::Duration::from_secs(1_000_000 + i as u64),
                )
                .unwrap();
            charges.push(entry_charge(&name, data.len(), &image.groups, block));
            if i % 3 == 0 {
                payloads.insert(name, payload);
            } else {
                forged.insert(name);
            }
        }
        let budget = charges.iter().sum::<usize>() / 3;
        let store = DiskStore::open(&dir, budget, key.clone()).unwrap();
        let (mut fit, mut sum) = (0, 0);
        for charge in charges.iter().rev() {
            if sum + charge > budget {
                break;
            }
            sum += charge;
            fit += 1;
        }
        let report = store.scan_report();
        assert_eq!(
            (
                report.files,
                report.entries,
                report.deleted,
                report.undeleted
            ),
            (60, fit, (60 - fit) as u64, 0)
        );
        let newest: Vec<String> = (60 - fit..60).map(|i| format!("old/{i}")).collect();
        assert_eq!(lru_order(&store), newest);
        assert!(newest.iter().any(|name| forged.contains(name)));
        index_and_files_in_step(&store, &dir);
        assert!(store.stats().1 <= budget);
        // How the copies that do not verify went.
        let (mut read, mut evicted, mut rewritten, mut purged, mut replaced) = (0, 0, 0, 0, 0);
        let mut written = 0;
        // Writes evict the oldest first, whether they verify or
        // not.
        while evicted == 0 {
            assert!(
                written < 10,
                "no write evicted an entry that does not verify"
            );
            let before = store.keys();
            written += 1;
            let new = format!("new/{written}");
            let payload = vec![(written % 251) as u8; 20_000];
            store.put(&new, &image(&payload));
            assert!(store.contains(&new) && store.stats().1 <= budget);
            payloads.insert(new, payload);
            evicted += before
                .iter()
                .filter(|key| forged.contains(*key) && !store.contains(key))
                .count();
            forged.retain(|key| store.contains(key));
            index_and_files_in_step(&store, &dir);
        }
        for step in 0..400 {
            let mut indexed = store.keys();
            indexed.sort();
            let Some(name) = (!indexed.is_empty()).then(|| indexed[next(indexed.len())].clone())
            else {
                continue;
            };
            let was_forged = forged.contains(&name);
            match next(10) {
                0..=3 => {
                    let got = store.get(&name);
                    if was_forged {
                        assert!(got.is_none(), "{name} served at step {step}");
                        assert!(!store.file_for(&key_stem(&name)).exists());
                        read += 1;
                    } else {
                        assert_eq!(got.unwrap().bytes.as_ref(), payloads[&name].as_slice());
                    }
                }
                4 => match store.get_cached(&name) {
                    CachedRead::Hit(image, _) => {
                        assert!(!was_forged, "{name} served at step {step}");
                        assert_eq!(image.bytes.as_ref(), payloads[&name].as_slice());
                    }
                    CachedRead::Wait => {}
                    CachedRead::Miss => panic!("{name} is indexed"),
                },
                5 | 6 => {
                    written += 1;
                    let new = format!("new/{written}");
                    let payload = vec![(written % 251) as u8; 100 + next(20_000)];
                    let groups = pick_groups(&mut next);
                    store.put(&new, &grouped_image(&payload, &groups));
                    assert!(store.contains(&new) && store.stats().1 <= budget);
                    payloads.insert(new, payload);
                    evicted += indexed
                        .iter()
                        .filter(|key| forged.contains(*key) && !store.contains(key))
                        .count();
                }
                7 => {
                    let learned = format!("z{step}");
                    store.learn_groups(&name, &groups(&[&learned]), Bucket::Unknown);
                    store.drain_now();
                    assert_eq!(store.contains(&name), !was_forged, "{name}");
                    rewritten += usize::from(was_forged);
                }
                8 => {
                    store.purge_group(all_groups[next(3)]);
                    purged += indexed
                        .iter()
                        .filter(|key| forged.contains(*key) && !store.contains(key))
                        .count();
                }
                _ => {
                    // A write of a key whose indexed copy does not
                    // verify takes its place.
                    let payload = vec![(step % 251) as u8; 100 + next(20_000)];
                    store.put(&name, &image(&payload));
                    assert_eq!(store.get(&name).unwrap().bytes.as_ref(), &payload[..]);
                    payloads.insert(name.clone(), payload);
                    replaced += usize::from(was_forged);
                }
            }
            forged.retain(|key| store.contains(key) && !payloads.contains_key(key));
            index_and_files_in_step(&store, &dir);
        }
        for name in forged.clone() {
            assert!(store.get(&name).is_none(), "{name}");
            read += 1;
        }
        index_and_files_in_step(&store, &dir);
        assert!(
            read > 0 && evicted > 0 && rewritten > 0 && purged > 0 && replaced > 0,
            "read {read}, evicted {evicted}, rewritten {rewritten}, purged {purged}, replaced {replaced}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn two_lookups_of_an_entry_that_does_not_verify_at_once_serve_neither_and_delete_it_once() {
        // Issue #803 review: two lookups read the same copy that
        // does not verify before either checks it. The first to
        // take the index lock removes the record with its charge
        // and deletes the file; the other finds the record gone
        // and is a miss. Neither serves it, nothing fails, and the
        // index and the files stay in step.
        for round in 0..20 {
            let dir = temp_dir(&format!("unverified-twice-{round}"));
            let keys: Vec<String> = ["forged", "good"].map(String::from).to_vec();
            let payload = [9u8; 3000];
            left_by_a_previous_run(&dir, &keys, &payload);
            forge_payload(&dir.join(format!("{}.bin", key_stem("forged"))));
            let store = Arc::new(DiskStore::open(&dir, 1_000_000, test_entry_key()).unwrap());
            assert!(store.contains("forged"));
            // Each lookup waits, its read done, until both have read.
            let met = Arc::new((Mutex::new(0usize), Condvar::new()));
            let meet = met.clone();
            store.set_read_hold(Some(Arc::new(move || {
                let (count, wake) = &*meet;
                let mut count = count.lock().unwrap();
                *count += 1;
                wake.notify_all();
                let _ = wake
                    .wait_timeout_while(count, std::time::Duration::from_secs(10), |n| *n < 2)
                    .unwrap();
            })));
            let lookups: Vec<_> = (0..2)
                .map(|n| {
                    let store = store.clone();
                    std::thread::spawn(move || match n {
                        0 => store.get("forged"),
                        _ => store.get_with_id("forged").map(|(image, _)| image),
                    })
                })
                .collect();
            for lookup in lookups {
                assert!(lookup.join().unwrap().is_none(), "round {round}");
            }
            store.set_read_hold(None);
            assert_eq!(*met.0.lock().unwrap(), 2, "both read the copy");
            assert!(!store.contains("forged"));
            assert!(!store.file_for(&key_stem("forged")).exists());
            assert_eq!(lru_order(&store), ["good"]);
            index_and_files_in_step(&store, &dir);
            assert_eq!(store.get("good").unwrap().bytes.as_ref(), &payload);
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn entries_that_do_not_verify_written_over_or_deleted_while_the_boot_scan_runs_leave_the_index_in_step()
     {
        // Issue #803 review (#708): while the scan is held at a
        // read, a write lands over one copy that does not verify
        // and two such files are deleted. The scan has read the
        // file it is held at and those before it, none after. A
        // deleted file it read is indexed, as on main, and is a
        // miss at its first lookup; one it had not read is gone
        // when it looks. The written key serves its write whether
        // the scan read the old file or not, another copy that
        // does not verify is indexed and is a miss at its first
        // lookup, and the index and the files agree. The scan is
        // held at one deleted file's read first, then at its
        // first read, whichever that is: the files come in no set
        // order.
        for held_at in [Some("deleted/0"), None] {
            let dir = temp_dir(&format!("unverified-during-scan-{}", held_at.is_some()));
            let keys: Vec<String> = ["written", "deleted/0", "deleted/1", "left", "good"]
                .map(String::from)
                .to_vec();
            let payload = [5u8; 2000];
            left_by_a_previous_run(&dir, &keys, &payload);
            let file = |key: &str| dir.join(format!("{}.bin", key_stem(key)));
            for key in &keys[..4] {
                forge_payload(&file(key));
            }
            let store = Arc::new(DiskStore::unscanned(&dir, 1_000_000, test_entry_key()));
            let open = Arc::new((Mutex::new(false), Condvar::new()));
            let (held_tx, held) = std::sync::mpsc::channel();
            let held_tx = Mutex::new(held_tx);
            let gate = open.clone();
            let target = held_at.map(file);
            // The files the scan has read, in order.
            let read = Arc::new(Mutex::new(Vec::new()));
            let reading = read.clone();
            store.set_hold(Some(Arc::new(move |kind, path| {
                if kind == OpKind::Read && std::thread::current().name() == Some(SCAN_THREAD) {
                    reading.lock().unwrap().push(path.to_path_buf());
                }
                if kind == OpKind::Read
                    && std::thread::current().name() == Some(SCAN_THREAD)
                    && target.as_deref().is_none_or(|target| target == path)
                {
                    let _ = held_tx.lock().unwrap().send(());
                    let (flag, wake) = &*gate;
                    let _ = wake
                        .wait_timeout_while(
                            flag.lock().unwrap(),
                            std::time::Duration::from_secs(20),
                            |open| !*open,
                        )
                        .unwrap();
                }
                Ok(())
            })));
            store.begin_scan();
            held.recv_timeout(std::time::Duration::from_secs(10))
                .unwrap();
            let read_before = read.lock().unwrap().clone();
            store.put("written", &image(b"fresh"));
            for key in ["deleted/0", "deleted/1"] {
                std::fs::remove_file(file(key)).unwrap();
            }
            *open.0.lock().unwrap() = true;
            open.1.notify_all();
            let report = scan_ended(&store);
            store.set_hold(None);
            assert_eq!(report.phase, ScanPhase::Done);
            for key in ["deleted/0", "deleted/1"] {
                assert_eq!(
                    store.contains(key),
                    read_before.contains(&file(key)),
                    "{key}"
                );
                assert!(store.get(key).is_none(), "{key}");
            }
            assert!(store.contains("left"));
            assert!(store.get("left").is_none());
            assert!(!file("left").exists());
            assert_eq!(store.get("written").unwrap().bytes.as_ref(), b"fresh");
            assert_eq!(store.get("good").unwrap().bytes.as_ref(), &payload);
            let mut kept = store.keys();
            kept.sort();
            assert_eq!(kept, ["good", "written"]);
            index_and_files_in_step(&store, &dir);
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
}
