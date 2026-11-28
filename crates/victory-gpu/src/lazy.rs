//! What shaders wrote stays in the copy, not in title memory, until the CPU
//! touches it (`VICTORY_LAZY_LAND=1`; off by default).
//!
//! The title allocates a buffer of 21 MB with `XMemAllocDefault` that its
//! shaders write every frame and its CPU never reads: a fault probe over a
//! whole run of 165 s (`crate::probe`) saw no access of the title's to it,
//! only ours. Landing it put some 22 MB a frame into title memory (3 ms, 10
//! ms of the landing threads' time), and the refresh after it read all of
//! that back to find it was only the landing's (`VICTORY_LAND_ECHO`): twice
//! as many touches again, for bytes nobody reads.
//!
//! For a copy that may be lazy ([`slot_for`]), the landing puts what the
//! card wrote into the copy's CPU side alone ([`Lander::land`]), as the
//! merge would have, and the 4 KiB pages of title memory it would have
//! written are "ahead": the copy holds their bytes, title memory does not,
//! and they are made inaccessible. The first touch of one, the title's or
//! ours (`crate::safecopy`, `crate::host::read`), faults into [`on_fault`],
//! which puts the copy's bytes of that page into title memory, makes it
//! read-write again and lets the access go on: then it sees what a landing
//! would have left there. Kernel calls do not fault: those of ours that
//! read or write title memory, and the runtime's file reads into it, land
//! the pages first ([`land_range`]). A refresh leaves pages that are ahead
//! out (`crate::shadow::Shadow::take`): the copy holds the truth there, and
//! since nothing wrote the title memory, the write watch does not name them
//! anyway.
//!
//! Which copies: those in the card's memory whose title memory lies whole
//! inside a write-watched `XMemAllocDefault` block (private memory, no view
//! of physical pages that another address could show:
//! [`title_memory_private`]), 1 MiB long or more, at most [`SLOTS`] of them,
//! and only while no other copy holds any of that memory ([`copy_made`]:
//! another copy is told of changes by the write watch alone, which knows
//! nothing of what a lazy one holds ahead). A copy whose pages ahead are
//! landed on demand more than [`MOST`] times in a second is read by the
//! CPU: it lands as before from then on. Off with `VICTORY_READER_PROBE_LEN`
//! (the probe protects the same pages) and `VICTORY_INPLACE` (the card reads
//! title memory itself there).
//!
//! Not seen: the kernel reading title memory for the title's own calls that
//! the runtime passes straight to the host (`WriteFile`, `send`): such a
//! call would fail on a page ahead. Nothing of the kind was seen of the
//! title's buffers (the probe saw no access at all to the one this is for).
//!
//! # Why a page may be left behind
//!
//! A piece's page becomes ahead only if the piece holds all of its 4 KiB
//! (no title bytes the card has not received cut into it), the card changed
//! something there, and title memory holds what the copy held before the
//! landing. That last is looked at with the page read-only, so no write of
//! the title's can come between the look and the page going inaccessible.
//! Then what the merge would put there is, byte for byte, what the CPU side
//! holds: the card's byte where it differs from the copy's, else the
//! copy's, which is the title's. A page that is ahead already takes the
//! card's bytes into the copy alone, whatever of it the piece holds: title
//! memory cannot have changed since, so the same holds.
//!
//! # Locking
//!
//! Each slot has a read-write lock over its state and its bits. Landing
//! threads (`crate::land::each`) and refresh threads (`crate::shadow`'s wide
//! ones) take it shared, the fault handler and whatever lands pages on
//! demand take it alone. Under the shared lock nothing touches title memory
//! but the look at a page made read-only by that thread (which does not
//! fault: the read is a `crate::safecopy` copy, which fails if the page is
//! gone), and nothing waits for any other lock; the whole landing of a
//! piece's other pages, and every refresh read, runs after it is let go. So
//! a thread waiting for the lock alone, in the handler, waits only for
//! threads that will let it go without waiting for anything themselves,
//! whatever that thread holds (a copy's `merging` lock, its `before` lock,
//! the guards' lock). A thread that holds a slot's lock and faults anyway
//! must not wait for it again (the lock is not reentrant): [`INSIDE`] says
//! so, and such a fault is left to the next handler (`crate::watch`'s, which
//! sends our copies to their failing exits) or is the crash it would have
//! been. The handler is registered after `crate::watch`'s, ahead of it, so
//! a fault on a page ahead is never taken there for a missing page.
//!
//! Pages come back to title memory whenever what they are in ends: the copy
//! is dropped ([`release`]), turned off ([`retire`]); and title memory that
//! is freed or unmapped drops what was ahead in it ([`freed`]), with no
//! protection of ours left on it.

use std::cell::Cell;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock, RwLock, RwLockReadGuard, RwLockWriteGuard};

use windows_sys::Win32::System::Memory::{PAGE_NOACCESS, PAGE_READONLY, PAGE_READWRITE, VirtualProtect};

pub(crate) mod fetch;

/// The kernel's page: the unit pages are ahead in.
pub(crate) const PAGE: usize = 4096;
/// Copies that may be lazy at once.
const SLOTS: usize = 16;
/// The least length of a lazy copy.
pub(crate) const LEAST: usize = 1 << 20;
/// Pages landed on demand in a second past which a copy lands as before.
pub(crate) const MOST: u64 = 64;
/// The pages a piece (within one 64 KiB block) can touch.
const PIECE_PAGES: usize = crate::land::BLOCK / PAGE;

/// See the file.
pub(crate) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        // (The probe makes the same memory inaccessible on its own; a heap
        // opened on title memory, `VICTORY_INPLACE`, has the card read it
        // there, and refuses protections.)
        let asked = cfg!(test)
            || std::env::var_os("VICTORY_LAZY_LAND").is_some_and(|v| v == "1")
                && std::env::var_os("VICTORY_READER_PROBE_LEN").is_none()
                && std::env::var_os("VICTORY_INPLACE").is_none_or(|v| v == "0");
        // `crate::watch`'s handler first, then ours ahead of it.
        let on = asked && crate::safecopy::on();
        if on {
            install();
        }
        on
    })
}

