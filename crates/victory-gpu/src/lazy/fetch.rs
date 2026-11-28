//! What shaders wrote to a lazy copy is not even fetched
//! (`VICTORY_LAZY_FETCH=1`, with `VICTORY_LAZY_LAND=1`; off by default).
//!
//! With lazy landing the CPU side of the lazy copy took what the card wrote,
//! and nothing on the CPU ever read it: the fetch of its flagged pieces (a
//! list and a wait, 5-6 ms a frame of the relay's landing) brought bytes
//! for nobody. Here the relay leaves out the pages of those pieces that may
//! stay behind ([`claim`]): they are ahead as with lazy landing, and also
//! "the card's alone" (`State::cards`): neither title memory nor the CPU
//! side holds what the card does. Everything else that reads the memory is
//! told they were written (`crate::land::Notes::ahead`), as with lazy
//! landing.
//!
//! A page may be the card's alone if it is ahead already (title memory has
//! not changed since, nor has the CPU side), or if it could be made so as a
//! lazy landing makes pages ahead (title memory holds what the CPU side
//! does, looked at read-only), and in either case no title byte the card
//! has not received lies in it: nothing of it is to go up (`dirty`) or went
//! up after the fetches merged so far (`sent`). Then the card's bytes there
//! are what the title would see: what went up of the CPU side, under what
//! shaders wrote since.
//!
//! # Nothing of it goes up
//!
//! The CPU side is stale there, and must never go over the card's bytes.
//! Every send of the CPU side goes through `crate::shadow::card_dirty`,
//! which leaves out pages the card alone holds ([`without_cards`]); and
//! nothing marks them to go up anyway: a refresh leaves out pages ahead, and
//! whatever else writes the CPU side there (title bytes under shader writes,
//! a title copy) reads or writes title memory first, which faults and
//! fetches them. The card's hashes of its pieces are the card's own
//! (made after each send and each compare, on the card), so the next
//! frame's flags are as before.
//!
//! # On demand
//!
//! Anything that touches such a page (the title's fault, our reads, the
//! kernel calls' hooks, a copy let go or turned off) has the whole copy's
//! pages the card alone holds come down at once ([`now`]), and the copy is
//! lazy no more: every page lands, the slot is let go, and later landings
//! fetch and merge as before. The probe saw no such touch in a whole run.
//!
//! The fetch is done by a thread of its own, never by the thread that asks:
//! - That thread holds no lock of ours while it waits ([`INSIDE`] is 0; a
//!   thread that holds a slot's lock never asks), and the fetching thread
//!   takes only the slot's lock (alone), whose shared holders (landing,
//!   refresh, claims) let it go without waiting for anything.
//! - The fetch runs on a copy queue of its own, with one copy in its list:
//!   it waits for no other queue, fence or submission, so the card finishes
//!   it whatever the title's queues are waiting for (a flight on the
//!   drawing queue may wait on a fence the faulting thread was to signal;
//!   a fetch behind it there would never come back).
//! - The fetching thread holds no driver call open but its own, and no lock
//!   the asking thread could hold: the asker may be inside our code (the
//!   submission's locks, a copy's `merging` or `before`), and the fetcher
//!   needs none of them. Its queue, list, fence, event and the buffer the
//!   bytes come down into are made beforehand, at the first claim, on the
//!   relay's thread.
//!
//! What it does not wait for: flights in the air that write the copy. A
//! piece one of them is at may come down torn, or with bytes of a flight
//! the title has not been told of; then that flight's landing (the copy
//! fetches as before by then) finds where its bytes differ from the CPU
//! side and merges those, and the title sees no less than it would have.
//! Waiting for them could mean waiting for the faulting thread itself.
//!
//! Copy drop: its pages come down before the CPU side goes (`Shadow`'s
//! drop). Memory freed: what the card alone holds there is dropped, nothing
//! can read it. Process exit: title memory ends with the process, nothing
//! needs it.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex, OnceLock};

use windows::Win32::Foundation::{HANDLE, WAIT_OBJECT_0};
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use windows::core::Interface;

