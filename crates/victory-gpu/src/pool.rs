//! Host memory for the textures the title fills, and for their staging
//! buffers, cut from blocks made once.
//!
//! Each such texture had an allocation of its own and its staging buffer
//! another. On an RX 7900 XTX an allocation takes about 310 microseconds
//! whatever its size, on one thread (`texture::allocation_costs`), and a
//! texture cut from a block 6: the pass that makes the textures shaders
//! pick by index (`draw.rs` `heap_textures`) got through 350-500 of the
//! 24,000 queued when the world loads in each of its 250 ms turns, some
//! forty seconds of a world without its textures.
//! `VICTORY_TEXTURE_POOL=0` makes every one an allocation of its own again.
//!
//! A piece given back is used again only two seconds later (nothing the card
//! was told before that is still running: Windows resets a card that takes
//! that long over one submission), and by then no list names it (the owners' rule, as for allocations of their own): a
//! texture's piece comes back when the last reference to the host texture
//! goes (an object of ours the texture holds says so), a staging buffer's
//! when the last list that recorded its copy is reset.

use std::collections::{BTreeMap, VecDeque};
use std::ffi::c_void;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};

use windows::Win32::Graphics::Direct3D12::*;
use windows::core::{GUID, HRESULT, IUnknown, Interface};

/// Default bytes of a block (staging and large-VRAM texture pools); pieces of
/// more than half of a block are not pooled (with blocks made ahead, [`ahead`]:
/// of more than one).
const BLOCK: u64 = 64 << 20;
/// Maximum piece size routed to the small-texture pool (`TEXTURES_SMALL`) so
/// persistent tiny textures (4–64 KiB) cannot pin large streaming texture
/// blocks open and prevent D3D12 heap reclamation on 8–12 GB GPUs.
const SMALL_TEXTURE_MAX: u64 = 64 << 10;
/// Blocks with nothing in them that are kept.
const SPARE: usize = 2;
/// The same while the card has room ([`room`]): 4 GiB of them on large cards.
const SPARE_KEPT: usize = 64;
/// On <= 12 GiB cards, keep fewer empty texture blocks so reclaimed VRAM goes
/// back to D3D12 promptly instead of sitting idle in the pool.
const SPARE_KEPT_TIGHT: usize = 2;
/// The same of blocks of staging buffers, which are the PC's memory: run
/// crash-1 held 5.2 GB of them.
const STAGING_KEPT: usize = 8;
/// How many are kept now.
static SPARES: AtomicUsize = AtomicUsize::new(SPARE);

/// Adaptive texture pool block sizes `(large, small)` from the adapter's local
/// VRAM budget (and optional `VICTORY_TEXTURE_BLOCK_MB` override). Smaller
/// blocks on <= 12 GiB GPUs give 4x–8x finer heap reclamation when textures are
/// evicted, keeping local VRAM under the WDDM budget instead of spilling over
/// PCIe into shared system memory.
fn resolve_texture_block_sizes(vram_budget: Option<u64>, env_mb: Option<u64>) -> (u64, u64) {
    const GIB: u64 = 1 << 30;
    const MIB: u64 = 1 << 20;
    if let Some(mb) = env_mb {
        let large = mb.clamp(8, 64) * MIB;
        let small = (large / 2).clamp(4 * MIB, 16 * MIB);
        return (large, small);
    }
    match vram_budget {
        Some(budget) if budget <= 12 * GIB => (16 * MIB, 8 * MIB),
        Some(budget) if budget < 20 * GIB => (32 * MIB, 16 * MIB),
        _ => (BLOCK, 16 * MIB),
    }
}

fn texture_block_sizes() -> (u64, u64) {
    static SIZES: std::sync::OnceLock<(u64, u64)> = std::sync::OnceLock::new();
    *SIZES.get_or_init(|| {
        let env_mb = std::env::var("VICTORY_TEXTURE_BLOCK_MB").ok().and_then(|v| v.trim().parse::<u64>().ok());
        let budget = crate::host::host().and_then(|h| h.video_memory()).map(|[b, ..]| b);
        let (large, small) = resolve_texture_block_sizes(budget, env_mb);
        tracing::info!(
            vram_budget_mb = budget.map(|b| b >> 20),
            large_block_mb = large >> 20,
            small_block_mb = small >> 20,
            "texture pool block sizes"
        );
        (large, small)
    })
}

/// Sets how many empty blocks stay, by the card's memory (budget and use):
/// [`SPARE_KEPT`] below 85 % ([`crate::host::keep_freed`]), else [`SPARE`].
/// Asked once a second.
pub(crate) fn room(memory: Option<[u64; 4]>) {
    const GIB: u64 = 1 << 30;
    let pressure = crate::residency::pressured();
    let tight = memory.is_some_and(|[budget, ..]| budget <= 12 * GIB);
    let mut limit = spares(memory, crate::host::keep_freed() && !pressure);
    if tight {
        let over_80 = memory.is_some_and(|[budget, used, ..]| u128::from(used) * 100 >= u128::from(budget) * 80);
        limit = if pressure || over_80 { 1 } else { limit.min(SPARE_KEPT_TIGHT) };
    }
    SPARES.store(limit, Ordering::Relaxed);
    let tick = now();
    // A full pool can become idle while another subsystem needs the VRAM.
    // A busy allocator observes the new limit on its next allocation or tick.
    if let Ok(mut pool) = TEXTURES.try_lock() {
        pool.reclaim(tick, limit, true);
    }
    if let Ok(mut pool) = TEXTURES_SMALL.try_lock() {
        pool.reclaim(tick, limit, true);
    }
    if let Ok(mut pool) = STAGING.try_lock() {
        let staging_limit = if crate::residency::critical_commit() {
            0
        } else if pressure {
            1
        } else {
            limit
        };
        pool.reclaim(tick, staging_limit, true);
    }
    if stats_on() {
        static ASKED: AtomicU64 = AtomicU64::new(0);
        if ASKED.fetch_add(1, Ordering::Relaxed).is_multiple_of(5) {
            stats();
        }
    }
}

fn spares(memory: Option<[u64; 4]>, keep: bool) -> usize {
    match memory {
        Some([budget, used, ..]) if keep && u128::from(used) * 100 < u128::from(budget) * 85 => SPARE_KEPT,
        _ => SPARE,
    }
}

/// Milliseconds until a piece given back is used again. (It was three
/// frames, a tenth of a second while the title shows a loading screen at 30
/// a second, with up to 18 submissions in the air.)
const REST: u64 = 2500;

fn now() -> u64 {
    crate::host::now_ms()
}

pub(crate) fn on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_TEXTURE_POOL").is_none_or(|v| v != "0"))
}

/// Whether new texture pool blocks are gated against the card's real VRAM
/// budget (`VICTORY_POOL_GATE=0`: grow unconditionally as before).
pub(crate) fn gate() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_POOL_GATE").is_none_or(|v| v != "0"))
}

/// Configured large texture pool block size (`16/32/64 MiB`).
pub(crate) fn large_block_size() -> u64 {
    texture_block_sizes().0
}

/// Since the start: texture blocks made, not made because the gate was closed,
/// and made past the gate for non-waitable textures.
pub(crate) static BLOCKS: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];
const MADE: usize = 0;
const NOT_MADE: usize = 1;
const PAST: usize = 2;

static FULL: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub(crate) fn full() -> bool {
    gate() && FULL.load(Ordering::Relaxed)
}