#[cfg(test)]
thread_local! {
    /// For tests: run once by [`land_range`] between its look and its lock.
    pub(crate) static GAP: std::cell::RefCell<Option<Box<dyn FnMut()>>> = const { std::cell::RefCell::new(None) };
}

thread_local! {
    /// How many slot locks this thread holds: a fault then must not wait
    /// for one.
    static INSIDE: Cell<u32> = const { Cell::new(0) };
}

/// Counted in [`INSIDE`] while it lives: made before a lock is taken, and
/// dropped after it is let go (fields drop in order).
struct Inside;

impl Inside {
    fn enter() -> Inside {
        INSIDE.set(INSIDE.get() + 1);
        Inside
    }
}

impl Drop for Inside {
    fn drop(&mut self) {
        INSIDE.set(INSIDE.get() - 1);
    }
}

struct Read<'a> {
    state: RwLockReadGuard<'a, State>,
    _inside: Inside,
}

struct Write<'a> {
    state: RwLockWriteGuard<'a, State>,
    _inside: Inside,
}

/// A copy that may be lazy, while it is.
struct Slot {
    /// Its title memory, `[start, end)`; both 0 while the slot is free. Read
    /// without the lock to pass by faults elsewhere.
    start: AtomicUsize,
    end: AtomicUsize,
    /// Pages ahead.
    ahead: AtomicUsize,
    /// Of those, pages the card alone holds ([`fetch`]).
    card: AtomicUsize,
    state: RwLock<State>,
}

struct State {
    /// The copy's number (`Shadow::id`); 0: free.
    owner: u64,
    /// Its title memory and its CPU side's first byte.
    start: usize,
    end: usize,
    data: usize,
    /// The first page's number (of title memory).
    first: usize,
    /// A bit per page from `first` on: ahead. Set under the shared lock by
    /// the landing thread of the page's block, cleared alone.
    bits: Vec<AtomicU64>,
    /// Of the pages ahead, those whose bytes the card alone holds: neither
    /// title memory nor the CPU side has them ([`fetch`]). Set and cleared
    /// as `bits` are.
    cards: Vec<AtomicU64>,
    /// With [`fetch`]: the copy's card side, and where it comes down.
    side: Option<fetch::Side>,
    /// Why it is to land as before (read too much, or another copy holds
    /// some of its memory): it is let go by its next landing.
    off: Option<&'static str>,
    /// When the current second began (ms) and the pages landed on demand in
    /// it.
    window: (u64, u64),
}

const FREE: State =
    State { owner: 0, start: 0, end: 0, data: 0, first: 0, bits: Vec::new(), cards: Vec::new(), side: None, off: None, window: (0, 0) };

impl Slot {
    const fn new() -> Slot {
        Slot {
            start: AtomicUsize::new(0),
            end: AtomicUsize::new(0),
            ahead: AtomicUsize::new(0),
            card: AtomicUsize::new(0),
            state: RwLock::new(FREE),
        }
    }

    fn read(&self) -> Read<'_> {
        let inside = Inside::enter();
        Read { state: self.state.read().unwrap_or_else(|e| e.into_inner()), _inside: inside }
    }

    fn write(&self) -> Write<'_> {
        let inside = Inside::enter();
        Write { state: self.state.write().unwrap_or_else(|e| e.into_inner()), _inside: inside }
    }

    /// [`Slot::write`], or `None` if the lock can never be had: the fetching
    /// thread holds it and is gone (`ExitProcess` ended it, in its wait for
    /// the card: [`fetch::stuck`]). Then the caller gives up
    /// ([`fetch::give_up`]) instead of waiting for ever.
    fn write_unless_stuck(&self) -> Option<Write<'_>> {
        loop {
            let inside = Inside::enter();
            match self.state.try_write() {
                Ok(state) => return Some(Write { state, _inside: inside }),
                Err(std::sync::TryLockError::Poisoned(e)) => return Some(Write { state: e.into_inner(), _inside: inside }),
                Err(std::sync::TryLockError::WouldBlock) => {}
            }
            drop(inside);
            if fetch::stuck() {
                return None;
            }
            std::thread::sleep(std::time::Duration::from_micros(100));
        }
    }

    /// Whether `[at, end)` meets the slot's memory (a free slot's is empty).
    fn meets(&self, at: usize, end: usize) -> bool {
        self.start.load(Ordering::Acquire) < end && at < self.end.load(Ordering::Acquire)
    }
}

static SLOTS_: [Slot; SLOTS] = [const { Slot::new() }; SLOTS];
/// Slots in use.
static ACTIVE: AtomicUsize = AtomicUsize::new(0);
/// Slots are given out one at a time.
static ASSIGN: Mutex<()> = Mutex::new(());
/// Write-watched `XMemAllocDefault` blocks.
static REGIONS: Mutex<Vec<Region>> = Mutex::new(Vec::new());
/// Every copy alive (`Shadow::new`) while this is on: by start and number,
/// its end ([`copy_made`]).
static COPIES: Mutex<std::collections::BTreeMap<(usize, u64), usize>> = Mutex::new(std::collections::BTreeMap::new());

/// A write-watched `XMemAllocDefault` block, `[start, end)`.
struct Region {
    start: usize,
    end: usize,
}

impl State {
    fn index(&self, page: usize) -> Option<usize> {
        page.checked_sub(self.first).filter(|&i| i < self.bits.len() * 64)
    }
    fn is_ahead(&self, i: usize) -> bool {
        self.bits[i / 64].load(Ordering::Relaxed) >> (i % 64) & 1 != 0
    }
    fn set(&self, i: usize) {
        self.bits[i / 64].fetch_or(1 << (i % 64), Ordering::Relaxed);
    }
    fn clear(&self, i: usize) {
        self.bits[i / 64].fetch_and(!(1 << (i % 64)), Ordering::Relaxed);
    }
    /// Whether page `i` (ahead) is the card's alone ([`fetch`]).
    fn is_card(&self, i: usize) -> bool {
        self.cards.get(i / 64).is_some_and(|w| w.load(Ordering::Relaxed) >> (i % 64) & 1 != 0)
    }
    fn set_card(&self, i: usize) {
        self.cards[i / 64].fetch_or(1 << (i % 64), Ordering::Relaxed);
    }
    fn clear_card(&self, i: usize) {
        self.cards[i / 64].fetch_and(!(1 << (i % 64)), Ordering::Relaxed);
    }
    /// The bits of pages that meet `[at, end)`.
    fn indices(&self, at: usize, end: usize) -> std::ops::Range<usize> {
        let from = (at / PAGE).max(self.first) - self.first;
        let to = (end.min(self.end).div_ceil(PAGE).saturating_sub(self.first)).min(self.bits.len() * 64);
        from..to.max(from)
    }
}