use super::{COUNTS, INSIDE, Kind, PAGE, PIECE_PAGES, SLOTS, SLOTS_, Write, let_go_locked, take_pages};

/// See the file.
pub(crate) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        // (Only the relay's landing leaves pieces out; the tests ask for
        // it without one.)
        let asked = cfg!(test) || std::env::var_os("VICTORY_LAZY_FETCH").is_some_and(|v| v == "1") && crate::shadow::relay();
        asked && super::on() && !crate::host::upcheck::on()
    })
}

/// A lazy copy's card side, and the buffer its bytes come down into
/// (mapped at `at`), as long as the copy.
pub(super) struct Side {
    card: ID3D12Resource,
    readback: ID3D12Resource,
    at: usize,
}

// SAFETY: D3D12 objects are free-threaded; the mapping lives as long as the
// buffer.
unsafe impl Send for Side {}
unsafe impl Sync for Side {}

/// What the fetching thread fetches with.
struct Kit {
    queue: ID3D12CommandQueue,
    allocator: ID3D12CommandAllocator,
    list: ID3D12GraphicsCommandList,
    fence: ID3D12Fence,
    event: HANDLE,
    value: u64,
}

// SAFETY: D3D12 objects are free-threaded; the event is a handle.
unsafe impl Send for Kit {}

static KIT: Mutex<Option<Kit>> = Mutex::new(None);
/// Per slot: the copy whose pages are to come down (0: none).
static WANT: Mutex<[u64; SLOTS]> = Mutex::new([0; SLOTS]);
static WANTED: Condvar = Condvar::new();
static STARTED: AtomicBool = AtomicBool::new(false);

const NOT_FETCHED: usize = super::NOT_FETCHED;

/// Since the last line: pages of flagged pieces of lazy copies fetched all
/// the same, by why: the copy cannot leave any (not lazy now, no queue or
/// buffer to fetch with later), the page is not all in the piece or the
/// copy, it holds title bytes the card may not have, title memory differs
/// from the CPU side there.
pub(super) static REFUSED: [std::sync::atomic::AtomicU64; 4] = [const { std::sync::atomic::AtomicU64::new(0) }; 4];
const NO_WAY: usize = 0;
const EDGE: usize = 1;
const GOES_UP: usize = 2;
const DIFFERS: usize = 3;
const FETCHES: usize = super::FETCHES;

/// The fetching thread, its queue and list; whether there are.
fn kit() -> bool {
    static MADE: OnceLock<bool> = OnceLock::new();
    *MADE.get_or_init(|| {
        let Some(host) = crate::host::host() else {
            return false;
        };
        // SAFETY: plain object creation.
        let made = unsafe {
            (|| -> windows::core::Result<Kit> {
                let device = &host.device;
                let allocator: ID3D12CommandAllocator = device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_COPY)?;
                let list: ID3D12GraphicsCommandList = device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_COPY, &allocator, None)?;
                list.Close()?;
                let queue: ID3D12CommandQueue = device.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                    Type: D3D12_COMMAND_LIST_TYPE_COPY,
                    ..Default::default()
                })?;
                let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE)?;
                let event = CreateEventW(None, false, false, None)?;
                Ok(Kit { queue, allocator, list, fence, event, value: 0 })
            })()
        };
        let kit = match made {
            Ok(kit) => kit,
            Err(e) => {
                tracing::warn!(error = %e, "lazy fetch: no copy queue of its own; what shaders write is fetched as before");
                return false;
            }
        };
        *KIT.lock().unwrap_or_else(|e| e.into_inner()) = Some(kit);
        let started = match std::thread::Builder::new().name("victory-lazy-fetch".into()).spawn(worker) {
            Ok(thread) => {
                use std::os::windows::io::AsRawHandle;
                WORKER.store(thread.as_raw_handle() as usize, Ordering::Release);
                // (Kept, and its handle open, for good.)
                std::mem::forget(thread);
                true
            }
            Err(_) => false,
        };
        STARTED.store(started, Ordering::Release);
        started
    })
}