pub(crate) fn note_full(is_full: bool) {
    FULL.store(is_full, Ordering::Relaxed);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Grow {
    Yes,
    Must,
    No,
}

fn smaller(known: Option<(u64, u64)>, len: u64, align: u64) -> (u64, u64) {
    match known {
        Some((l, a)) if l <= len && a <= align => (l, a),
        _ => (len, align),
    }
}

fn may_grow(block_size: u64) -> bool {
    if !gate() {
        return true;
    }
    static LAST: AtomicU64 = AtomicU64::new(0);
    let tenth = (now() / 100) + 1;
    let seen = LAST.load(Ordering::Relaxed);
    if seen >> 1 == tenth {
        return seen & 1 != 0;
    }
    let ok = crate::resource::block_room(block_size, crate::host::host().and_then(|h| h.video_memory()));
    LAST.store((tenth << 1) | u64::from(ok), Ordering::Relaxed);
    ok
}

thread_local! {
    /// Whether the current call may defer instead of growing a new texture block:
    /// `0` = must not wait, `1` = may wait, `2` = actually waited (no fit).
    static WAITING: std::cell::Cell<u8> = const { std::cell::Cell::new(0) };
    /// Tag `((small_pool as u32) << 31) | (block as u32)` of the last pooled
    /// texture created on this thread (`u32::MAX` if none).
    static LAST_BLOCK_TAG: std::cell::Cell<u32> = const { std::cell::Cell::new(u32::MAX) };
}

pub(crate) fn clear_last_block_tag() {
    LAST_BLOCK_TAG.set(u32::MAX);
}

pub(crate) fn take_last_block_tag() -> u32 {
    LAST_BLOCK_TAG.replace(u32::MAX)
}

/// Runs `f` allowing texture pool allocation to defer instead of creating a new
/// block when the gate is closed. Returns `(result, waited)`.
pub(crate) fn waiting<T>(f: impl FnOnce() -> T) -> (T, bool) {
    let prev = WAITING.replace(1);
    let out = f();
    let waited = WAITING.replace(prev) == 2;
    (out, waited)
}

/// Whether the most recent texture allocation on this thread deferred because
/// the pool gate was closed (so the caller must not fall back to committed
/// allocation or permanently mark the resource refused).
pub(crate) fn waits() -> bool {
    WAITING.get() == 2
}

/// Returns per-block occupancy tiers `(large_pool, small_pool)` for block-aware
/// idle eviction: `0` = `<25%` full, `1` = `25–50%` full, `2` = `>=50%` full.
pub(crate) fn block_occupancy_tiers() -> (Vec<u8>, Vec<u8>) {
    fn tiers<B>(pool: &Pool<B>) -> Vec<u8> {
        let bs = pool.block_size.max(1);
        pool.blocks
            .iter()
            .map(|b| match b {
                None => 2,
                Some(b) => {
                    let used = bs.saturating_sub(b.free_bytes);
                    if used * 4 < bs {
                        0
                    } else if used * 2 < bs {
                        1
                    } else {
                        2
                    }
                }
            })
            .collect()
    }
    let large = tiers(&lock(&TEXTURES));
    let small = tiers(&lock(&TEXTURES_SMALL));
    (large, small)
}

/// How many blocks of textures are made ahead, so that one has been there
/// for a while when its first piece is taken (`VICTORY_RIPE_BLOCKS`, 12;
/// 0: none, and new blocks are used at once, as before).
///
/// A page fault of lists already on the card, in a texture made the same
/// tenth of a second as the first piece of a block made for it, lost the
/// device in runs n08 and n11 (2026-11-25): the title gives a slot that
/// those lists read by index a new texture. Why the card does not have the
/// new block's addresses yet is not known (n11 waited for `MakeResident`;
/// `indirect::tests::new_blocks_under_readers` never loses it). A block that
/// every submission begun before its making has left behind ([`Ripe`]) has
/// no such lists: pieces are cut from those first.
fn ahead() -> usize {
    static AHEAD: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *AHEAD.get_or_init(|| std::env::var("VICTORY_RIPE_BLOCKS").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(12))
}

/// Submissions begun and finished ([`crate::host::submissions`]), and how
/// many blocks to make ahead (0: every block is ripe at once).
#[derive(Clone, Copy)]
struct Ripe {
    started: u64,
    finished: u64,
    ahead: usize,
    grow: Grow,
}

impl Ripe {
    const ALL: Ripe = Ripe { started: 0, finished: 0, ahead: 0, grow: Grow::Yes };

    fn now_for(block_size: u64) -> Ripe {
        let (started, finished) = crate::host::submissions();
        let grow = if may_grow(block_size) {
            Grow::Yes
        } else if WAITING.get() != 0 {
            Grow::No
        } else {
            Grow::Must
        };
        // Not more than are kept ([`room`]): they would go and be made again.
        Ripe { started, finished, ahead: ahead().min(SPARES.load(Ordering::Relaxed)), grow }
    }

    fn is<B>(self, block: &Block<B>) -> bool {
        self.ahead == 0 || block.made <= self.finished
    }
}

/// Pieces cut from blocks that were not ripe, for want of a ripe one.
static UNRIPE: AtomicU64 = AtomicU64::new(0);

/// The free ranges of a block: start and length, never two that touch.
struct Ranges(BTreeMap<u64, u64>);

impl Ranges {
    fn new(size: u64) -> Ranges {
        Ranges(BTreeMap::from([(0, size)]))
    }

    /// Whether any free range holds `len` bytes at a multiple of `align`.
    fn can_fit(&self, len: u64, align: u64) -> bool {
        self.0.iter().any(|(&start, &size)| start.next_multiple_of(align) + len <= start + size)
    }

    /// The lowest place for `len` bytes at a multiple of `align`.
    fn take(&mut self, len: u64, align: u64) -> Option<u64> {
        let (start, size, at) = self.0.iter().find_map(|(&start, &size)| {
            let at = start.next_multiple_of(align);
            (at + len <= start + size).then_some((start, size, at))
        })?;
        self.0.remove(&start);
        if at > start {
            self.0.insert(start, at - start);
        }
        if at + len < start + size {
            self.0.insert(at + len, start + size - at - len);
        }
        Some(at)
    }

    fn give(&mut self, mut start: u64, mut len: u64) {
        if let Some((&before, &size)) = self.0.range(..start).next_back()
            && before + size == start
        {
            self.0.remove(&before);
            (start, len) = (before, len + size);
        }
        if let Some(size) = self.0.remove(&(start + len)) {
            len += size;
        }
        self.0.insert(start, len);
    }

    fn whole(&self, size: u64) -> bool {
        self.0.get(&0) == Some(&size)
    }
}

/// A part of a block.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Piece {
    block: usize,
    start: u64,
    len: u64,
    small_pool: bool,
}

struct Block<B> {
    memory: B,
    free: Ranges,
    /// Sum of free range lengths in `free` (excluding resting pieces), for O(1)
    /// fullest-block-first packing.
    free_bytes: u64,
    /// Smallest `(len, align)` known not to fit in any unbroken free range of
    /// this block; cleared whenever a piece finishes resting into `free`.
    no_fit: Option<(u64, u64)>,
    /// The end of the highest piece ever taken: above it the memory is as
    /// it was made (zeros).
    used_to: u64,
    /// The newest submission begun when it was made ([`Ripe`]).
    made: u64,
    /// When that was (ms).
    #[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
    since: u64,
}

struct Pool<B> {
    /// `None`: a block let go, its place to be used again.
    blocks: Vec<Option<Block<B>>>,
    /// Pieces given back, and when each may be used again.
    resting: VecDeque<(u64, Piece)>,
    /// The empty blocks it was last told to keep, and the most it keeps.
    spare: usize,
    most: usize,
    /// Bytes per block in this pool.
    block_size: u64,
    /// Whether this pool is `TEXTURES_SMALL` (tagged on returned `Piece`s).
    small_pool: bool,
    /// Smallest `(len, align)` known not to fit in ANY existing block while
    /// growth is gated; cleared on `add()` or when any piece finishes resting.
    no_fit: Option<(u64, u64)>,
    retry_growth_at: u64,
}