/// Since the last line: bytes landed into copies alone, faults on pages
/// ahead, pages landed on demand; since the start: copies turned off.
static COUNTS: [AtomicU64; 6] = [const { AtomicU64::new(0) }; 6];
const LEFT: usize = 0;
const FAULTS: usize = 1;
const DEMANDED: usize = 2;
const TURNED_OFF: usize = 3;
/// Since the last line: bytes the card alone was left to hold, and fetches
/// on demand ([`fetch`]).
const NOT_FETCHED: usize = 4;
const FETCHES: usize = 5;

/// Milliseconds since the handler was installed.
fn ms() -> u64 {
    static EPOCH: OnceLock<std::time::Instant> = OnceLock::new();
    EPOCH.get_or_init(std::time::Instant::now).elapsed().as_millis() as u64
}

/// The runtime made `[at, at + len)` write-watched private memory for an
/// `XMemAllocDefault` block: copies of title memory inside it may be lazy.
pub fn title_memory_private(at: usize, len: usize) {
    if len != 0 && on() {
        REGIONS.lock().unwrap_or_else(|e| e.into_inner()).push(Region { start: at, end: at.saturating_add(len) });
    }
}

/// A copy (`Shadow::new`) of title memory `[start, start + len)` is made.
/// Every copy is kept count of: one that shares memory with a lazy copy
/// reads that memory by itself, and is told of changes there only by the
/// write watch, which knows nothing of what the lazy one holds ahead. So a
/// lazy copy is lazy only while it is alone there ([`slot_for`]), and one
/// that is not alone any more is turned off (it lands its pages ahead at
/// its next landing, and makes none more; those the new copy reads first
/// fault and are landed for it then). Copies placed in title memory too:
/// the card reads them there.
pub(crate) fn copy_made(id: u64, start: usize, len: usize) {
    if len == 0 || !on() {
        return;
    }
    let end = start.saturating_add(len);
    // (With slots given out, or not, before or after: not between.)
    let _assign = ASSIGN.lock().unwrap_or_else(|e| e.into_inner());
    COPIES.lock().unwrap_or_else(|e| e.into_inner()).insert((start, id), end);
    for slot in &SLOTS_ {
        if slot.meets(start, end) {
            let mut w = slot.write();
            let s = &mut *w.state;
            if s.owner != 0 && s.owner != id && s.start < end && start < s.end && s.off.is_none() {
                s.off = Some("another copy holds part of its memory");
            }
        }
    }
}

/// The copy [`copy_made`] told of is dropped.
pub(crate) fn copy_gone(id: u64, start: usize) {
    if on() {
        COPIES.lock().unwrap_or_else(|e| e.into_inner()).remove(&(start, id));
    }
}

/// For tests: copies other tests made and never dropped (they are leaked)
/// of memory that is gone, and now `[start, end)` again, are forgotten.
#[cfg(test)]
pub(crate) fn forget_copies(start: usize, end: usize) {
    COPIES.lock().unwrap_or_else(|e| e.into_inner()).retain(|&(from, _), &mut to| to <= start || from >= end);
}

/// Whether `[start, end)` lies in a private block, and no copy but `id`
/// holds any of it: [`Some`] then; `Some(false)` if one does.
fn alone_in_region(id: u64, start: usize, end: usize) -> Option<bool> {
    REGIONS.lock().unwrap_or_else(|e| e.into_inner()).iter().find(|r| r.start <= start && end <= r.end)?;
    let copies = COPIES.lock().unwrap_or_else(|e| e.into_inner());
    Some(copies.range(..(end, 0)).all(|(&(_, other), &to)| other == id || to <= start))
}

/// What [`slot_for`] says.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Lazy {
    /// The copy is lazy, through this slot.
    Slot(usize),
    /// Not now: another copy holds some of its memory, or no slot is free.
    NotNow,
    /// Never.
    Never,
}

/// The slot of copy `id` of title memory `[start, start + len)`, whose CPU
/// side is at `data`, if it may be lazy (`allowed`: what the copy itself
/// says, see the file).
pub(crate) fn slot_for(id: u64, start: usize, len: usize, data: usize, allowed: bool) -> Lazy {
    if !allowed || len < LEAST || !on() {
        return Lazy::Never;
    }
    let Some(end) = start.checked_add(len) else {
        return Lazy::Never;
    };
    let _assign = ASSIGN.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(i) = SLOTS_.iter().position(|s| s.read().state.owner == id) {
        return Lazy::Slot(i);
    }
    match alone_in_region(id, start, end) {
        None => return Lazy::Never,
        Some(false) => return Lazy::NotNow,
        Some(true) => {}
    }
    // One copy to a page of title memory: another's protection would undo
    // this one's.
    let near = |s: &Slot| {
        let r = s.read();
        r.state.owner != 0 && r.state.start < end + PAGE && start < r.state.end + PAGE
    };
    if SLOTS_.iter().any(near) {
        return Lazy::NotNow;
    }
    let Some((i, slot)) = SLOTS_.iter().enumerate().find(|(_, s)| s.read().state.owner == 0) else {
        return Lazy::NotNow;
    };
    {
        let mut w = slot.write();
        let first = start / PAGE;
        let pages = end.div_ceil(PAGE) - first;
        *w.state = State {
            owner: id,
            start,
            end,
            data,
            first,
            bits: (0..pages.div_ceil(64)).map(|_| AtomicU64::new(0)).collect(),
            cards: (0..pages.div_ceil(64)).map(|_| AtomicU64::new(0)).collect(),
            side: None,
            off: None,
            window: (0, 0),
        };
        slot.ahead.store(0, Ordering::Relaxed);
        slot.card.store(0, Ordering::Relaxed);
        slot.start.store(start, Ordering::Release);
        slot.end.store(end, Ordering::Release);
    }
    ACTIVE.fetch_add(1, Ordering::AcqRel);
    tracing::info!(
        copy = id,
        at = format_args!("{start:#x}"),
        len = format_args!("{len:#x}"),
        "lazy landing on for a copy: what shaders write there stays in it until the CPU touches it (VICTORY_LAZY_LAND=1)"
    );
    Lazy::Slot(i)
}