/// Of a flagged piece of lazy copy `id` (slot `slot`), title memory
/// `[title, title + len)` (within one 64 KiB block) whose CPU side is at
/// `held`: the pages that may be the card's alone become so (see the file),
/// and go into `claimed` (address, bytes); the rest is returned, to be
/// fetched and landed as before. `avoid`: title memory with bytes the card
/// may not have received. `card` is the copy's card side, `size` its bytes.
///
/// # Safety
/// `held` is the copy's CPU side at `title`, `len` bytes of it, which
/// nothing writes meanwhile (the caller holds the copy's `merging` lock).
#[allow(clippy::too_many_arguments)]
pub(crate) unsafe fn claim(
    slot: usize,
    id: u64,
    title: usize,
    len: usize,
    held: *const u8,
    avoid: &[(usize, usize)],
    card: &ID3D12Resource,
    size: usize,
    claimed: &mut Vec<(usize, usize)>,
) -> Vec<(usize, usize)> {
    let whole = vec![(title, title + len)];
    let refused = |why: usize, pages: usize| REFUSED[why].fetch_add(pages as u64, Ordering::Relaxed);
    if len == 0 || !on() || !kit() || !side(slot, id, card, size) {
        refused(NO_WAY, len.div_ceil(PAGE));
        return whole;
    }
    let first = title / PAGE;
    let count = (title + len - 1) / PAGE - first + 1;
    if count > PIECE_PAGES + 1 {
        return whole;
    }
    let slot_ = &SLOTS_[slot];
    let mut kinds = [Kind::Normal; PIECE_PAGES + 1];
    let kinds = &mut kinds[..count];
    let mut theirs = [false; PIECE_PAGES + 1];
    {
        let r = slot_.read();
        let s = &*r.state;
        if s.owner != id || s.off.is_some() {
            refused(NO_WAY, count);
            return whole;
        }
        for (k, kind) in kinds.iter_mut().enumerate() {
            let (a, b) = ((first + k) * PAGE, (first + k + 1) * PAGE);
            let Some(i) = s.index(first + k) else { continue };
            if a < title || b > title + len || a < s.start || b > s.end {
                refused(EDGE, 1);
                continue;
            }
            if avoid.iter().any(|&(x, y)| x < b && a < y) {
                refused(GOES_UP, 1);
                continue;
            }
            if s.is_card(i) {
                theirs[k] = true;
            } else if s.is_ahead(i) {
                // Ahead, the CPU side up to date: the card's alone from now.
                s.set_card(i);
                slot_.card.fetch_add(1, Ordering::Release);
                theirs[k] = true;
            } else {
                *kind = Kind::New;
            }
        }
        let asked = kinds.iter().filter(|&&k| k == Kind::New).count();
        // SAFETY: the caller's: `held` at the piece's pages.
        unsafe { take_pages(slot_, s, first, kinds, |k| held.add((first + k) * PAGE - title)) };
        refused(DIFFERS, asked - kinds.iter().filter(|&&k| k == Kind::New).count());
        for (k, &kind) in kinds.iter().enumerate() {
            if kind == Kind::New {
                s.set_card(first + k - s.first);
                slot_.card.fetch_add(1, Ordering::Release);
                theirs[k] = true;
            }
        }
    }
    let mut out = Vec::new();
    let mut rest = Vec::new();
    let mut at = title;
    for k in (0..count).filter(|&k| theirs[k]) {
        let (a, b) = ((first + k) * PAGE, (first + k + 1) * PAGE);
        if a > at {
            rest.push((at, a));
        }
        match out.last_mut() {
            Some((from, n)) if *from + *n == a => *n += PAGE,
            _ => out.push((a, PAGE)),
        }
        at = b;
    }
    if at < title + len {
        rest.push((at, title + len));
    }
    COUNTS[NOT_FETCHED].fetch_add(out.iter().map(|o| o.1 as u64).sum(), Ordering::Relaxed);
    claimed.extend(out);
    rest
}