impl<B: Clone> Pool<B> {
    const fn new(most: usize) -> Pool<B> {
        Pool {
            blocks: Vec::new(),
            resting: VecDeque::new(),
            spare: 0,
            most,
            block_size: BLOCK,
            small_pool: false,
            no_fit: None,
            retry_growth_at: 0,
        }
    }

    const fn new_small(most: usize) -> Pool<B> {
        Pool {
            blocks: Vec::new(),
            resting: VecDeque::new(),
            spare: 0,
            most,
            block_size: 16 << 20,
            small_pool: true,
            no_fit: None,
            retry_growth_at: 0,
        }
    }

    /// Sets `block_size` before the first block is allocated.
    fn configure_block_size(&mut self, block_size: u64) {
        if self.blocks.is_empty() && block_size > 0 {
            self.block_size = block_size;
        }
    }

    /// A piece of `len` bytes and the memory it lies in, and whether that
    /// part was ever used before; `make` makes a block when none has room.
    fn take(&mut self, len: u64, align: u64, now: u64, make: impl FnMut() -> Option<B>) -> Option<(Piece, B, bool)> {
        self.take_ripe(len, align, now, Ripe::ALL, make)
    }

    /// The same from a block that is ripe, if one has room; `make` makes one
    /// ahead too, when few are empty. Prefers the fullest non-empty ripe block
    /// that fits `(len, align)` so lightly-used blocks drain to empty and return
    /// their D3D12 heap to the OS.
    fn take_ripe(
        &mut self,
        len: u64,
        align: u64,
        now: u64,
        ripe: Ripe,
        mut make: impl FnMut() -> Option<B>,
    ) -> Option<(Piece, B, bool)> {
        let bs = self.block_size;
        // With blocks made ahead or when growth is gated, allow pieces up to `bs`
        // so large textures do not bypass the gate into committed allocations.
        if len == 0 || len > if ripe.ahead > 0 || ripe.grow == Grow::No { bs } else { bs / 2 } {
            return None;
        }
        self.rested(now);
        if ripe.grow == Grow::No
            && let Some((nl, na)) = self.no_fit
            && len >= nl
            && align >= na
        {
            if WAITING.get() == 1 {
                WAITING.set(2);
            }
            BLOCKS[NOT_MADE].fetch_add(1, Ordering::Relaxed);
            return None;
        }
        // Pick the fullest non-empty ripe block that can fit `(len, align)`,
        // falling back to the first empty ripe block if none of the active
        // blocks has room.
        let mut best_active: Option<(u64, usize)> = None;
        let mut first_empty: Option<usize> = None;
        for (i, block) in self.blocks.iter_mut().enumerate() {
            let Some(block) = block else { continue };
            if !ripe.is(block) || block.free_bytes < len {
                continue;
            }
            if let Some((nl, na)) = block.no_fit
                && len >= nl
                && align >= na
            {
                continue;
            }
            if block.free.whole(bs) {
                if first_empty.is_none() && block.free.can_fit(len, align) {
                    first_empty = Some(i);
                }
                continue;
            }
            if best_active.is_none_or(|(best_free, _)| block.free_bytes < best_free) {
                if block.free.can_fit(len, align) {
                    best_active = Some((block.free_bytes, i));
                } else {
                    block.no_fit = Some(smaller(block.no_fit, len, align));
                }
            }
        }
        let mut found = best_active.map(|(_, i)| i).or(first_empty).and_then(|i| {
            let block = self.blocks[i].as_mut()?;
            let start = block.free.take(len, align)?;
            block.free_bytes -= len;
            Some((i, start))
        });
        if found.is_none() && ripe.ahead > 0 {
            // The one that has been there the longest.
            let mut unripe: Vec<(u64, usize)> =
                self.blocks.iter().enumerate().filter_map(|(i, b)| Some((b.as_ref()?.made, i))).collect();
            unripe.sort_unstable();
            found = unripe.into_iter().find_map(|(_, i)| {
                let block = self.blocks[i].as_mut()?;
                let start = block.free.take(len, align)?;
                block.free_bytes -= len;
                Some((i, start))
            });
        }
        // A failed block must not trigger another driver call for each small
        // texture. Existing free ranges remain usable during backoff.
        let (i, start) = match found {
            Some(found) => found,
            None => {
                if ripe.grow == Grow::No {
                    self.no_fit = Some(smaller(self.no_fit, len, align));
                    if WAITING.get() == 1 {
                        WAITING.set(2);
                    }
                    BLOCKS[NOT_MADE].fetch_add(1, Ordering::Relaxed);
                    return None;
                }
                let memory = self.grow(now, &mut make)?;
                BLOCKS[MADE].fetch_add(1, Ordering::Relaxed);
                if ripe.grow == Grow::Must {
                    BLOCKS[PAST].fetch_add(1, Ordering::Relaxed);
                }
                let i = self.add(memory, ripe.started);
                let block = self.blocks[i].as_mut()?;
                let start = block.free.take(len, align)?;
                block.free_bytes -= len;
                (i, start)
            }
        };
        if ripe.ahead > 0 {
            if !ripe.is(self.blocks[i].as_ref()?) {
                let n = UNRIPE.fetch_add(1, Ordering::Relaxed) + 1;
                if n.is_power_of_two() {
                    tracing::info!("textures cut from blocks made while lists ran that still run: {n}");
                }
            }
            if ripe.grow == Grow::Yes {
                let empty = self.blocks.iter().flatten().filter(|b| b.free.whole(bs)).count();
                if empty < ripe.ahead
                    && let Some(memory) = self.grow(now, &mut make)
                {
                    BLOCKS[MADE].fetch_add(1, Ordering::Relaxed);
                    self.add(memory, ripe.started);
                }
            }
        }
        let block = self.blocks[i].as_mut()?;
        let again = start < block.used_to;
        block.used_to = block.used_to.max(start + len);
        Some((Piece { block: i, start, len, small_pool: self.small_pool }, block.memory.clone(), again))
    }

    fn grow(&mut self, now: u64, make: &mut impl FnMut() -> Option<B>) -> Option<B> {
        if now < self.retry_growth_at {
            return None;
        }
        let block = make();
        if block.is_none() {
            self.retry_growth_at = now.saturating_add(500);
        }
        block
    }

    fn add(&mut self, memory: B, made: u64) -> usize {
        let bs = self.block_size;
        let i = match self.blocks.iter().position(Option::is_none) {
            Some(i) => i,
            None => {
                self.blocks.push(None);
                self.blocks.len() - 1
            }
        };
        self.blocks[i] = Some(Block {
            memory,
            free: Ranges::new(bs),
            free_bytes: bs,
            no_fit: None,
            used_to: 0,
            made,
            since: crate::host::now_ms(),
        });
        self.no_fit = None;
        i
    }

    fn give(&mut self, piece: Piece, now: u64) {
        self.resting.push_back((now + REST, piece));
    }

    /// Makes the pieces that rested long enough free, and lets go of empty
    /// blocks past [`SPARE`].
    fn rested(&mut self, now: u64) {
        self.reclaim(now, SPARES.load(Ordering::Relaxed), false);
    }

    fn reclaim(&mut self, now: u64, limit: usize, sweep: bool) {
        let bs = self.block_size;
        let mut any = false;
        while let Some(&(ready, piece)) = self.resting.front()
            && ready <= now
        {
            self.resting.pop_front();
            if let Some(block) = self.blocks[piece.block].as_mut() {
                block.free.give(piece.start, piece.len);
                block.free_bytes += piece.len;
                block.no_fit = None;
                self.no_fit = None;
                any |= block.free.whole(bs);
            }
        }
        // (Without a piece given back too, once there is less room.)
        let most = limit.min(self.most);
        let previous = std::mem::replace(&mut self.spare, most);
        if sweep || any || most < previous {
            let mut spare = 0;
            for block in &mut self.blocks {
                if block.as_ref().is_some_and(|b| b.free.whole(bs)) {
                    spare += 1;
                    if spare > most {
                        *block = None;
                    }
                }
            }
        }
    }