/// Lands through slot `slot` for copy `id` while it is lazy; `None` once it
/// is not (let go, or turned off: then its pages ahead are landed here).
pub(crate) fn lander(slot: usize, id: u64) -> Option<Lander> {
    let off = {
        let r = SLOTS_[slot].read();
        if r.state.owner != id {
            return None;
        }
        r.state.off
    };
    if let Some(why) = off {
        retire(slot, id, why);
        return None;
    }
    Some(Lander { slot, id })
}

/// What lands a lazy copy's pieces ([`lander`]).
pub(crate) struct Lander {
    slot: usize,
    id: u64,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    /// Landed as before.
    Normal,
    /// Ahead already: the copy alone takes the card's bytes.
    Ahead,
    /// To be ahead, if title memory holds what the copy held.
    New,
    /// Was to be: title memory differed or could not be read.
    Dropped,
}

/// How many bytes of `[a, b)` `parts` (from, to; in order, apart) hold.
fn covered(parts: &[(usize, usize)], a: usize, b: usize) -> usize {
    parts.iter().map(|&(x, y)| y.min(b).saturating_sub(x.max(a))).sum()
}

/// `parts` without `[a, b)` of each of `out` (in order, apart).
fn without(parts: &[(usize, usize)], out: &[(usize, usize)]) -> Vec<(usize, usize)> {
    let mut left = Vec::with_capacity(parts.len() + out.len());
    for &(x, y) in parts {
        let mut at = x;
        for &(a, b) in out {
            if b <= at || a >= y {
                continue;
            }
            if a > at {
                left.push((at, a));
            }
            at = at.max(b);
        }
        if at < y {
            left.push((at, y));
        }
    }
    left
}

/// Runs of the same kind `kind` in `kinds`: from, to.
fn runs_of(kinds: &[Kind], kind: Kind) -> Vec<(usize, usize)> {
    let mut out: Vec<(usize, usize)> = Vec::new();
    for (k, &each) in kinds.iter().enumerate() {
        if each != kind {
            continue;
        }
        match out.last_mut() {
            Some(last) if last.1 == k => last.1 = k + 1,
            _ => out.push((k, k + 1)),
        }
    }
    out
}

fn protect(at: usize, len: usize, protection: u32) -> bool {
    let mut old = 0;
    // SAFETY: pages of a lazy copy's title memory, private memory of the
    // title's whose protection is ours to change (see the file).
    unsafe { VirtualProtect(at as *const _, len, protection, &mut old) != 0 }
}

/// Pages `first + k` of `kinds` that are [`Kind::New`] become ahead: marked
/// (so that a fault on one meanwhile waits for the lock the caller holds,
/// shared), made read-only (no write of the title's comes between the look
/// and the page going inaccessible), looked at, and made inaccessible if
/// title memory holds what `held(k)` (the copy's CPU side there) does;
/// else they are [`Kind::Normal`] again, as they were.
///
/// # Safety
/// `held(k)` is a page of the copy's CPU side for each page `New`.
unsafe fn take_pages(slot: &Slot, s: &State, first: usize, kinds: &mut [Kind], held: impl Fn(usize) -> *const u8) {
    let mut seen = [0u8; PAGE];
    for (k0, k1) in runs_of(kinds, Kind::New) {
        (k0..k1).for_each(|k| s.set(first + k - s.first));
        // (Counted with the bits: a kernel call asks the count first.)
        slot.ahead.fetch_add(k1 - k0, Ordering::Release);
        if !protect((first + k0) * PAGE, (k1 - k0) * PAGE, PAGE_READONLY) {
            (k0..k1).for_each(|k| s.clear(first + k - s.first));
            slot.ahead.fetch_sub(k1 - k0, Ordering::Release);
            kinds[k0..k1].fill(Kind::Normal);
        }
    }
    for (k, kind) in kinds.iter_mut().enumerate() {
        if *kind != Kind::New {
            continue;
        }
        // SAFETY: a page of title memory, read-only now (a page that is not
        // there fails the copy); ours; the caller's.
        let same = unsafe {
            crate::safecopy::copy(seen.as_mut_ptr(), ((first + k) * PAGE) as *const u8, PAGE)
                && seen[..] == *std::slice::from_raw_parts(held(k), PAGE)
        };
        if !same {
            *kind = Kind::Dropped;
        }
    }
    for (k0, k1) in runs_of(kinds, Kind::New) {
        if !protect((first + k0) * PAGE, (k1 - k0) * PAGE, PAGE_NOACCESS) {
            kinds[k0..k1].fill(Kind::Dropped);
        }
    }
    for (k0, k1) in runs_of(kinds, Kind::Dropped) {
        protect((first + k0) * PAGE, (k1 - k0) * PAGE, PAGE_READWRITE);
        (k0..k1).for_each(|k| s.clear(first + k - s.first));
        slot.ahead.fetch_sub(k1 - k0, Ordering::Release);
        kinds[k0..k1].fill(Kind::Normal);
    }
}