/// Slot `slot` (copy `id`) has its card side and a buffer to fetch into.
fn side(slot: usize, id: u64, card: &ID3D12Resource, size: usize) -> bool {
    let slot_ = &SLOTS_[slot];
    {
        let r = slot_.read();
        if r.state.owner != id {
            return false;
        }
        if r.state.side.is_some() {
            return true;
        }
    }
    let Some((readback, at)) = crate::host::host().and_then(|h| h.shared_buffer(size.next_multiple_of(64 << 10) as u64)) else {
        return false;
    };
    let mut w = slot_.write();
    if w.state.owner != id {
        return false;
    }
    if w.state.side.is_none() {
        w.state.side = Some(Side { card: card.clone(), readback, at: at as usize });
    }
    true
}

/// Whether offsets `ranges` of copy `id` (slot `slot`, title memory from
/// `start`) meet a page the card alone holds. Those bytes of the CPU side are
/// stale, and nothing should ever have marked them to go up; if something
/// did, the caller has the copy's pages come down first ([`before_send`]),
/// and then sends them as they are: the card's own bytes again.
pub(crate) fn cards_in(slot: usize, id: u64, start: usize, ranges: &[(usize, usize)]) -> bool {
    let slot_ = &SLOTS_[slot];
    if slot_.card.load(Ordering::Acquire) == 0 {
        return false;
    }
    let r = slot_.read();
    let s = &*r.state;
    s.owner == id && ranges.iter().any(|&(from, to)| s.indices(start + from, start + to).any(|i| s.is_card(i)))
}

/// [`now`] for the copy whose bytes [`cards_in`] found marked to go up.
pub(crate) fn before_send(slot: usize, id: u64) {
    static SAID: std::sync::Once = std::sync::Once::new();
    SAID.call_once(|| tracing::error!(copy = id, "lazy fetch: bytes the card alone holds were to go up; fetched first"));
    now(slot, id);
}