    fn blocks(&self) -> usize {
        self.blocks.iter().flatten().count()
    }

    fn allocated_bytes(&self) -> u64 {
        self.blocks() as u64 * self.block_size
    }

    /// What the blocks hold now, for [`stats`].
    fn census(&self) -> Census {
        let bs = self.block_size;
        let mut c = Census::default();
        for block in self.blocks.iter().flatten() {
            c.blocks += 1;
            c.bytes += bs;
            c.empty += u64::from(block.free.whole(bs));
            let mut free = 0;
            for &len in block.free.0.values() {
                free += len;
                c.ranges += 1;
                c.largest = c.largest.max(len);
                if len >= 1 << 20 {
                    c.wide += len;
                }
            }
            c.free += free;
            // (Pieces that rest count as taken: they are not free yet.)
            c.full[((bs - free) * 4 / bs).min(3) as usize] += 1;
        }
        c.resting = self.resting.iter().map(|(_, piece)| piece.len).sum();
        c
    }
}

/// A pool's blocks at one moment: how many there are and how many of them
/// are empty; the bytes free in them now, in how many ranges, the largest of
/// those, and the bytes in ranges of 1 MiB and more; the bytes of pieces
/// given back that rest; and the blocks by how full they are, in quarters.
#[derive(Default)]
struct Census {
    blocks: u64,
    bytes: u64,
    empty: u64,
    free: u64,
    ranges: u64,
    largest: u64,
    wide: u64,
    resting: u64,
    full: [u64; 4],
}

impl Census {
    fn add(&mut self, other: &Census) {
        self.blocks += other.blocks;
        self.bytes += other.bytes;
        self.empty += other.empty;
        self.free += other.free;
        self.ranges += other.ranges;
        self.largest = self.largest.max(other.largest);
        self.wide += other.wide;
        self.resting += other.resting;
        for i in 0..4 {
            self.full[i] += other.full[i];
        }
    }
}

/// A mapped upload buffer's memory.
#[derive(Clone)]
struct Upload(ID3D12Resource, *mut u8);
// SAFETY: the mapping is written by the owners of its pieces, each its own.
unsafe impl Send for Upload {}

static TEXTURES: Mutex<Pool<ID3D12Heap>> = Mutex::new(Pool::new(SPARE_KEPT));
static TEXTURES_SMALL: Mutex<Pool<ID3D12Heap>> = Mutex::new(Pool::new_small(SPARE_KEPT));
static STAGING: Mutex<Pool<Upload>> = Mutex::new(Pool::new(STAGING_KEPT));

fn lock<T>(m: &'static Mutex<T>) -> std::sync::MutexGuard<'static, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Bytes of the pieces textures hold now.
static HELD: AtomicU64 = AtomicU64::new(0);

/// Bytes of the texture blocks no texture holds: the card's memory in use
/// by us that new textures take first.
pub(crate) fn texture_room() -> u64 {
    let total = lock(&TEXTURES).allocated_bytes() + lock(&TEXTURES_SMALL).allocated_bytes();
    total.saturating_sub(HELD.load(Ordering::Relaxed))
}

/// For the memory line: blocks of textures and of staging buffers, in MiB.
#[cfg(feature = "diagnostics")]
pub(crate) fn memory() -> [u64; 2] {
    let tex = (lock(&TEXTURES).allocated_bytes() + lock(&TEXTURES_SMALL).allocated_bytes()) >> 20;
    let stg = lock(&STAGING).allocated_bytes() >> 20;
    [tex, stg]
}

/// Whether the texture blocks are counted in the log every five seconds
/// (`VICTORY_POOL_STATS=1`; off by default): how full the blocks are, how
/// their free bytes lie, the textures by the size of their pieces, and what
/// the small ones would hold at multiples of 4 KiB ([`small_placement`]),
/// which costs one more question of the host for each texture made.
///
/// What it showed on an RTX 4070 Laptop (8 GiB), Series S profile,
/// 2026-11-27, five minutes into a run with `VICTORY_POOL_SMALL=0`: 57
/// blocks (3,648 MB) for 2,387 MB of textures, 1,260 MB of them free in 1,655
/// ranges, 25 blocks less than half full and none empty; 13,363 of 15,836
/// textures in pieces of 64 KiB, and 13,748 that would hold 222 MB at
/// multiples of 4 KiB where they held 907 MB.
fn stats_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_POOL_STATS").is_some_and(|v| v == "1"))
}

/// The live textures by their piece's bytes (64 KiB and less, to 256 KiB, to
/// 1 MiB, to 4 MiB, more): how many, and the bytes.
static LIVE: [[AtomicU64; 2]; 5] = [const { [const { AtomicU64::new(0) }; 2] }; 5];
/// The live textures that could lie at multiples of 4 KiB and do not: how
/// many, the bytes their pieces hold, and the bytes they would hold there.
static SMALLER: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

fn class(len: u64) -> usize {
    match len {
        0..=0x1_0000 => 0,
        0x1_0001..=0x4_0000 => 1,
        0x4_0001..=0x10_0000 => 2,
        0x10_0001..=0x40_0000 => 3,
        _ => 4,
    }
}

/// A texture took `piece` (`made`) or gave it back; `small`: the bytes it
/// would hold at multiples of 4 KiB, 0 if it could not lie there or was not
/// asked ([`stats_on`]).
fn counted(piece: Piece, small: u64, made: bool) {
    let step = |counter: &AtomicU64, by: u64| {
        if made {
            counter.fetch_add(by, Ordering::Relaxed);
        } else {
            counter.fetch_sub(by, Ordering::Relaxed);
        }
    };
    let live = &LIVE[class(piece.len)];
    step(&live[0], 1);
    step(&live[1], piece.len);
    if small != 0 {
        step(&SMALLER[0], 1);
        step(&SMALLER[1], piece.len);
        step(&SMALLER[2], small);
    }
}

/// The log's line of [`stats_on`].
fn stats() {
    let mut c = lock(&TEXTURES).census();
    let cs = lock(&TEXTURES_SMALL).census();
    c.add(&cs);
    let live: [[u64; 2]; 5] = std::array::from_fn(|i| std::array::from_fn(|j| LIVE[i][j].load(Ordering::Relaxed)));
    let smaller: [u64; 3] = std::array::from_fn(|i| SMALLER[i].load(Ordering::Relaxed));
    let mb = |bytes: u64| bytes >> 20;
    tracing::info!(
        "texture blocks (VICTORY_POOL_STATS=1): {} of them ({} MB; {} small blocks {} MB), {} MB held by {} textures, {} MB free now in {} ranges (the largest \
         {} KB; {} MB of it in ranges of 1 MiB and more), {} MB resting, {} blocks empty; blocks by how full: {} under a quarter, {} \
         under a half, {} under three quarters, {} above; textures by their piece: {} of 64 KiB ({} MB), {} to 256 KiB ({} MB), {} to \
         1 MiB ({} MB), {} to 4 MiB ({} MB), {} larger ({} MB); {} of them could lie at multiples of 4 KiB and would hold {} MB where \
         they hold {} MB",
        c.blocks,
        mb(c.bytes),
        cs.blocks,
        mb(cs.bytes),
        mb(HELD.load(Ordering::Relaxed)),
        live.iter().map(|l| l[0]).sum::<u64>(),
        mb(c.free),
        c.ranges,
        c.largest >> 10,
        mb(c.wide),
        mb(c.resting),
        c.empty,
        c.full[0],
        c.full[1],
        c.full[2],
        c.full[3],
        live[0][0],
        mb(live[0][1]),
        live[1][0],
        mb(live[1][1]),
        live[2][0],
        mb(live[2][1]),
        live[3][0],
        mb(live[3][1]),
        live[4][0],
        mb(live[4][1]),
        smaller[0],
        mb(smaller[2]),
        mb(smaller[1]),
    );
}