impl Lander {
    /// One piece of [`crate::land::piece`]'s (the same arguments): the
    /// pages it may leave behind take the card's bytes into the copy alone
    /// and are ahead (see the file); the rest of `parts` is returned, to be
    /// landed as before (by the caller, after this has let go of the lock).
    ///
    /// The pages left behind go into `notes` as written, as a landing
    /// beside the guards does ([`crate::land::Notes::ahead`]): whatever else
    /// reads that memory by what the journal says was written (textures,
    /// descriptors, other trackers; the write watch cannot say it, as
    /// nothing wrote the memory) takes it again, and faults it in.
    ///
    /// # Safety
    /// [`crate::land::piece`]'s, and `held` is this copy's CPU side at
    /// `title`; `copy` is that copy, which the job holds until `notes` are
    /// flushed.
    pub(crate) unsafe fn land(
        &self,
        title: usize,
        now: *const u8,
        held: *mut u8,
        parts: &[(usize, usize)],
        notes: &mut crate::land::Notes,
        copy: *const crate::shadow::Shadow,
    ) -> Vec<(usize, usize)> {
        let Some(end) = parts.last().map(|p| p.1).filter(|&e| e > 0) else {
            return Vec::new();
        };
        let first = title / PAGE;
        let count = (title + end - 1) / PAGE - first + 1;
        if count > PIECE_PAGES + 1 {
            return parts.to_vec();
        }
        let slot = &SLOTS_[self.slot];
        let mut kinds = [Kind::Normal; PIECE_PAGES + 1];
        let kinds = &mut kinds[..count];
        // Offsets in the piece of page `k`'s part of it.
        let span = |k: usize| (((first + k) * PAGE).max(title) - title, ((first + k + 1) * PAGE).min(title + end) - title);
        let mut left = 0u64;
        {
            let r = slot.read();
            let s = &*r.state;
            if s.owner != self.id || s.off.is_some() {
                return parts.to_vec();
            }
            for (k, kind) in kinds.iter_mut().enumerate() {
                let page = first + k;
                let Some(i) = s.index(page) else { continue };
                // (The card's alone, `fetch`: landed through a fault, as
                // before; never here, where the rest of it is not.)
                if s.is_card(i) {
                    continue;
                }
                if s.is_ahead(i) {
                    *kind = Kind::Ahead;
                    continue;
                }
                let (a, b) = span(k);
                let whole = b - a == PAGE && covered(parts, a, b) == PAGE && page * PAGE >= s.start && (page + 1) * PAGE <= s.end;
                // SAFETY: inside the piece; the caller's.
                if whole && unsafe { crate::safecopy::differ(now.add(a), held.add(a), PAGE) } {
                    *kind = Kind::New;
                }
            }
            // SAFETY: the caller's: `held` at the piece's pages.
            unsafe { take_pages(slot, s, first, kinds, |k| held.add(span(k).0)) };
            for (k, &kind) in kinds.iter().enumerate() {
                let (a, b) = span(k);
                match kind {
                    Kind::New => {
                        // SAFETY: inside the piece; the caller's.
                        unsafe { std::ptr::copy_nonoverlapping(now.add(a), held.add(a), PAGE) };
                        left += PAGE as u64;
                    }
                    Kind::Ahead => {
                        for &(x, y) in parts {
                            let (x, y) = (x.max(a), y.min(b));
                            if x < y {
                                // SAFETY: as above.
                                unsafe { std::ptr::copy_nonoverlapping(now.add(x), held.add(x), y - x) };
                                left += (y - x) as u64;
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        COUNTS[LEFT].fetch_add(left, Ordering::Relaxed);
        let out: Vec<(usize, usize)> =
            (0..count).filter(|&k| matches!(kinds[k], Kind::Ahead | Kind::New)).map(span).collect();
        if out.is_empty() {
            return parts.to_vec();
        }
        // Written, as far as anything asks (noted when the job's notes are
        // flushed, after the pages are inaccessible).
        let spans: Vec<(usize, usize)> = out.iter().map(|&(a, b)| (title + a, b - a)).collect();
        notes.ahead(&spans, copy);
        without(parts, &out)
    }
}

/// Of title memory `[from, to)` of copy `id` (slot `slot`), the runs that
/// are not ahead, in order; `None` if none of it is.
pub(crate) fn not_ahead(slot: usize, id: u64, from: usize, to: usize) -> Option<Vec<(usize, usize)>> {
    let slot = &SLOTS_[slot];
    if from >= to || slot.ahead.load(Ordering::Acquire) == 0 {
        return None;
    }
    let r = slot.read();
    let s = &*r.state;
    if s.owner != id {
        return None;
    }
    let indices = s.indices(from, to);
    if !indices.clone().any(|i| s.is_ahead(i)) {
        return None;
    }
    let mut out: Vec<(usize, usize)> = Vec::new();
    let mut at = from;
    for i in indices {
        if !s.is_ahead(i) {
            continue;
        }
        let page = (s.first + i) * PAGE;
        if page > at {
            out.push((at, page.min(to)));
        }
        at = at.max(page + PAGE);
    }
    if at < to {
        out.push((at, to));
    }
    Some(out)
}

/// Lands the pages ahead among bits `range`: made read-write, title memory
/// takes the copy's bytes (`put`; else the memory is going, and they are
/// only made read-write again). The caller holds the lock alone. Returns
/// pages.
///
/// One page at a time, each copied in right after it is made writable: a
/// write of another thread to the page in between does not fault, and the
/// copy would put the older bytes over it. Private memory has no second
/// view to write through while the page stays inaccessible, and the kernel
/// refuses to write it so, so that window remains: one 4 KiB copy long (well
/// under a microsecond), for a page no thread has seen since it went ahead
/// (any touch of it faulted, and waits for this lock).
fn land_ahead(slot: &Slot, s: &State, range: std::ops::Range<usize>, put: bool) -> u64 {
    let (mut i, mut n) = (range.start, 0);
    while i < range.end {
        if !s.is_ahead(i) {
            i += 1;
            continue;
        }
        // (Not landed: no copy to race with, so a run at once.)
        let mut j = i + 1;
        while !put && j < range.end && s.is_ahead(j) {
            j += 1;
        }
        let (at, len) = ((s.first + i) * PAGE, (j - i) * PAGE);
        // (The card's alone: fetched first, `fetch::now`; dropped with the
        // memory, `put` false. Never else.)
        if put && s.is_card(i) {
            static SAID: std::sync::Once = std::sync::Once::new();
            SAID.call_once(|| tracing::error!(at = format_args!("{at:#x}"), "lazy landing: a page the card alone holds landed unfetched"));
        }
        // Memory that is gone has nothing to take; the bits go either way.
        if protect(at, len, PAGE_READWRITE) && put {
            // SAFETY: title memory made writable here; the copy's CPU side
            // holds its bytes at the same offset. A fault in it fails the
            // copy (this thread is [`INSIDE`]: `crate::watch` takes it).
            unsafe { crate::safecopy::copy(at as *mut u8, (s.data + at - s.start) as *const u8, len) };
        }
        for k in i..j {
            if s.is_card(k) {
                s.clear_card(k);
                slot.card.fetch_sub(1, Ordering::Release);
            }
            s.clear(k);
        }
        slot.ahead.fetch_sub(j - i, Ordering::Release);
        n += (j - i) as u64;
        i = j;
    }
    n
}

/// `pages` more were landed on demand at `now` (ms) in a window of one
/// second (start, pages): whether the copy is read too much to be lazy.
fn too_many(window: &mut (u64, u64), pages: u64, now: u64) -> bool {
    if now >= window.0 + 1000 {
        *window = (now, 0);
    }
    window.1 += pages;
    window.1 > MOST
}

/// Landed `pages` on demand: counted for the copy, which may be read too
/// much now. The caller holds the lock alone.
fn demanded(s: &mut State, pages: u64) {
    COUNTS[DEMANDED].fetch_add(pages, Ordering::Relaxed);
    if too_many(&mut s.window, pages, ms()) && s.off.is_none() {
        s.off = Some("the CPU touched more than `most` pages of it ahead in a second");
    }
}

/// Before title memory `[at, at + len)` is touched where a fault would not
/// come to [`on_fault`] (the kernel's calls) or should not (a question to
/// Windows about the pages): its pages ahead are landed. Not on a thread
/// holding a slot's lock (its own code touches no page ahead).
pub(crate) fn land_range(at: usize, len: usize) {
    if len == 0 || ACTIVE.load(Ordering::Acquire) == 0 || INSIDE.get() != 0 {
        return;
    }
    let end = at.saturating_add(len);
    for slot in &SLOTS_ {
        if !slot.meets(at, end) || slot.ahead.load(Ordering::Acquire) == 0 {
            continue;
        }
        // (No lock is waited for that the fetching thread, gone, may hold.)
        if fetch::stuck() {
            fetch::give_up(slot);
            continue;
        }
        let any = {
            let r = slot.read();
            let s = &*r.state;
            s.owner != 0 && s.indices(at, end).any(|i| s.is_ahead(i))
        };
        if !any {
            continue;
        }
        #[cfg(test)]
        if let Some(mut gap) = GAP.with_borrow_mut(|gap| gap.take()) {
            gap();
        }
        let Some(mut w) = slot.write_unless_stuck() else {
            fetch::give_up(slot);
            continue;
        };
        if w.state.owner == 0 {
            continue;
        }
        let range = w.state.indices(at, end);
        // Asked with the lock held alone: a claim may have made pages the
        // card's alone since the look above (it takes the lock shared).
        if range.clone().any(|i| w.state.is_card(i)) {
            // The card's alone: all of the copy comes down, and it is lazy
            // no more.
            let owner = w.state.owner;
            drop(w);
            fetch::now(slot_index(slot), owner);
            continue;
        }
        let n = land_ahead(slot, &w.state, range, true);
        if n > 0 {
            demanded(&mut w.state, n);
        }
    }
}

/// Lets slot `slot` go if copy `id` has it: its pages ahead are landed, but
/// for those in title memory `[gone.0, gone.1)`, which is going away (they
/// are only made read-write again).
///
/// The slot's range stays (until another copy takes it) where the memory
/// stays: a fault on a page that was ahead, taken before this and looked at
/// after, is then still known for ours, and the access is made again.
fn let_go(slot: usize, id: u64, gone: (usize, usize)) -> bool {
    let slot_ = &SLOTS_[slot];
    let Some(mut w) = slot_.write_unless_stuck() else {
        fetch::give_up(slot_);
        return false;
    };
    if w.state.owner != id || id == 0 {
        return false;
    }
    let dropped = w.state.indices(gone.0, gone.1);
    land_ahead(slot_, &w.state, dropped, false);
    if slot_.card.load(Ordering::Acquire) != 0 {
        // What the card alone holds comes down first, by the thread for
        // it, which lets the slot go then (see [`fetch`]; not with the lock
        // held here, which it takes).
        drop(w);
        fetch::now(slot, id);
        if gone.0 < gone.1 {
            let Some(_w) = slot_.write_unless_stuck() else {
                return false;
            };
            if _w.state.owner == 0 {
                slot_.start.store(0, Ordering::Release);
                slot_.end.store(0, Ordering::Release);
            }
        }
        // (Told of and counted there.)
        return false;
    }
    let_go_locked(slot_, &mut w, gone);
    true
}

/// [`let_go`] with the lock held, nothing the card alone holds left.
fn let_go_locked(slot_: &Slot, w: &mut Write<'_>, gone: (usize, usize)) {
    let all = 0..w.state.bits.len() * 64;
    land_ahead(slot_, &w.state, all, true);
    if gone.0 < gone.1 {
        slot_.start.store(0, Ordering::Release);
        slot_.end.store(0, Ordering::Release);
    }
    *w.state = FREE;
    ACTIVE.fetch_sub(1, Ordering::AcqRel);
}

fn slot_index(slot: &Slot) -> usize {
    SLOTS_.iter().position(|s| std::ptr::eq(s, slot)).unwrap_or(0)
}

/// Copy `id` is dropped: its pages ahead are landed and its slot let go.
pub(crate) fn release(slot: usize, id: u64) {
    let_go(slot, id, (0, 0));
}

/// Copy `id` was read too much ([`MOST`]), or shares memory with another:
/// it lands as before from now on.
pub(crate) fn retire(slot: usize, id: u64, why: &'static str) {
    let (start, len) = {
        let r = SLOTS_[slot].read();
        (r.state.start, r.state.end - r.state.start)
    };
    if let_go(slot, id, (0, 0)) {
        COUNTS[TURNED_OFF].fetch_add(1, Ordering::Relaxed);
        tracing::info!(
            copy = id,
            at = format_args!("{start:#x}"),
            len = format_args!("{len:#x}"),
            most = MOST,
            why,
            "lazy landing off for a copy: it lands as before"
        );
    }
}

/// The title frees or unmaps `[at, at + len)` (no length: the whole
/// allocation at `at`): pages ahead in it are dropped, with no protection of
/// ours left on them, and copies there are lazy no more (those beside it
/// land their pages ahead first).
pub(crate) fn freed(at: usize, len: usize) {
    if !on() {
        return;
    }
    let end = if len != 0 {
        at.saturating_add(len)
    } else {
        let mut regions = REGIONS.lock().unwrap_or_else(|e| e.into_inner());
        let Some(i) = regions.iter().position(|r| r.start == at) else {
            return;
        };
        regions.swap_remove(i).end
    };
    if len != 0 {
        REGIONS.lock().unwrap_or_else(|e| e.into_inner()).retain(|r| r.end <= at || r.start >= end);
    }
    for (i, slot) in SLOTS_.iter().enumerate() {
        if !slot.meets(at, end) {
            continue;
        }
        let id = {
            let Some(w) = slot.write_unless_stuck() else {
                fetch::give_up(slot);
                continue;
            };
            if w.state.owner == 0 {
                // Let go before: its range, kept for faults taken before
                // that, is gone now.
                slot.start.store(0, Ordering::Release);
                slot.end.store(0, Ordering::Release);
                continue;
            }
            if w.state.end <= at || w.state.start >= end {
                continue;
            }
            w.state.owner
        };
        // (A slot let go meanwhile is left alone: `let_go` asks for the
        // same owner.)
        let_go(i, id, (at, end));
    }
}

/// Whether `at` is committed read-write memory now.
fn writable(at: usize) -> bool {
    use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEMORY_BASIC_INFORMATION, VirtualQuery};
    // SAFETY: plain data filled in by the query.
    let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: a valid out pointer of the right size.
    let n = unsafe { VirtualQuery(at as *const _, &mut info, size_of_val(&info)) };
    n != 0 && info.State == MEM_COMMIT && info.Protect == PAGE_READWRITE
}

fn install() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        ms();
        // SAFETY: the handler touches the slots, the protection of their
        // pages and their title memory (see the file).
        unsafe { windows_sys::Win32::System::Diagnostics::Debug::AddVectoredExceptionHandler(1, Some(on_fault)) };
    });
}

/// A fault on a page ahead: it is landed (see the file) and the access made
/// again.
unsafe extern "system" fn on_fault(info: *mut windows_sys::Win32::System::Diagnostics::Debug::EXCEPTION_POINTERS) -> i32 {
    use windows_sys::Win32::Foundation::{EXCEPTION_ACCESS_VIOLATION, NTSTATUS};
    use windows_sys::Win32::System::Diagnostics::Debug::{EXCEPTION_CONTINUE_EXECUTION, EXCEPTION_CONTINUE_SEARCH};
    // SAFETY: the system passes the exception being dispatched.
    let r = unsafe { &*(*info).ExceptionRecord };
    // (8: an instruction fetched; never a page ahead's business.)
    if r.ExceptionCode != EXCEPTION_ACCESS_VIOLATION as NTSTATUS || r.NumberParameters < 2 || r.ExceptionInformation[0] == 8 {
        return EXCEPTION_CONTINUE_SEARCH;
    }
    // (Not asked whether any copy is lazy now: one let go while this fault
    // was on its way has left its range for it, see `let_go`.)
    if INSIDE.get() != 0 {
        return EXCEPTION_CONTINUE_SEARCH;
    }
    let at = r.ExceptionInformation[1];
    for slot in &SLOTS_ {
        if !slot.meets(at, at + 1) {
            continue;
        }
        let Some(mut w) = slot.write_unless_stuck() else {
            fetch::give_up(slot);
            return EXCEPTION_CONTINUE_EXECUTION;
        };
        let s = &mut *w.state;
        let ahead = s.index(at / PAGE).filter(|&i| s.owner != 0 && (s.start..s.end).contains(&at) && s.is_ahead(i));
        let Some(i) = ahead else {
            // Landed by another thread meanwhile (or a read-only look that
            // came to nothing): the access goes again. Anything else is not
            // ours.
            return if writable(at) { EXCEPTION_CONTINUE_EXECUTION } else { EXCEPTION_CONTINUE_SEARCH };
        };
        COUNTS[FAULTS].fetch_add(1, Ordering::Relaxed);
        if s.is_card(i) {
            // The card's alone: fetched by the thread for it, which lets the
            // copy go (see [`fetch`]); waited for with no lock of ours held.
            let owner = s.owner;
            drop(w);
            fetch::now(slot_index(slot), owner);
            return EXCEPTION_CONTINUE_EXECUTION;
        }
        land_ahead(slot, s, i..i + 1, true);
        demanded(s, 1);
        return EXCEPTION_CONTINUE_EXECUTION;
    }
    EXCEPTION_CONTINUE_SEARCH
}

/// At most every 5 s, from the landing: what was left behind.
pub(crate) fn tell() {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    static FRAME: AtomicU64 = AtomicU64::new(0);
    let (now, next) = (ms(), NEXT.load(Ordering::Relaxed));
    if now < next || NEXT.compare_exchange(next, now + 5000, Ordering::Relaxed, Ordering::Relaxed).is_err() {
        return;
    }
    let frame = crate::frame::current();
    let frames = frame.saturating_sub(FRAME.swap(frame, Ordering::Relaxed)).max(1) as f64;
    if next == 0 {
        return;
    }
    let take = |i: usize| COUNTS[i].swap(0, Ordering::Relaxed) as f64 / frames;
    let (left, faults, demanded) = (take(LEFT), take(FAULTS), take(DEMANDED));
    let (unfetched, fetches) = (take(NOT_FETCHED), COUNTS[FETCHES].swap(0, Ordering::Relaxed));
    let refused: Vec<f64> = fetch::REFUSED.iter().map(|r| r.swap(0, Ordering::Relaxed) as f64 / frames).collect();
    let ahead: usize = SLOTS_.iter().map(|s| s.ahead.load(Ordering::Relaxed)).sum();
    let card: usize = SLOTS_.iter().map(|s| s.card.load(Ordering::Relaxed)).sum();
    let mb = |bytes: f64| bytes / (1 << 20) as f64;
    tracing::info!(
        "lazy landing (VICTORY_LAZY_LAND=1): {} copies lazy, {:.1} MB a frame landed into them alone (not into title memory), \
         {:.1} MB ahead now; per frame {:.1} faults on pages ahead, {:.1} pages landed on demand; {} copies turned off since the start; \
         {:.1} MB a frame not fetched at all, {:.1} MB the card's alone now, {} fetches on demand since the last line \
         (VICTORY_LAZY_FETCH={}); pages fetched all the same per frame: {:.0} the copy could leave none, {:.0} not whole in \
         the piece, {:.0} with title bytes the card may not have, {:.0} where title memory differed",
        ACTIVE.load(Ordering::Relaxed),
        mb(left),
        mb((ahead * PAGE) as f64),
        faults,
        demanded,
        COUNTS[TURNED_OFF].load(Ordering::Relaxed),
        mb(unfetched),
        mb((card * PAGE) as f64),
        fetches,
        u8::from(fetch::on()),
        refused[0],
        refused[1],
        refused[2],
        refused[3],
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parts_are_cut_around_pages_left_behind() {
        let parts = [(0, 100), (200, 9000), (9100, 12288)];
        assert_eq!(covered(&parts, 0, 4096), 100 + 3896);
        assert_eq!(covered(&parts, 4096, 8192), 4096);
        assert_eq!(covered(&parts, 8192, 12288), 808 + 3188);
        assert_eq!(without(&parts, &[(4096, 8192)]), vec![(0, 100), (200, 4096), (8192, 9000), (9100, 12288)]);
        assert_eq!(without(&parts, &[]), parts.to_vec());
        assert_eq!(without(&[(0, 8192)], &[(0, 4096), (4096, 8192)]), vec![]);
        assert_eq!(without(&[(16, 8188)], &[(4080, 8176)]), vec![(16, 4080), (8176, 8188)]);
    }

    #[test]
    fn runs_of_a_kind_are_found() {
        use Kind::*;
        let kinds = [New, New, Normal, New, Ahead, New, New, New];
        assert_eq!(runs_of(&kinds, New), vec![(0, 2), (3, 4), (5, 8)]);
        assert_eq!(runs_of(&kinds, Ahead), vec![(4, 5)]);
        assert_eq!(runs_of(&kinds, Dropped), vec![]);
    }

    /// More than [`MOST`] pages in one second turn a copy off; as many in
    /// seconds apart do not.
    #[test]
    fn a_copy_read_too_often_backs_off() {
        let mut window = (0, 0);
        for t in 0..MOST {
            assert!(!too_many(&mut window, 1, 1000 + t * 10));
        }
        assert!(too_many(&mut window, 1, 1999));
        let mut window = (0, 0);
        for second in 0..10 {
            for t in 0..MOST {
                assert!(!too_many(&mut window, 1, 5000 + second * 1000 + t));
            }
        }
        assert!(too_many(&mut (0, 0), MOST + 1, 7));
    }

    #[test]
    fn the_bits_of_a_range_are_its_pages() {
        let s = State {
            owner: 1,
            start: 0x10_0800,
            end: 0x20_0000,
            data: 0,
            first: 0x100,
            bits: (0..16).map(|_| AtomicU64::new(0)).collect(),
            cards: (0..16).map(|_| AtomicU64::new(0)).collect(),
            side: None,
            off: None,
            window: (0, 0),
        };
        assert_eq!(s.indices(0x10_0000, 0x10_1000), 0..1);
        assert_eq!(s.indices(0x10_0fff, 0x10_1001), 0..2);
        assert_eq!(s.indices(0, 0x1000), 0..0);
        assert_eq!(s.indices(0x1f_f000, 0x30_0000), 0xff..0x100);
        s.set(5);
        s.set(64);
        assert!(s.is_ahead(5) && s.is_ahead(64) && !s.is_ahead(6));
        s.clear(5);
        assert!(!s.is_ahead(5));
        assert_eq!(s.index(0xff), None);
        assert_eq!(s.index(0x100 + 1024), None);
    }

    /// Only copies inside a private block, long enough, and alone over their
    /// memory are lazy; the same copy gets its slot again; another copy over
    /// a lazy one's memory turns it off; a freed block takes its copies'
    /// slots away.
    #[test]
    fn which_copies_may_be_lazy() {
        use Lazy::{Never, NotNow, Slot};
        let base = 0x7a00_0000_0000usize;
        title_memory_private(base, 16 << 20);
        assert_eq!(slot_for(901, base + 4096, LEAST - 1, 0x1000, true), Never);
        assert_eq!(slot_for(901, base + 4096, LEAST, 0x1000, false), Never);
        assert_eq!(slot_for(901, base + (15 << 20), 2 << 20, 0x1000, true), Never, "out of the block");
        let Slot(one) = slot_for(901, base + 4096, 2 << 20, 0x1000, true) else { panic!("a slot") };
        assert_eq!(slot_for(901, base + 4096, 2 << 20, 0x1000, true), Slot(one));
        assert_eq!(slot_for(902, base + (1 << 20), 2 << 20, 0x1000, true), NotNow, "over the first");
        let Slot(two) = slot_for(903, base + (4 << 20), 2 << 20, 0x1000, true) else { panic!("beside it") };
        assert_ne!(one, two);
        assert!(lander(one, 901).is_some() && lander(one, 999).is_none());
        // A copy alive over the memory: not now, and lazy once it is gone.
        copy_made(904, base + (9 << 20), 4096);
        assert_eq!(slot_for(905, base + (8 << 20), 2 << 20, 0x1000, true), NotNow);
        copy_gone(904, base + (9 << 20));
        let Slot(three) = slot_for(905, base + (8 << 20), 2 << 20, 0x1000, true) else { panic!("alone now") };
        // Another copy made over a lazy one: it lands as before.
        copy_made(906, base + (9 << 20) + 100, 64);
        assert!(lander(three, 905).is_none());
        assert_eq!(slot_for(907, base + (8 << 20), 2 << 20, 0x1000, true), NotNow);
        copy_gone(906, base + (9 << 20) + 100);
        freed(base, 0);
        assert!(lander(one, 901).is_none() && lander(two, 903).is_none());
        assert_eq!(slot_for(908, base + 4096, 2 << 20, 0x1000, true), Never, "the block is gone");
    }
}