/// The fetching thread's handle (0: none), to tell whether it still runs.
static WORKER: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Whether the fetching thread still runs (it does not once the process is
/// ending: `ExitProcess` ends every other thread first).
fn worker_alive() -> bool {
    let handle = WORKER.load(Ordering::Acquire);
    // SAFETY: the thread's handle, kept open for good (its `JoinHandle` is
    // forgotten).
    handle != 0 && unsafe { WaitForSingleObject(HANDLE(handle as *mut _), 0) } != WAIT_OBJECT_0
}

/// What copy `id` (slot `slot`) has the card alone hold comes down, all of
/// it lands, and the copy is lazy no more; returns when that is done (see
/// the file for why on another thread, and why waiting is safe). Not on a
/// thread holding a slot's lock: there it would wait for itself.
///
/// If the fetching thread is gone (the process is ending), what the card
/// alone holds cannot come down: the pages land with the CPU side's older
/// bytes, so that whatever touches them goes on and the process ends, and
/// that is said ([`abandon`]).
pub(super) fn now(slot: usize, id: u64) {
    if INSIDE.get() != 0 {
        static SAID: std::sync::Once = std::sync::Once::new();
        SAID.call_once(|| tracing::error!("lazy fetch: asked for with a lazy copy's lock held; not fetched"));
        return;
    }
    if !STARTED.load(Ordering::Acquire) {
        abandon(slot, id);
        return;
    }
    // Asked for; never waited for with a lock the fetching thread may hold
    // (the process may have ended it with that held).
    loop {
        if stuck() {
            abandon(slot, id);
            return;
        }
        match WANT.try_lock() {
            Ok(mut want) => {
                want[slot] = id;
                break;
            }
            Err(std::sync::TryLockError::Poisoned(e)) => {
                e.into_inner()[slot] = id;
                break;
            }
            Err(std::sync::TryLockError::WouldBlock) => std::thread::sleep(std::time::Duration::from_micros(100)),
        }
    }
    WANTED.notify_all();
    while SERVED[slot].load(Ordering::Acquire) != id {
        if stuck() {
            abandon(slot, id);
            return;
        }
        std::thread::sleep(std::time::Duration::from_micros(200));
    }
}

/// Per slot: the copy last served by the fetching thread.
static SERVED: [std::sync::atomic::AtomicU64; SLOTS] = [const { std::sync::atomic::AtomicU64::new(0) }; SLOTS];

/// Whether the fetching thread is gone (the process is ending: `ExitProcess`
/// ends every other thread before it runs anything else), so that any lock
/// it may have held is held for good: nothing waits for one then.
pub(super) fn stuck() -> bool {
    STARTED.load(Ordering::Acquire) && !worker_alive()
}

/// The fetching thread is gone with the lock of `slot` maybe held: every
/// page of its memory is made read-write as it is, title memory with older
/// bytes than the card's, so that what touches it goes on while the
/// process ends; said without a lock (`OutputDebugStringA`).
pub(super) fn give_up(slot: &super::Slot) {
    let (start, end) = (slot.start.load(Ordering::Acquire), slot.end.load(Ordering::Acquire));
    let (from, to) = (start.next_multiple_of(PAGE), end / PAGE * PAGE);
    if from < to {
        super::protect(from, to - from, windows_sys::Win32::System::Memory::PAGE_READWRITE);
    }
    // SAFETY: a string with its zero.
    unsafe {
        windows_sys::Win32::System::Diagnostics::Debug::OutputDebugStringA(
            c"victory: lazy fetch: the fetching thread is gone (the process ends?); title memory left with older bytes
".as_ptr().cast(),
        )
    };
}

/// [`now`] with no thread to fetch: see there.
fn abandon(slot: usize, id: u64) {
    let slot_ = &SLOTS_[slot];
    let Some(mut w) = slot_.write_unless_stuck() else {
        give_up(slot_);
        return;
    };
    if w.state.owner != id {
        return;
    }
    let mut lost = 0;
    for i in 0..w.state.cards.len() * 64 {
        if w.state.is_card(i) {
            w.state.clear_card(i);
            slot_.card.fetch_sub(1, Ordering::Release);
            lost += 1;
        }
    }
    let_go_locked(slot_, &mut w, (0, 0));
    drop(w);
    if lost > 0 {
        static SAID: std::sync::Once = std::sync::Once::new();
        SAID.call_once(|| tracing::error!(copy = id, lost, "lazy fetch: no thread to fetch with (the process ends?); landed with older bytes"));
    }
}

/// The fetching thread. Nothing it does between taking a slot's lock and
/// telling the asker it is done logs or allocates, and the only lock of
/// ours it takes is the slot's (the asker may be inside our logging, or the
/// allocator). It does enter the driver (its own list, queue and fence): an
/// asker that faulted inside a driver call holding a driver lock could make
/// it wait for that lock. Nothing of ours touches title memory from inside
/// a driver call, and the driver does not read it on its own (heaps opened
/// on title memory turn lazy landing off: `VICTORY_INPLACE`).
fn worker() {
    loop {
        let (slot, id) = {
            let mut want = WANT.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if let Some(slot) = want.iter().position(|&w| w != 0) {
                    break (slot, want[slot]);
                }
                want = WANTED.wait(want).unwrap_or_else(|e| e.into_inner());
            }
        };
        let done = match std::panic::catch_unwind(|| fetch(slot, id)) {
            Ok(done) => done,
            Err(_) => crate::host::fail(format_args!("lazy fetch: the fetching thread panicked")),
        };
        {
            let mut want = WANT.lock().unwrap_or_else(|e| e.into_inner());
            if want[slot] == id {
                want[slot] = 0;
            }
        }
        SERVED[slot].store(id, Ordering::Release);
        // Told only now, with the asker gone on.
        if let Some((start, len, pages)) = done {
            tracing::info!(
                copy = id,
                at = format_args!("{start:#x}"),
                len = format_args!("{len:#x}"),
                pages,
                "lazy fetch: what the card alone held of a copy came down on demand; it lands as before from now on"
            );
        }
    }
}