/// Part of a block of mapped upload memory, back in the pool when dropped.
pub(crate) struct StagingPiece(Piece);

impl Drop for StagingPiece {
    fn drop(&mut self) {
        lock(&STAGING).give(self.0, now());
    }
}

/// `bytes` of upload memory, all zeros: the buffer it lies in, where in
/// that buffer, and its mapping. `None`: not pooled.
pub(crate) fn staging(host: &crate::host::Host, bytes: u64) -> Option<(StagingPiece, ID3D12Resource, u64, *mut u8)> {
    if !on() {
        return None;
    }
    // Copies from a buffer begin at multiples of 512.
    let bytes = bytes.next_multiple_of(512);
    let (piece, memory, again) = lock(&STAGING).take(bytes, 512, now(), || {
        // Only gate speculative bindless prefetch on staging-pool growth
        // headroom; table-bound textures and decoration bakes are sampled
        // immediately and would otherwise read uninitialized/reused VRAM.
        let speculative = crate::texture::PICKING.get().is_some() && !crate::texture::BAKING.get();
        if speculative && !crate::residency::allow_staging_growth(false) {
            return None;
        }
        let (buffer, data) = host.upload_buffer(BLOCK)?;
        crate::host::name(&buffer, || "staging of textures (a block)".into());
        Some(Upload(buffer, data))
    })?;
    let owned = StagingPiece(piece);
    // SAFETY: the piece lies in the block's mapping.
    let data = unsafe { memory.1.add(piece.start as usize) };
    if again {
        // What is not detiled into it (an unmapped texture) uploads zeros,
        // as from a buffer of its own.
        // SAFETY: the piece is ours alone.
        unsafe { std::ptr::write_bytes(data, 0, bytes as usize) };
    }
    Some((owned, memory.0, piece.start, data))
}

/// An object the host texture holds and releases when it goes: its piece
/// is free then.
#[repr(C)]
struct Reclaim {
    methods: &'static [*const (); 3],
    references: AtomicU32,
    piece: Piece,
    /// What [`counted`] was told of it.
    small: u64,
}

struct Methods([*const (); 3]);
// SAFETY: function addresses only.
unsafe impl Sync for Methods {}

static RECLAIM: Methods = Methods([query as *const (), add_ref as *const (), release as *const ()]);

unsafe extern "system" fn query(this: *mut c_void, iid: *const GUID, out: *mut *mut c_void) -> HRESULT {
    const E_NOINTERFACE: HRESULT = HRESULT(0x8000_4002_u32 as i32);
    // SAFETY: COM's arguments.
    unsafe {
        if out.is_null() {
            return HRESULT(0x8000_4003_u32 as i32);
        }
        if iid.as_ref().is_some_and(|iid| *iid == IUnknown::IID) {
            add_ref(this);
            *out = this;
            return HRESULT(0);
        }
        *out = std::ptr::null_mut();
    }
    E_NOINTERFACE
}

unsafe extern "system" fn add_ref(this: *mut c_void) -> u32 {
    // SAFETY: one of ours, alive while a reference to it is.
    unsafe { (*this.cast::<Reclaim>()).references.fetch_add(1, Ordering::Relaxed) + 1 }
}

unsafe extern "system" fn release(this: *mut c_void) -> u32 {
    // SAFETY: as above; the last reference frees the box it was made as.
    unsafe {
        let left = (*this.cast::<Reclaim>()).references.fetch_sub(1, Ordering::AcqRel) - 1;
        if left == 0 {
            let gone = Box::from_raw(this.cast::<Reclaim>());
            HELD.fetch_sub(gone.piece.len, Ordering::Relaxed);
            counted(gone.piece, gone.small, false);
            let target = if gone.piece.small_pool { &TEXTURES_SMALL } else { &TEXTURES };
            lock(target).give(gone.piece, now());
        }
        left
    }
}

/// Whether textures of 64 KiB and less are placed at multiples of 4 KiB in
/// their block, where the host allows it (as before; `VICTORY_POOL_SMALL=0`:
/// at multiples of 64 KiB, as every other texture).
///
/// Ported from Belobug/VIctory-Belobug-AMD c278f0d, where 64 KiB multiples
/// are the default: the two device losses of the night of 2026-11-25 with
/// the pool in that fork's report (runs steps-ab2 and start-3) faulted in
/// the same kind of texture: 256x256, block-compressed, 7 levels, placed at
/// a 4 KiB multiple that is no 64 KiB one (offsets 0x406000 and 0x3fe6000 of
/// their blocks), never used before, read by the card the moment its slot
/// was made; the descriptor's base of both lies 0xa000 into the piece, on a
/// 64 KiB multiple, and its first level of 32 KiB from there ends 0x2000
/// past the piece. Why the card faulted there is not proven; textures at
/// 64 KiB multiples have none of that, for some memory (at most 60 KiB a
/// small texture).
fn small_placement() -> bool {
    #[cfg(feature = "diagnostics")]
    if let Some(on) = crate::ab::pick("VICTORY_POOL_SMALL") {
        return on;
    }
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_POOL_SMALL").is_none_or(|v| v != "0"))
}

/// Diagnostics: whether the card reads a pooled texture inside the piece it
/// was placed in. A block's address is taken as the lowest of its textures'
/// descriptor bases less their pieces' starts (a texture's first level may
/// lie past its piece's start, never before it); a texture whose first level
/// the card would read from past its piece's end is said loudly. (Ported
/// from Belobug/VIctory-Belobug-AMD c278f0d.)
#[cfg(feature = "diagnostics")]
fn where_the_card_reads(heap: &ID3D12Heap, texture: &ID3D12Resource, piece: Piece) {
    static BLOCKS: Mutex<Vec<(usize, u64)>> = Mutex::new(Vec::new());
    static SAID: AtomicU64 = AtomicU64::new(0);
    let Some(base) = crate::book::address(texture) else { return };
    let Some(seen) = base.checked_sub(piece.start) else { return };
    let raw = heap.as_raw() as usize;
    let block = {
        let mut blocks = BLOCKS.lock().unwrap_or_else(|e| e.into_inner());
        match blocks.iter_mut().find(|b| b.0 == raw) {
            Some(b) => {
                b.1 = b.1.min(seen);
                b.1
            }
            None => {
                if blocks.len() >= 4096 {
                    blocks.remove(0);
                }
                blocks.push((raw, seen));
                seen
            }
        }
    };
    let into = base - block - piece.start;
    // SAFETY: a live texture.
    let desc = unsafe { texture.GetDesc() };
    // The first level's bytes, as a copy would have them.
    let mut level = 0u64;
    if let Some(host) = crate::host::made_host() {
        // SAFETY: plain query of a valid description.
        unsafe { host.device.GetCopyableFootprints(&desc, 0, 1, 0, None, None, None, Some(&raw mut level)) };
    }
    if into + level > piece.len {
        let n = SAID.fetch_add(1, Ordering::Relaxed) + 1;
        if n <= 50 || n.is_power_of_two() {
            tracing::error!(
                times = n,
                base = format_args!("{base:#x}"),
                piece_start = format_args!("{:#x}", piece.start),
                piece_len = format_args!("{:#x}", piece.len),
                into = format_args!("{into:#x}"),
                first_level_bytes = format_args!("{level:#x}"),
                width = desc.Width,
                height = desc.Height,
                levels = desc.MipLevels,
                format = desc.Format.0,
                "POOL: the card reads a pooled texture's first level past the end of the piece it was placed in"
            );
        }
    }
    // Every placement offset and where the first level lies, a few of them.
    static SHOWN: AtomicU64 = AtomicU64::new(0);
    if into > 0 && SHOWN.fetch_add(1, Ordering::Relaxed) < 40 {
        tracing::info!(
            into = format_args!("{into:#x}"),
            piece_start = format_args!("{:#x}", piece.start),
            piece_len = format_args!("{:#x}", piece.len),
            width = desc.Width,
            height = desc.Height,
            levels = desc.MipLevels,
            format = desc.Format.0,
            alignment = desc.Alignment,
            "pool: a texture's first level lies past its piece's start"
        );
    }
}

/// Textures made in the last second ([`fresh`]), and when.
static RECENT: Mutex<VecDeque<(usize, u64)>> = Mutex::new(VecDeque::new());

/// Whether `texture` was made in a block in the last second.
pub(crate) fn fresh(texture: &ID3D12Resource) -> bool {
    let raw = texture.as_raw() as usize;
    let since = now().saturating_sub(1000);
    RECENT.lock().unwrap_or_else(|e| e.into_inner()).iter().rev().take_while(|r| r.1 >= since).any(|r| r.0 == raw)
}

fn made_now(texture: &ID3D12Resource) {
    let now = now();
    let raw = texture.as_raw() as usize;
    {
        let mut recent = RECENT.lock().unwrap_or_else(|e| e.into_inner());
        while recent.front().is_some_and(|r| r.1 + 1000 < now) {
            recent.pop_front();
        }
        recent.push_back((raw, now));
    }
    if !crate::descriptor::host::show_new_later() {
        return;
    }
    let begun = crate::host::submissions().0;
    NEWEST_BEGUN.fetch_max(begun, Ordering::Relaxed);
    let mut unseen = UNSEEN.lock().unwrap_or_else(|e| e.into_inner());
    let finished = crate::host::submissions().1;
    // Those every submission begun before them has left behind are no
    // one's concern any more (and a raw pointer may come again).
    unseen.retain(|_, b| *b > finished);
    unseen.insert(raw, begun);
}

/// Pooled textures made while submissions begun before them may still run:
/// the submissions begun when each was made (with
/// `crate::descriptor::host::show_new_later` only). Ported from
/// Belobug/VIctory-Belobug-AMD 4cd2d13.
static UNSEEN: std::sync::LazyLock<Mutex<std::collections::HashMap<usize, u64>>> = std::sync::LazyLock::new(Default::default);
/// The newest of those numbers (nothing to look up once it has finished).
static NEWEST_BEGUN: AtomicU64 = AtomicU64::new(0);

/// Whether a texture was made in a block while a submission begun before
/// it may still run ([`begun_before`]).
fn any_unseen() -> bool {
    NEWEST_BEGUN.load(Ordering::Relaxed) > crate::host::submissions().1
}

/// The submissions begun when `texture` was made in a block, if one of
/// those may still be on the card: lists already sent then must not find it
/// in a slot they read by index (`crate::descriptor::host::show_new_later`).
/// Every device loss with the pool in the report of
/// Belobug/VIctory-Belobug-AMD (runs n08, n11, n15, steps-ab2, start-3 and a
/// user's play-1125-2107) was a page fault at the first byte of a texture
/// made that very millisecond, its title slot changed "at once" while lists
/// sent before it read that slot by index.
pub(crate) fn begun_before(texture: &ID3D12Resource) -> Option<u64> {
    if !any_unseen() {
        return None;
    }
    let finished = crate::host::submissions().1;
    let raw = texture.as_raw() as usize;
    let unseen = UNSEEN.lock().unwrap_or_else(|e| e.into_inner());
    unseen.get(&raw).copied().filter(|&begun| begun > finished)
}

const RECLAIM_KEY: GUID = GUID::from_u128(0x6f0e2f0c_5a59_4b1e_9a3f_7f4d2c9be713);

/// Whether `texture` was placed inside a pool block (so D3D12 aliasing
/// barriers are valid on it; committed fallback textures larger than half a
/// block must not receive aliasing barriers or `Close()` fails with
/// `E_INVALIDARG`).
pub(crate) fn is_pooled(texture: &ID3D12Resource) -> bool {
    if !on() {
        return false;
    }
    let mut size = 0u32;
    // SAFETY: presence query (`None` buffer) writes only `size` and does not AddRef.
    unsafe { texture.GetPrivateData(&RECLAIM_KEY, &mut size, None).is_ok() }
}

/// Makes `texture` give `piece` back when the last reference to it goes.
fn give_back_with(texture: &ID3D12Resource, piece: Piece, small: u64) {
    let made = Box::into_raw(Box::new(Reclaim { methods: &RECLAIM.0, references: AtomicU32::new(1), piece, small }));
    // SAFETY: a COM object of ours with one reference, which this takes and
    // drops at the end; the texture takes its own.
    unsafe {
        let object = IUnknown::from_raw(made.cast());
        if texture.SetPrivateDataInterface(&RECLAIM_KEY, &object).is_err() {
            // Never given back: the piece stays taken, nothing is reused
            // under a texture that may be alive.
            std::mem::forget(object);
        }
    }
}