/// [`now`], on the fetching thread: the copy's title memory start and
/// bytes and the pages that came down, if it was let go.
fn fetch(slot: usize, id: u64) -> Option<(usize, usize, usize)> {
    let slot_ = &SLOTS_[slot];
    let mut w: Write<'_> = slot_.write();
    if w.state.owner != id {
        return None;
    }
    let (start, len) = (w.state.start, w.state.end - w.state.start);
    let bits = w.state.cards.len() * 64;
    let lo = (0..bits).find(|&i| w.state.is_card(i));
    let hi = (0..bits).rev().find(|&i| w.state.is_card(i));
    let mut pages = 0;
    if let (Some(lo), Some(hi), Some(side)) = (lo, hi, w.state.side.as_ref()) {
        let s = &*w.state;
        let (from, to) = ((s.first + lo) * PAGE - s.start, (s.first + hi + 1) * PAGE - s.start);
        let mut kit = KIT.lock().unwrap_or_else(|e| e.into_inner());
        let Some(kit) = kit.as_mut() else {
            crate::host::fail(format_args!("lazy fetch: no list to fetch what the card alone holds"));
        };
        kit.value += 1;
        let value = kit.value;
        // SAFETY: our own list, queue, fence and event, used by this thread
        // alone; the buffers live (the slot holds them); the offsets lie in
        // both (the copy's, rounded up to 64 KiB).
        let ran = unsafe {
            (|| -> windows::core::Result<bool> {
                kit.allocator.Reset()?;
                kit.list.Reset(&kit.allocator, None)?;
                kit.list.CopyBufferRegion(&side.readback, from as u64, &side.card, from as u64, (to - from) as u64);
                kit.list.Close()?;
                let list: ID3D12CommandList = kit.list.cast()?;
                kit.queue.ExecuteCommandLists(&[Some(list)]);
                kit.queue.Signal(&kit.fence, value)?;
                kit.fence.SetEventOnCompletion(value, kit.event)?;
                Ok(WaitForSingleObject(kit.event, 60_000) == WAIT_OBJECT_0)
            })()
        };
        match ran {
            Ok(true) => {}
            Ok(false) => crate::host::fail(format_args!("lazy fetch: the card did not bring what it alone holds in 60 s")),
            Err(e) => crate::host::fail(format_args!("lazy fetch: what the card alone holds could not be fetched ({e})")),
        }
        for i in lo..=hi {
            if !s.is_card(i) {
                continue;
            }
            let off = (s.first + i) * PAGE - s.start;
            // SAFETY: the fetched buffer and the CPU side, both the copy's
            // length from offset 0; nothing else writes this page of the CPU
            // side (the lock is held alone, and title memory is inaccessible).
            unsafe { std::ptr::copy_nonoverlapping((side.at + off) as *const u8, (s.data + off) as *mut u8, PAGE) };
            s.clear_card(i);
            slot_.card.fetch_sub(1, Ordering::Release);
            pages += 1;
        }
        COUNTS[FETCHES].fetch_add(1, Ordering::Relaxed);
    }
    // All of it in the CPU side now: lands, and the copy as before.
    let_go_locked(slot_, &mut w, (0, 0));
    drop(w);
    COUNTS[super::TURNED_OFF].fetch_add(1, Ordering::Relaxed);
    Some((start, len, pages))
}

/// Before the CPU side of title memory `[at, at + len)` is compared with
/// what the card holds (`Shadow::card_merge`): pages there the card alone
/// holds come down ([`now`]). Pages only ahead are left to fault in, as
/// with lazy landing alone.
pub(crate) fn before_compare(at: usize, len: usize) {
    let end = at.saturating_add(len);
    if len == 0 || INSIDE.get() != 0 {
        return;
    }
    for (i, slot) in SLOTS_.iter().enumerate() {
        if slot.card.load(Ordering::Acquire) == 0 || !slot.meets(at, end) {
            continue;
        }
        let owner = {
            let r = slot.read();
            let s = &*r.state;
            (s.owner != 0 && s.indices(at, end).any(|i| s.is_card(i))).then_some(s.owner)
        };
        if let Some(owner) = owner {
            now(i, owner);
        }
    }
}