/// A texture of `desc` (no target, depth or unordered access) in a block;
/// `None`: not pooled, or the host refused.
///
/// # Safety
/// `desc` is a valid description.
pub(crate) unsafe fn texture(
    device: &ID3D12Device,
    desc: *const D3D12_RESOURCE_DESC,
    state: D3D12_RESOURCE_STATES,
) -> Option<ID3D12Resource> {
    if !on() {
        return None;
    }
    // Small textures lie at multiples of 4 KiB where the host allows it
    // (the top mip is 64 KiB at most) and [`small_placement`] says so: 64 KiB
    // each otherwise.
    // SAFETY: the caller's description.
    let mut d = unsafe { *desc };
    d.Alignment = if small_placement() { u64::from(D3D12_SMALL_RESOURCE_PLACEMENT_ALIGNMENT) } else { 0 };
    // SAFETY: plain queries.
    let mut info = unsafe { device.GetResourceAllocationInfo(0, &[d]) };
    if info.SizeInBytes == u64::MAX || info.Alignment != d.Alignment {
        d.Alignment = 0;
        info = unsafe { device.GetResourceAllocationInfo(0, &[d]) };
    }
    if info.SizeInBytes == u64::MAX {
        return None;
    }
    // For the census ([`stats_on`]): what its piece would be at multiples of
    // 4 KiB, if it does not lie at those and the host would have it there.
    let small = if stats_on() && info.Alignment > u64::from(D3D12_SMALL_RESOURCE_PLACEMENT_ALIGNMENT) {
        // SAFETY: the caller's description.
        let mut at = unsafe { *desc };
        at.Alignment = u64::from(D3D12_SMALL_RESOURCE_PLACEMENT_ALIGNMENT);
        // SAFETY: a plain query.
        let there = unsafe { device.GetResourceAllocationInfo(0, &[at]) };
        if there.SizeInBytes != u64::MAX && there.Alignment == at.Alignment { there.SizeInBytes } else { 0 }
    } else {
        0
    };
    let (large_bs, small_bs) = texture_block_sizes();
    let use_small = info.SizeInBytes <= SMALL_TEXTURE_MAX;
    let (pool_ref, block_size) = if use_small { (&TEXTURES_SMALL, small_bs) } else { (&TEXTURES, large_bs) };
    #[cfg_attr(not(feature = "diagnostics"), allow(unused_variables))]
    let (piece, heap, again) = {
        let mut pool = lock(pool_ref);
        pool.configure_block_size(block_size);
        pool.take_ripe(info.SizeInBytes, info.Alignment.max(1), now(), Ripe::now_for(block_size), || {
            let desc = D3D12_HEAP_DESC {
                SizeInBytes: block_size,
                Properties: D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() },
                Alignment: 0,
                Flags: D3D12_HEAP_FLAG_ALLOW_ONLY_NON_RT_DS_TEXTURES | crate::host::not_resident(),
            };
            let mut heap: Option<ID3D12Heap> = None;
            // SAFETY: plain creation.
            if let Err(e) = unsafe { device.CreateHeap(&desc, &mut heap) } {
                crate::residency::allocation_error(&e);
                tracing::warn!(error = %e, "no block of texture memory");
            }
            if let Some(h) = &heap
                && let Err(e) = crate::host::resident(device, h).and_then(|()| crate::host::mapped(device))
            {
                tracing::warn!(error = %e, "a block of texture memory is not resident");
                return None;
            }
            heap
        })?
    };
    let mut made: Option<ID3D12Resource> = None;
    // SAFETY: the piece is no one else's; the heap lives while a piece of
    // it is taken.
    let result = unsafe { device.CreatePlacedResource(&heap, piece.start, &d, state, None, &mut made) };
    match (result, made) {
        (Ok(()), Some(made)) => {
            HELD.fetch_add(piece.len, Ordering::Relaxed);
            counted(piece, small, true);
            give_back_with(&made, piece, small);
            made_now(&made);
            let tag = ((piece.small_pool as u32) << 31) | ((piece.block as u32) & 0x7fff_ffff);
            LAST_BLOCK_TAG.set(tag);
            #[cfg(feature = "diagnostics")]
            {
                crate::book::made(&made, || "a texture in a block".into());
                where_the_card_reads(&heap, &made, piece);
                crate::book::block(&heap, &made, piece.start, block_size);
                crate::book::note(made.as_raw() as usize, || {
                    let block = lock(pool_ref).blocks.get(piece.block).and_then(Option::as_ref).map(|b| (b.made, b.since));
                    let (submission, since) = block.unwrap_or_default();
                    format!(
                        "; piece {:#x}+{:#x} of block {} {:#x} made {:.1} s before it at submission {submission}, used before: {again}, made at submissions {:?}",
                        piece.start,
                        piece.len,
                        piece.block,
                        heap.as_raw() as usize,
                        now().saturating_sub(since) as f64 / 1e3,
                        crate::host::submissions()
                    )
                });
            }
            Some(made)
        }
        _ => {
            lock(pool_ref).give(piece, now());
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges_are_cut_aligned_and_join_again() {
        let mut r = Ranges::new(1024);
        assert_eq!(r.take(100, 64), Some(0));
        assert_eq!(r.take(100, 64), Some(128));
        assert_eq!(r.take(28, 4), Some(100));
        assert_eq!(r.take(2000, 4), None);
        r.give(128, 100);
        r.give(0, 100);
        assert!(!r.whole(1024));
        r.give(100, 28);
        assert!(r.whole(1024));
    }

    #[test]
    fn the_census_counts_what_is_free_resting_and_how_full_blocks_are() {
        let mut pool: Pool<u32> = Pool::new(2);
        let (kept, ..) = pool.take(BLOCK / 2, 64 << 10, 0, || Some(1)).unwrap();
        let (given, ..) = pool.take(1 << 20, 64 << 10, 0, || Some(1)).unwrap();
        assert_eq!((kept.start, given.start), (0, BLOCK / 2));
        let c = pool.census();
        assert_eq!((c.blocks, c.empty, c.ranges, c.resting), (1, 0, 1, 0));
        assert_eq!(c.free, BLOCK / 2 - (1 << 20));
        assert_eq!(c.full, [0, 0, 1, 0]);
        // A piece given back rests: neither held nor free.
        pool.give(given, 0);
        let c = pool.census();
        assert_eq!((c.resting, c.free, c.full), (1 << 20, BLOCK / 2 - (1 << 20), [0, 0, 1, 0]));
        pool.reclaim(REST, 2, false);
        let c = pool.census();
        assert_eq!((c.resting, c.free, c.ranges, c.largest, c.wide), (0, BLOCK / 2, 1, BLOCK / 2, BLOCK / 2));
        assert_eq!(c.full, [0, 0, 1, 0]);
    }

    #[test]
    fn textures_are_counted_by_their_piece() {
        assert_eq!([0x1_0000, 0x1_0001, 0x4_0000, 0x10_0000, 0x40_0000, 0x40_0001].map(class), [0, 1, 1, 2, 3, 4]);
    }

    #[test]
    fn empty_blocks_stay_while_the_card_has_room() {
        assert_eq!(spares(Some([100, 84, 0, 0]), true), SPARE_KEPT);
        assert_eq!(spares(Some([100, 85, 0, 0]), true), SPARE);
        assert_eq!(spares(Some([100, 10, 0, 0]), false), SPARE);
        assert_eq!(spares(None, true), SPARE);
    }

    #[test]
    fn a_failed_block_is_not_retried_for_each_small_upload() {
        let mut pool: Pool<u32> = Pool::new(2);
        let calls = std::cell::Cell::new(0);
        let refuse = || { calls.set(calls.get() + 1); None };
        for size in [704008, 179720, 179720, 24080, 48648, 524288, 89616, 351760] {
            assert!(pool.take(size, 512, 12, refuse).is_none());
        }
        assert_eq!(calls.get(), 1);
        assert!(pool.take(24080, 512, 1012, || Some(1)).is_some());
    }

    #[test]
    fn budget_tick_reclaims_idle_blocks_without_reusing_live_or_resting_pieces() {
        let mut pool = Pool::new(STAGING_KEPT);
        let (held, _, _) = pool.take(BLOCK / 2, 1, 0, || Some(1)).unwrap();
        let (resting, _, _) = pool.take(BLOCK / 2, 1, 0, || Some(2)).unwrap();
        pool.give(resting, 0);
        for i in 0..12 {
            pool.add(i, 0);
        }
        pool.reclaim(0, SPARE_KEPT, true);
        assert_eq!(pool.blocks(), STAGING_KEPT + 1);
        pool.reclaim(REST - 1, SPARE, true);
        assert_eq!(pool.blocks(), SPARE + 1);
        assert_eq!(pool.resting.len(), 1);
        pool.reclaim(REST, 0, true);
        assert_eq!(pool.blocks(), 1);
        assert!(pool.resting.is_empty());
        pool.give(held, REST);
        pool.reclaim(2 * REST, 0, true);
        assert_eq!(pool.blocks(), 0);
    }

    #[test]
    fn pieces_never_overlap_and_rest_before_they_are_used_again() {
        let mut pool: Pool<u32> = Pool::new(SPARE);
        let made = std::cell::Cell::new(0);
        let make = || {
            made.set(made.get() + 1);
            Some(made.get())
        };
        let mut taken: Vec<Piece> = Vec::new();
        for i in 0..500u64 {
            let (p, _, again) = pool.take(65536 * (1 + i % 7), 65536, 0, make).unwrap();
            assert!(!again);
            assert!(taken.iter().all(|q| q.block != p.block || p.start + p.len <= q.start || q.start + q.len <= p.start));
            taken.push(p);
        }
        let blocks = pool.blocks();
        assert!(blocks >= 2);
        // Given back at 10: not used again before 10 + REST.
        let first = taken[0];
        pool.give(first, 10);
        let (p, _, _) = pool.take(first.len, 65536, 10 + REST - 1, make).unwrap();
        assert_ne!((p.block, p.start), (first.block, first.start));
        let (q, _, again) = pool.take(first.len, 65536, 10 + REST, make).unwrap();
        assert_eq!((q.block, q.start, again), (first.block, first.start, true));
        // Everything back: the empty blocks past the spare ones go.
        for p in taken.drain(1..).chain([p, q]) {
            pool.give(p, 20);
        }
        pool.rested(20 + REST);
        assert_eq!(pool.blocks(), blocks.min(SPARE));
        // Too big for a block, and a block that cannot be made.
        assert!(pool.take(BLOCK, 65536, 30, make).is_none());
        let mut none: Pool<u32> = Pool::new(SPARE);
        assert!(none.take(65536, 65536, 0, || None).is_none());
    }

    #[test]
    fn pieces_come_from_blocks_older_than_the_lists_that_run() {
        let mut pool: Pool<u64> = Pool::new(SPARE_KEPT);
        let made = std::cell::Cell::new(0);
        let make = || {
            made.set(made.get() + 1);
            Some(made.get())
        };
        let at = |started, finished| Ripe { started, finished, ahead: 2, grow: Grow::Yes };
        let take = |pool: &mut Pool<u64>, ripe| pool.take_ripe(BLOCK / 2, 65536, 0, ripe, make).unwrap().1;
        // Nothing runs: at once, and two are made ahead, one a time.
        assert_eq!(take(&mut pool, at(0, 0)), 1);
        assert_eq!(made.get(), 2);
        assert_eq!(take(&mut pool, at(0, 0)), 1);
        assert_eq!(made.get(), 3);
        // 4 is made while submission 5 runs.
        assert_eq!(take(&mut pool, at(5, 4)), 2);
        assert_eq!(made.get(), 4);
        assert_eq!(take(&mut pool, at(5, 4)), 2);
        assert_eq!(take(&mut pool, at(6, 4)), 3);
        assert_eq!(take(&mut pool, at(6, 4)), 3);
        // None is ripe: the oldest; it is ripe once 5 has finished.
        assert_eq!(take(&mut pool, at(7, 4)), 4);
        assert_eq!(take(&mut pool, at(7, 5)), 4);
        // A whole block's worth too.
        assert_eq!(pool.take_ripe(BLOCK, 65536, 0, at(8, 7), make).unwrap().1, 5);
        // Off: the first with room, whatever its age, none ahead.
        let n = made.get();
        assert_eq!(pool.take(BLOCK / 2, 65536, 0, make).unwrap().1, 6);
        assert_eq!(made.get(), n);
        assert!(pool.take(BLOCK, 65536, 0, make).is_none());
    }

    /// A pooled texture's piece comes back when its last reference goes, not
    /// before; its staging piece begins as zeros.
    #[test]
    fn a_texture_gives_its_piece_back_when_it_goes() {
        let Some(host) = crate::host::host() else { return };
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Width: 256,
            Height: 256,
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R8G8B8A8_UNORM,
            SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            ..Default::default()
        };
        // SAFETY: a valid description.
        let Some(t) = (unsafe { texture(&host.device, &desc, D3D12_RESOURCE_STATE_COMMON) }) else { return };
        assert_eq!(crate::host::references(&t), 1, "what the texture holds is no reference to it");
        let resting = || lock(&TEXTURES).resting.len();
        let before = resting();
        let other = t.clone();
        drop(t);
        assert_eq!(resting(), before);
        drop(other);
        assert_eq!(resting(), before + 1);
        // SAFETY: the piece's mapping, 4096 bytes of it ours.
        unsafe {
            let (piece, _, at, data) = staging(host, 4096).unwrap();
            assert!(at.is_multiple_of(512));
            std::ptr::write_bytes(data, 0xAB, 4096);
            drop(piece);
            lock(&STAGING).rested(u64::MAX);
            let (_piece, _, _, data) = staging(host, 4096).unwrap();
            assert!((0..4096).all(|i| *data.add(i) == 0));
            // SAFETY: plain query.
            assert!(host.device.GetDeviceRemovedReason().is_ok());
        }
    }

    #[test]
    fn fullest_block_first_lets_lightly_used_blocks_drain() {
        let mut pool: Pool<u32> = Pool::new(0);
        pool.configure_block_size(4 << 20);
        let mut next = 0u32;
        let mut make = || {
            next += 1;
            Some(next)
        };
        // Fill block 0 (2 + 2 MiB) and block 1 (2 + 1 MiB).
        let (a0, ..) = pool.take(2 << 20, 64 << 10, 0, &mut make).unwrap();
        let (a1, ..) = pool.take(2 << 20, 64 << 10, 0, &mut make).unwrap();
        let (b0, ..) = pool.take(2 << 20, 64 << 10, 0, &mut make).unwrap();
        let (b1, ..) = pool.take(1 << 20, 64 << 10, 0, &mut make).unwrap();
        assert_eq!(a0.block, 0);
        assert_eq!(a1.block, 0);
        assert_eq!(b0.block, 1);
        assert_eq!(b1.block, 1);

        // Free 2 MiB from block 0 (now 50% full, 2 MiB free) while block 1 is
        // 75% full (1 MiB free). A new 1 MiB allocation must pack into block 1
        // (fullest non-empty) rather than re-pinning block 0.
        pool.give(a0, 0);
        let (c0, ..) = pool.take(1 << 20, 64 << 10, REST, &mut make).unwrap();
        assert_eq!(c0.block, 1, "must pack into fullest active block");

        // Now freeing a1 drains block 0 completely and releases its heap.
        pool.give(a1, REST);
        pool.reclaim(2 * REST, 0, true);
        assert_eq!(pool.blocks(), 1);
    }

    #[test]
    fn adaptive_texture_block_sizes_follow_vram_budget() {
        const GIB: u64 = 1 << 30;
        const MIB: u64 = 1 << 20;
        assert_eq!(resolve_texture_block_sizes(Some(8 * GIB), None), (16 * MIB, 8 * MIB));
        assert_eq!(resolve_texture_block_sizes(Some(10 * GIB), None), (16 * MIB, 8 * MIB));
        assert_eq!(resolve_texture_block_sizes(Some(12 * GIB), None), (16 * MIB, 8 * MIB));
        assert_eq!(resolve_texture_block_sizes(Some(16 * GIB), None), (32 * MIB, 16 * MIB));
        assert_eq!(resolve_texture_block_sizes(Some(24 * GIB), None), (64 * MIB, 16 * MIB));
        assert_eq!(resolve_texture_block_sizes(Some(10 * GIB), Some(32)), (32 * MIB, 16 * MIB));
    }

    #[test]
    fn pool_gate_and_no_fit_cache_block_growth_until_reclaim() {
        let mut pool: Pool<u32> = Pool::new(0);
        pool.configure_block_size(4 << 20);
        let mut next = 0u32;
        let mut make = || {
            next += 1;
            Some(next)
        };
        let (p0, ..) = pool.take(2 << 20, 64 << 10, 0, &mut make).unwrap();
        let (_p1, ..) = pool.take(2 << 20, 64 << 10, 0, &mut make).unwrap();
        assert_eq!(pool.blocks(), 1);
        // Gate closed: refuses to grow a second block and records `no_fit`.
        let closed = Ripe { grow: Grow::No, ..Ripe::ALL };
        assert!(pool.take_ripe(1 << 20, 64 << 10, 0, closed, &mut make).is_none());
        assert_eq!(pool.blocks(), 1);
        assert_eq!(pool.no_fit, Some((1 << 20, 64 << 10)));
        // Returning `p0` and reclaiming clears `no_fit` and lets a piece fit.
        pool.give(p0, 0);
        pool.reclaim(REST, 0, true);
        assert_eq!(pool.no_fit, None);
        assert!(pool.take_ripe(1 << 20, 64 << 10, REST, closed, &mut make).is_some());
        assert_eq!(pool.blocks(), 1);
    }
}
